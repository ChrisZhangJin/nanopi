//! Bounded, secret-safe runtime event stream for one worker.
//!
//! Each worker writes `events.jsonl` in its own directory. Events carry only
//! a timestamp, a fixed category and numbers: never prompts, headers, raw
//! provider bodies, keys, hosts or URLs. Writers hold an advisory lock on a
//! sidecar file, so concurrent processes append whole lines. Telemetry is
//! best effort: every error is swallowed so a worker never fails on it.
use std::{
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    path::Path,
};

pub const FILE: &str = "events.jsonl";
/// Set by the parent on every worker child: the worker's own directory.
pub const DIR_ENV: &str = "NANOPI_WORKER_DIR";
const LOCK: &str = ".events.lock";
/// The file is trimmed to its newest lines once it grows past this count.
const MAX_LINES: usize = 200;
/// Trim target when the cap is exceeded.
const KEEP_LINES: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A new route attempt began (fresh route, not a same-route restart).
    /// Readers discard the failure streak recorded before it.
    AttemptStart,
    /// The same route restarted after an absorbed failure. Keeps the streak
    /// and continuation count; a real success is still required to clear them.
    Resume,
    /// A provider attempt failed. `category` is fixed text.
    ProviderFailure,
    /// The worker is waiting before retrying the same route (provider-internal retry).
    RetryWait,
    /// The worker is continuing its transcript after a transient failure.
    AutoContinue,
    /// A provider attempt succeeded: the failure streak ends.
    Recovered,
    /// The agent was moved to another model: earlier failures are the old one's.
    Transfer,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Event {
    /// Unix milliseconds.
    pub at: u64,
    pub kind: Kind,
    /// Fixed sanitized category, for example `transport error` or `model unavailable`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub category: Option<String>,
    /// Auto-continuation count, or retry attempt number.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub count: Option<u32>,
    /// Seconds of cooldown the worker is waiting, when relevant.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub wait_secs: Option<u64>,
    /// Attempt number this event belongs to. Readers ignore events from earlier attempts.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub attempt: Option<u32>,
    /// What the failing attempt reported, reduced to an HTTP status and/or a
    /// fixed network cause (`provider::Diagnostic`). Never provider text.
    #[serde(skip_serializing_if = "crate::provider::Diagnostic::is_empty", default)]
    pub diag: crate::provider::Diagnostic,
}

/// Closed vocabulary of categories. Free text from a provider never reaches
/// the file: an unknown label becomes `other`.
pub const CATEGORIES: &[&str] = &[
    "no response headers after 60s",
    "response stream closed before end marker",
    "connection failed",
    "transport error",
    "rate limited",
    "provider service error",
    "model unavailable",
    "payment required",
    "authentication failed",
    "response interrupted or timed out",
    "other",
];

/// Map a label to the closed vocabulary; anything unknown becomes `other`.
/// The header-timeout category also carries the try's timeout, which grows
/// per retry (`provider::header_timeout_for`): `no response headers after
/// <digits>s|ms` is kept, digits only, so no free text gets through.
pub fn sanitize_category(text: &str) -> String {
    let t = text.trim();
    if let Some(rest) = t.strip_prefix(crate::provider::NO_HEADERS_PREFIX) {
        let digits = rest
            .strip_suffix("ms")
            .or_else(|| rest.strip_suffix('s'))
            .unwrap_or("");
        if (1..=9).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) {
            return t.to_string();
        }
    }
    CATEGORIES
        .iter()
        .find(|c| **c == t)
        .copied()
        .unwrap_or("other")
        .to_string()
}

/// Append one event. Never returns an error to the caller's flow: failures
/// are reported only through the `Result` for tests and diagnostics.
pub fn append(dir: &Path, event: &Event) -> io::Result<()> {
    append_line(dir, serde_json::to_string(event).map_err(io::Error::other)?)
}

/// Append a [`Kind::Transfer`] event with the route change it stands for.
/// The extra keys are the parent's own route labels; event readers skip them.
pub fn append_transfer(
    dir: &Path,
    event: &Event,
    from: &str,
    to: &str,
    reason: &str,
) -> io::Result<()> {
    let mut value = serde_json::to_value(event).map_err(io::Error::other)?;
    value["from"] = from.into();
    value["to"] = to.into();
    value["reason"] = reason.into();
    append_line(dir, value.to_string())
}

fn append_line(dir: &Path, line: String) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(LOCK))?;
    lock.lock()?;
    let path = dir.join(FILE);
    let mut f = OpenOptions::new().create(true).append(true).open(&path)?;
    writeln!(f, "{line}")?;
    f.flush()?;
    let lines = read_lines(&path)?;
    if lines.len() > MAX_LINES {
        let body = lines[lines.len() - KEEP_LINES..].join("\n") + "\n";
        // Under the advisory lock, so the fixed temp name is not shared;
        // created 0600 so the trimmed log is never world-readable.
        let tmp = dir.join(format!("{FILE}.tmp"));
        let mut opts = OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        #[cfg(unix)]
        {
            // A stale temp from an older build may predate the mode above.
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, &path)?;
    }
    Ok(())
}

fn read_lines(path: &Path) -> io::Result<Vec<String>> {
    match fs::File::open(path) {
        Ok(f) => BufReader::new(f).lines().collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Process-level hook for the provider's own retry notes. Records one
/// `RetryWait` in the worker directory when this process has one, else does
/// nothing. The attempt number is not known here, so it is `None`; the reader
/// attaches it to the latest attempt. Never fails.
pub fn record_retry_wait(
    category: &str,
    diag: crate::provider::Diagnostic,
    wait_secs: u64,
    count: u32,
) {
    crate::diagnostics::emit_detail(
        crate::diagnostics::Metric::RetryScheduled,
        crate::diagnostics::Label::None,
        crate::diagnostics::Numbers {
            attempt: Some(u64::from(count)),
            status: diag.status,
            items: Some(wait_secs),
            ..Default::default()
        },
        || crate::diagnostics::Detail::default().reason(category),
    );
    let Some(dir) = std::env::var_os(DIR_ENV).map(std::path::PathBuf::from) else {
        return;
    };
    let at = crate::util::time::now_millis();
    // Attach to the latest attempt marker; a bounded tail keeps this O(1)-ish.
    let attempt = tail(&dir, 32)
        .iter()
        .rev()
        .find(|e| e.kind == Kind::AttemptStart)
        .and_then(|e| e.attempt);
    let _ = append(
        &dir,
        &Event {
            at,
            kind: Kind::RetryWait,
            category: Some(sanitize_category(category)),
            count: Some(count),
            wait_secs: Some(wait_secs),
            attempt,
            diag,
        },
    );
}

/// Events of the given attempt only. Lines that fail to parse are skipped.
#[cfg(test)]
pub fn for_attempt(dir: &Path, attempt: u32) -> Vec<Event> {
    read_lines(&dir.join(FILE))
        .unwrap_or_default()
        .iter()
        .filter_map(|l| serde_json::from_str::<Event>(l).ok())
        .filter(|e| e.attempt == Some(attempt))
        .collect()
}

/// Last `n` parseable events, any attempt.
pub fn tail(dir: &Path, n: usize) -> Vec<Event> {
    let all: Vec<Event> = read_lines(&dir.join(FILE))
        .unwrap_or_default()
        .iter()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    all[all.len().saturating_sub(n)..].to_vec()
}

#[cfg(test)]
mod tests;
