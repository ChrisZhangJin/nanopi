//! The watchdog's per-process argument fingerprints and the local tool
//! duration baseline (design §3.2).
//!
//! The baseline lives in the `tool_durations` table of the stats store
//! (`~/.nanopi/stats.db`): one row per
//! `(repo, tool, class)` with call count, total, an exponential moving
//! average, the longest and the last duration. `repo` is the repo root's
//! directory name and `class` the command class (`cargo build`) or the tool
//! name; no command text, arguments or paths are stored. Foreground bash and
//! background jobs share `tool = bash`. Only successful calls count, each
//! once (the call ids already recorded are kept in memory per worker).
//! Writes are batched onto one background thread that keeps its connection.

use serde_json::Value;

// ---------------------------------------------------------------------------
// In-memory argument fingerprints (design §3.2)
// ---------------------------------------------------------------------------

/// Random per-process key for argument fingerprints. Memory only: it is
/// generated when the worker process starts and dropped when it exits, so
/// fingerprints cannot be correlated across processes or attacked offline.
pub struct RunKey(std::sync::Arc<ring::hmac::Key>);

impl RunKey {
    /// A second handle to the same key (for the blocking read), not a copy of its bytes.
    pub fn clone_handle(&self) -> Self {
        Self(self.0.clone())
    }

    /// A fresh key from the system RNG.
    pub fn random() -> Self {
        let mut bytes = [0u8; 32];
        let rng = ring::rand::SystemRandom::new();
        // A failed RNG only weakens fingerprints to "not comparable across
        // runs", which is already the guarantee; the key stays unused elsewhere.
        let _ = ring::rand::SecureRandom::fill(&rng, &mut bytes);
        Self(std::sync::Arc::new(ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &bytes)))
    }

    /// `HMAC-SHA256(run_key, tool || 0x00 || canonical_json(args))` truncated
    /// to 16 bytes. Used only to group consecutive identical failing calls in
    /// memory; never written to a file, a finding or a notice.
    pub fn fingerprint(&self, tool: &str, args: &Value) -> [u8; 16] {
        let canon = canonical_json(args);
        let mut ctx = ring::hmac::Context::with_key(&self.0);
        ctx.update(tool.as_bytes());
        ctx.update(&[0u8]);
        ctx.update(canon.as_bytes());
        let tag = ctx.sign();
        let mut out = [0u8; 16];
        out.copy_from_slice(&tag.as_ref()[..16]);
        out
    }
}

/// Canonical JSON: object keys sorted, no insignificant whitespace, so two
/// argument objects that differ only in key order fingerprint the same.
pub fn canonical_json(v: &Value) -> String {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let body: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", serde_json::to_string(k).unwrap_or_default(), canonical_json(&map[k])))
                .collect();
            format!("{{{}}}", body.join(","))
        }
        Value::Array(items) => {
            let body: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", body.join(","))
        }
        other => other.to_string(),
    }
}

/// Command class for the baseline. All labels are fixed: only recognized
/// programs and explicit program/subcommand pairs get their own classes.
/// Never copy a token, even an executable basename, from the command.
pub fn command_class(command: &str) -> String {
    // Agent commands often open with setup: `cd /repo && …`, or
    // `for v in $(env …); do unset $v; done; export …; cargo test`. Split
    // conservatively on `&&`, `;` and newlines (no quoting, no `||`/`|`),
    // skip leading setup segments and classify the first meaningful one.
    // A loop whose body does real work is `shell`.
    let assignment = |word: &str| word.split_once('=').is_some_and(|(name, _)| {
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    });
    let setup = |words: &[&str]| match words.first() {
        None => true,
        Some(&("cd" | "export" | "unset" | "set")) => true,
        Some(_) => words.iter().all(|w| assignment(w)),
    };
    let mut in_loop = false;
    for segment in command.split("&&").flat_map(|s| s.split([';', '\n'])) {
        let words: Vec<&str> = segment.split([' ', '\t']).filter(|w| !w.is_empty()).collect();
        if in_loop {
            match words.first() {
                Some(&"done") => in_loop = false,
                Some(&"do") if setup(&words[1..]) => {}
                _ if setup(&words) => {}
                _ => return "shell".into(),
            }
            continue;
        }
        if words.first() == Some(&"for") {
            in_loop = true;
            continue;
        }
        if setup(&words) {
            continue;
        }
        return segment_class(segment).into();
    }
    "shell".into()
}

/// The fixed class of one simple command segment.
fn segment_class(command: &str) -> &'static str {
    // Recognize only a literal prefix, optionally preceded by simple
    // VAR=value assignments. Do not try to interpret shell syntax.
    let simple_assignment = |word: &str| {
        let Some((name, value)) = word.split_once('=') else { return false };
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./:-".contains(&b))
    };
    let mut words = command.split([' ', '\t']).filter(|w| !w.is_empty()).skip_while(|w| simple_assignment(w));
    let program = words.next().unwrap_or_default();
    let program = program.strip_prefix("/usr/bin/").or_else(|| program.strip_prefix("/bin/")).unwrap_or(program);
    match (program, words.next()) {
        ("cargo", Some("build")) => "cargo build",
        ("cargo", Some("check")) => "cargo check",
        ("cargo", Some("test")) => "cargo test",
        ("npm", Some("test")) => "npm test",
        ("git", Some("status")) => "git status",
        ("cargo", _) => "cargo",
        ("npm", _) => "npm",
        ("git", _) => "git",
        ("grep", _) => "grep",
        ("rg", _) => "rg",
        ("find", _) => "find",
        ("ls", _) => "ls",
        ("cat", _) => "cat",
        ("sed", _) => "sed",
        ("awk", _) => "awk",
        ("curl", _) => "curl",
        ("make", _) => "make",
        _ => "shell",
    }
}

/// Calls needed before a class's average replaces the cold-start threshold.
pub const BASELINE_MIN_CALLS: u64 = 5;

/// The baseline's repo label: the directory name of the repo root that
/// contains `cwd` (a linked worktree maps to its main repo), or the last
/// component of `cwd` outside a repo. Never a full path.
pub fn repo_name(cwd: &std::path::Path) -> String {
    let name = |p: &std::path::Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    let mut dir = cwd.to_path_buf();
    for _ in 0..64 {
        let git = dir.join(".git");
        if git.is_dir() {
            return name(&dir).unwrap_or_default();
        }
        if git.is_file() {
            // A linked worktree: `gitdir: <main>/.git/worktrees/<name>`.
            let main = std::fs::read_to_string(&git).ok().and_then(|t| {
                let gitdir = t.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim().to_string();
                let path = dir.join(gitdir);
                let worktrees = path.parent()?;
                (worktrees.file_name()? == "worktrees").then(|| worktrees.parent()?.parent().map(|p| p.to_path_buf()))?
            });
            return main.as_deref().and_then(name).or_else(|| name(&dir)).unwrap_or_default();
        }
        if !dir.pop() {
            break;
        }
    }
    name(cwd).unwrap_or_default()
}

/// A successful call to record, and the in-memory key that recognises it
/// on a later poll (the upstream call id, or `job:<id>` for a job lane).
pub type Sample = (crate::stats::tool_durations::ToolSample, String);

/// Incremental transcript reader. Retain unfinished calls and job classes
/// so that a result can arrive on another poll, even after a large transcript.
#[derive(Debug, Default)]
pub(super) struct TranscriptDurations {
    offset: u64,
    started: std::collections::HashMap<String, (String, String, Option<i64>, u32)>,
    job_classes: std::collections::HashMap<String, String>,
    calls: Vec<(String, String)>,
    /// Successful calls waiting for their timeline `Phase::Tool` end, by
    /// 1-based call ordinal: `(call id, tool, class, transcript ms)`.
    finished: std::collections::BTreeMap<u32, (String, String, String, Option<u64>)>,
}

impl TranscriptDurations {
    /// Successful foreground calls, timed in milliseconds by their timeline
    /// `Phase::Tool` span (`mono - from_mono`), joined by call ordinal. The
    /// transcript's timestamps (whole seconds) are only a fallback: with no
    /// timeline at all, or when a later call's span ended but this one's
    /// never will. A call whose span has not ended yet waits for a later poll.
    pub(super) fn poll(
        &mut self,
        transcript: &std::path::Path,
        lines: &[crate::agent::worker_timeline::TimelineLine],
        repo: &str,
    ) -> Vec<Sample> {
        use crate::agent::worker_timeline::{Kind, Outcome, Phase, ToolKind};
        self.read_transcript(transcript);
        if self.finished.is_empty() {
            return Vec::new();
        }
        let mut spans = std::collections::HashMap::new();
        let mut last_ended = None;
        for l in lines.iter().filter(|l| l.k == Kind::End && l.ph == Some(Phase::Tool)) {
            let Some(call) = l.call else { continue };
            last_ended = last_ended.max(Some(call));
            if l.outcome == Some(Outcome::Ok) {
                if let Some(ms) = l.from_mono.and_then(|t0| l.mono.checked_sub(t0)) {
                    spans.insert(call, (l.tool, ms));
                }
            }
        }
        // Bound memory if spans never arrive (timeline writer off): the
        // oldest waiting calls fall back to the transcript time.
        let overflow = self.finished.len().saturating_sub(256);
        let oldest = self.finished.keys().nth(overflow).copied();
        let mut out = Vec::new();
        self.finished.retain(|&call, (id, tool, class, fallback)| {
            let ms = match spans.get(&call) {
                Some((kind, ms)) if kind.is_none_or(|k| k == ToolKind::from_tool_name(tool)) => Some(*ms),
                Some(_) => *fallback,
                None if lines.is_empty() || last_ended.is_some_and(|last| last > call)
                    || oldest.is_some_and(|o| call < o) => *fallback,
                None => return true,
            };
            if let Some(ms) = ms {
                let sample = crate::stats::tool_durations::ToolSample { repo: repo.into(), tool: tool.clone(), class: class.clone(), ms };
                out.push((sample, format!("call:{id}")));
            }
            false
        });
        out
    }

    fn read_transcript(&mut self, transcript: &std::path::Path) {
        use std::io::{BufRead, BufReader, Seek, SeekFrom};
        let Ok(file) = std::fs::File::open(transcript) else { return };
        if file.metadata().is_ok_and(|m| m.len() < self.offset) {
            *self = Self::default();
        }
        let mut reader = BufReader::new(file);
        if reader.seek(SeekFrom::Start(self.offset)).is_err() { return }
        let stamp = |v: &Value| v["timestamp"].as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.timestamp_millis());
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            let Ok(n) = reader.read_until(b'\n', &mut bytes) else { break };
            if !bytes.ends_with(b"\n") { break }
            self.offset += n as u64;
            let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { continue };
            match v["type"].as_str() {
                Some("tool_call") => {
                    let tool = v["tool_name"].as_str().unwrap_or("tool");
                    let class = if matches!(tool, "bash" | "job_start") {
                        command_class(v["arguments"]["command"].as_str().unwrap_or(""))
                    } else {
                        tool.to_string()
                    };
                    self.calls.push((tool.into(), class.clone()));
                    let call = u32::try_from(self.calls.len()).unwrap_or(u32::MAX);
                    let Some(id) = v["id"].as_str() else { continue };
                    self.started.insert(id.into(), (tool.into(), class, stamp(&v), call));
                }
                Some("tool_result") => {
                    let Some(id) = v["tool_call_id"].as_str() else { continue };
                    let Some((tool, class, start, call)) = self.started.remove(id) else { continue };
                    if v["is_error"].as_bool() != Some(false) { continue }
                    if tool == "job_start" {
                        // The start result gives the id of the background
                        // command. Its execution (not launch time) is counted.
                        if let Some(job) = v["content"].as_str().and_then(|c| serde_json::from_str::<Value>(c).ok())
                            .and_then(|c| c["job"].as_str().map(str::to_string)) {
                            self.job_classes.insert(job, class);
                        }
                        continue;
                    }
                    let ms = start.zip(stamp(&v)).and_then(|(t0, t1)| t1.checked_sub(t0))
                        .and_then(|ms| u64::try_from(ms).ok());
                    self.finished.insert(call, (id.into(), tool, class, ms));
                }
                _ => {}
            }
        }
    }

    /// Successful job lanes, joined to the command class of their launch.
    pub(super) fn completed_jobs(&self, lines: &[crate::agent::worker_timeline::TimelineLine], repo: &str) -> Vec<Sample> {
        use crate::agent::worker_timeline::{Kind, Outcome, Phase};
        lines.iter()
            .filter(|l| l.k == Kind::End && l.ph == Some(Phase::Job) && l.outcome == Some(Outcome::Ok))
            .filter_map(|l| {
                let hex = l.job?.to_hex();
                let ms = l.mono.checked_sub(l.from_mono?)?;
                let class = self.job_classes.get(&hex)?.clone();
                Some((crate::stats::tool_durations::ToolSample { repo: repo.into(), tool: "bash".into(), class, ms }, format!("job:{hex}")))
            })
            .collect()
    }
}

/// Calls already folded into the baseline, per worker directory: their
/// call ids (and `job:<id>` keys). Memory only, so a call is never recorded
/// twice across polls.
#[derive(Debug, Default)]
pub struct RecordedCalls(std::collections::HashSet<String>);

impl RecordedCalls {
    /// The samples not seen before, marking them seen.
    pub fn fresh(&mut self, samples: Vec<Sample>) -> Vec<crate::stats::tool_durations::ToolSample> {
        samples.into_iter().filter(|(_, key)| self.0.insert(key.clone())).map(|(s, _)| s).collect()
    }
}

/// Whether the baseline store may be touched. Test builds only use it under
/// a temp `$NANOPI_HOME`, so unit tests never reach the real database.
fn store_allowed() -> bool {
    !cfg!(test) || crate::paths::base_override().is_some()
}

/// Write `samples` to `tool_durations` on the background writer thread.
/// Batches queued while a write runs are merged into one transaction; the
/// thread keeps its connection (reopened only when the store path changes
/// or a write failed). Best-effort: errors never reach a worker. Test
/// builds write inline.
pub fn submit_samples(samples: Vec<crate::stats::tool_durations::ToolSample>) {
    if samples.is_empty() || !store_allowed() {
        return;
    }
    if cfg!(test) {
        write_batch(&mut None, samples);
        return;
    }
    type Tx = std::sync::mpsc::Sender<Vec<crate::stats::tool_durations::ToolSample>>;
    static WRITER: std::sync::OnceLock<Option<std::sync::Mutex<Tx>>> = std::sync::OnceLock::new();
    let writer = WRITER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<crate::stats::tool_durations::ToolSample>>();
        std::thread::Builder::new()
            .name("tool-durations".into())
            .spawn(move || {
                let mut conn = None;
                while let Ok(mut batch) = rx.recv() {
                    // Merge whatever else is already queued into one write.
                    while let Ok(more) = rx.try_recv() {
                        batch.extend(more);
                    }
                    write_batch(&mut conn, batch);
                }
            })
            .ok()
            .map(|_| std::sync::Mutex::new(tx))
    });
    match writer {
        Some(tx) => {
            if let Ok(tx) = tx.lock() {
                let _ = tx.send(samples);
            }
        }
        None => write_batch(&mut None, samples),
    }
}

/// One batched write, reusing `conn` when it is for the current store path.
fn write_batch(conn: &mut Option<(std::path::PathBuf, crate::stats::tool_durations::Store)>, samples: Vec<crate::stats::tool_durations::ToolSample>) {
    let Some(path) = crate::stats::db_path() else { return };
    if conn.as_ref().is_none_or(|(p, _)| *p != path) {
        *conn =
            crate::stats::tool_durations::Store::open_with_timeout(&path, std::time::Duration::from_secs(2)).ok().map(|s| (path, s));
    }
    let Some((_, store)) = conn.as_mut() else { return };
    let now = crate::provider::health::now().min(i64::MAX as u64) as i64;
    if let Err(e) = store.record_tool_durations(&samples, now) {
        *conn = None;
        if std::env::var_os("NANOPI_DEBUG").is_some() {
            crate::note!("nanopi: debug: tool duration record skipped: {e}");
        }
    }
}

/// What the baseline knows about the active tool's class.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolExpect {
    /// `cargo test`, or the tool name.
    pub class: String,
    /// Recorded successful calls (0: no row yet).
    pub calls: u64,
    /// Exponential moving average of those calls, in ms.
    pub avg_ms: u64,
}

impl ToolExpect {
    /// Whether there is any baseline to show next to the running tool.
    pub fn known(&self) -> bool {
        self.calls > 0
    }
}

/// The span `tool_overrun` judges: the longest-running open tool or job.
pub(super) fn active_tool(view: &crate::agent::worker_timeline::LiveView) -> Option<&crate::agent::worker_timeline::LiveSpan> {
    use crate::agent::worker_timeline::Phase;
    view.active.iter().filter(|s| matches!(s.ph, Phase::Tool | Phase::Job))
        .max_by_key(|s| s.ms)
}

/// The baseline key of the active tool or job: the same span `evaluate`
/// picks for `tool_overrun`, as `(tool, class)`. Bash and jobs are
/// `tool = bash` with their command class; other tools are their own
/// class. A foreground bash class is matched by transcript call ordinal.
/// `None` when there is no such span or its class is unknown.
pub(super) fn active_baseline_key(
    view: &crate::agent::worker_timeline::LiveView,
    lines: &[crate::agent::worker_timeline::TimelineLine],
    transcript: &TranscriptDurations,
) -> Option<(String, String)> {
    use crate::agent::worker_timeline::{Kind, Phase, ToolKind};
    let span = active_tool(view)?;
    let begin = || lines.iter().rev().find(|l| {
        l.k == Kind::Begin && l.ph == Some(span.ph) && l.id == Some(span.id)
            && view.proc.is_none_or(|p| l.proc == p)
    });
    if span.ph == Phase::Job {
        let class = transcript.job_classes.get(&begin()?.job?.to_hex())?.clone();
        return Some(("bash".into(), class));
    }
    let kind = span.tool?;
    if matches!(kind, ToolKind::Bash | ToolKind::Mcp | ToolKind::External) {
        let index = begin()?.call?.checked_sub(1)? as usize;
        let (tool, class) = transcript.calls.get(index)?;
        return (ToolKind::from_tool_name(tool) == kind).then(|| (tool.clone(), class.clone()));
    }
    Some((kind.label().into(), kind.label().into()))
}

/// The stored baseline for one `(repo, tool, class)`. A class with no row
/// is `calls: 0`; `None` only when the store cannot be read.
pub fn lookup_expect(repo: &str, tool: &str, class: &str) -> Option<ToolExpect> {
    if !store_allowed() {
        return None;
    }
    let path = crate::stats::db_path()?;
    if !path.exists() {
        return Some(ToolExpect { class: class.into(), calls: 0, avg_ms: 0 });
    }
    let store = crate::stats::tool_durations::Store::open_with_timeout(&path, std::time::Duration::from_millis(250)).ok()?;
    let row = store.tool_duration(repo, tool, class).ok()?;
    Some(ToolExpect {
        class: class.into(),
        calls: row.as_ref().map_or(0, |r| r.calls),
        avg_ms: row.map_or(0, |r| r.avg_ms.max(0.0).round() as u64),
    })
}

#[cfg(test)]
mod privacy_and_baseline_tests {
    //! Design §3.2: T23 fingerprint privacy, command classes.
    use super::*;
    use crate::watchdog::notifier::WatchdogNotifier;
    use crate::watchdog::rules::{Finding, Rule, Severity, Unit};
    use serde_json::json;

    const SECRET: &str = "sk-SYNTHETIC-SECRET-7f3a91";

    /// T23: a synthetic secret in the arguments never appears in any file the
    /// watchdog writes, in a finding or in a notice. Fingerprints differ across
    /// processes (run keys), and repeated identical calls match within one.
    #[test]
    fn t23_fingerprint_is_in_memory_and_keeps_secrets_out_of_findings() {
        let args = json!({"command": format!("curl -H 'Authorization: {SECRET}' https://h/x")});
        let run_a = RunKey::random();
        let run_b = RunKey::random();
        let fa = run_a.fingerprint("bash", &args);
        assert_eq!(fa, run_a.fingerprint("bash", &args), "same process, same call: same fingerprint");
        assert_ne!(fa, run_b.fingerprint("bash", &args), "a different process cannot correlate them");
        assert_ne!(run_a.fingerprint("bash", &args), run_a.fingerprint("read", &args), "tool name is part of the key");

        // The fingerprint is hex-serialized nowhere; a finding built from it
        // carries only the count.
        let finding = Finding {
            rule: Rule::SameFailingCall,
            severity: Severity::Warn,
            agent: "a3".into(),
            dispatch: String::new(),
            scope: String::new(),
            observed: 3,
            threshold: 3,
            unit: Unit::Count,
            message: "a3: the same bash call failed 3 times in a row".into(),
        };
        let mut n = WatchdogNotifier::default();
        let notices = n.observe("d1", &[finding], std::time::Instant::now());
        let rendered = format!("{notices:?}");
        assert!(!rendered.contains(SECRET), "{rendered}");
        let hex: String = fa.iter().map(|b| format!("{b:02x}")).collect();
        assert!(!rendered.contains(&hex), "no fingerprint in a notice");
    }

    #[test]
    fn canonical_json_ignores_key_order() {
        let a = json!({"b": 2, "a": {"y": 1, "x": [1, 2]}});
        let b = json!({"a": {"x": [1, 2], "y": 1}, "b": 2});
        assert_eq!(canonical_json(&a), canonical_json(&b));
        let key = RunKey::random();
        assert_eq!(key.fingerprint("bash", &a), key.fingerprint("bash", &b));
    }

    #[test]
    fn command_class_uses_only_fixed_labels() {
        for (command, class) in [
            ("cargo build --release", "cargo build"),
            ("FOO=secretword npm test", "npm test"),
            ("/usr/bin/git status", "git status"),
            ("grep secretword file", "grep"),
            ("/bin/grep secretword file", "grep"),
            ("npm run secretword", "npm"),
            ("git secretword", "git"),
            ("./scripts/secretword --token sk-x", "shell"),
            ("secretword file", "shell"),
            ("$PROGRAM secretword", "shell"),
            ("$(echo grep) secretword", "shell"),
            ("env FOO=secretword grep file", "shell"),
            ("FOO=secretword\ngrep secretword file", "grep"),
            ("", "shell"),
            // Leading setup segments are skipped.
            ("cd /secretword/repo && cargo test --lib", "cargo test"),
            ("cd x && cargo test", "cargo test"),
            ("for v in $(env | sed -n 's/^\\(NANOPI_[A-Za-z0-9_]*\\)=.*/\\1/p'); do unset $v; done; export A=1 B=$(mktemp -d); cargo build", "cargo build"),
            ("export CARGO_TARGET_DIR=/tmp/secretword; unset X; set -e\ngit status", "git status"),
            ("SECRET=1; cd /a && rg secretword", "rg"),
            // Only setup, or a loop doing real work, stays `shell`.
            ("cd /secretword", "shell"),
            ("for v in a b; do unset $v; done; export A=1", "shell"),
            ("for f in *; do secretword $f; done; cargo test", "shell"),
            ("cd x && ./secretword", "shell"),
        ] {
            assert_eq!(command_class(command), class, "{command:?}");
        }
    }
}

#[cfg(test)]
mod baseline_store_tests {
    //! Design §3.2 / T24: successful calls (foreground and jobs) feed the
    //! `tool_durations` table once each, keyed by repo name and class.
    use super::*;
    use crate::agent::worker_timeline::{live_view, Fields, Id, Ids, Kind, Outcome, Phase, TimelineLine, ToolKind};
    use serde_json::json;

    fn id(n: u8) -> Id {
        Id::from_hex(&format!("{n:02x}").repeat(16)).unwrap()
    }

    fn write(path: &std::path::Path, lines: &[serde_json::Value]) {
        std::fs::write(path, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
    }

    fn call(id: &str, tool: &str, cmd: &str, start: &str, end: &str, err: bool) -> [serde_json::Value; 2] {
        [
            json!({"type":"tool_call","id":id,"timestamp":start,"tool_name":tool,"arguments":{"command":cmd}}),
            json!({"type":"tool_result","tool_call_id":id,"timestamp":end,"is_error":err}),
        ]
    }

    fn row(repo: &str, tool: &str, class: &str) -> Option<crate::stats::tool_durations::ToolDurationRow> {
        crate::stats::tool_durations::Store::open_default().unwrap().tool_duration(repo, tool, class).unwrap()
    }

    #[test]
    fn repo_name_is_the_repo_root_dir_name_not_a_path() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("myrepo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src/deep")).unwrap();
        assert_eq!(repo_name(&repo.join("src/deep")), "myrepo");
        // A linked worktree names its main repo.
        let wt = dir.path().join("wt-a8");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(repo.join(".git/worktrees/wt-a8")).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", repo.join(".git/worktrees/wt-a8").display())).unwrap();
        assert_eq!(repo_name(&wt), "myrepo");
        // Outside a repo: the directory's own name.
        let plain = dir.path().join("loose");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(repo_name(&plain), "loose");
    }

    /// Failed calls are not recorded; bash calls use a fixed command class,
    /// other tools their name; nothing else of the command is kept.
    #[test]
    fn failed_calls_are_skipped_and_classes_are_plain() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("transcript.jsonl");
        let mut lines = vec![json!({"type":"session","cwd":"/work/nanopi"})];
        lines.extend(call("ok1", "bash", "cargo build --release --token sk-x", "2026-01-01T00:00:00Z", "2026-01-01T00:00:10Z", false));
        lines.extend(call("bad", "bash", "cargo build", "2026-01-01T00:01:00Z", "2026-01-01T00:01:50Z", true));
        lines.extend(call("r1", "read", "", "2026-01-01T00:02:00Z", "2026-01-01T00:02:01Z", false));
        write(&t, &lines);
        let got: Vec<_> = TranscriptDurations::default().poll(&t, &[], "nanopi").into_iter().map(|(s, _)| (s.tool, s.class, s.ms)).collect();
        assert_eq!(got, vec![("bash".into(), "cargo build".into(), 10_000), ("read".into(), "read".into(), 1_000)]);
    }

    #[test]
    fn grep_arguments_are_neither_stored_nor_used_for_active_lookup() {
        let _home = crate::TempNanopiHome::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let [start, end] = call("g", "bash", "grep secretword privatefile", "2026-01-01T00:00:00Z", "2026-01-01T00:00:03Z", false);
        write(&path, &[start]);
        let mut transcript = TranscriptDurations::default();
        assert!(transcript.poll(&path, &[], "nanopi").is_empty());
        let p = id(1);
        let journal = vec![
            TimelineLine::new(Kind::Boot, p, 1, 0),
            TimelineLine::new(Kind::Begin, p, 2, 0).span(8, Phase::Tool).tool(ToolKind::Bash).ids(Ids::new().with_tool_call(1, 1)),
        ];
        let (tool, class) = active_baseline_key(&live_view(&journal, 1_000), &journal, &transcript).unwrap();
        assert_eq!((tool.as_str(), class.as_str()), ("bash", "grep"));

        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "{end}").unwrap();
        submit_samples(RecordedCalls::default().fresh(transcript.poll(&path, &[], "nanopi")));

        let expected = lookup_expect("nanopi", &tool, &class).unwrap();
        assert_eq!((expected.calls, expected.avg_ms), (1, 3_000));
        let store = crate::stats::tool_durations::Store::open_default().unwrap();
        let rows = store.tool_durations(Some("nanopi"), None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].tool.as_str(), rows[0].class.as_str()), ("bash", "grep"));
        for arg in ["secretword", "privatefile"] {
            assert!(store.tool_durations(Some("nanopi"), Some(arg), 10).unwrap().is_empty());
        }
    }

    /// Foreground calls are timed by their timeline `Phase::Tool` span in
    /// milliseconds, not by the whole-second transcript timestamps; a call
    /// whose span has not ended waits, and is still recorded once.
    #[test]
    fn foreground_calls_use_timeline_milliseconds() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("transcript.jsonl");
        let mut lines = Vec::new();
        // Same second: the transcript alone would say 0 ms / 1 000 ms.
        lines.extend(call("a", "read", "", "2026-01-01T00:00:00Z", "2026-01-01T00:00:00Z", false));
        lines.extend(call("b", "bash", "cd x && cargo test", "2026-01-01T00:00:01Z", "2026-01-01T00:00:02Z", false));
        lines.extend(call("c", "bash", "ls", "2026-01-01T00:00:03Z", "2026-01-01T00:00:04Z", false));
        write(&t, &lines);
        let p = id(1);
        let tool = |seq, span, call, kind, t0: u64, t1: u64| [
            TimelineLine::new(Kind::Begin, p, seq, t0).span(span, Phase::Tool).tool(kind).ids(Ids::new().with_tool_call(call, 1)),
            TimelineLine::new(Kind::End, p, seq + 1, t1).span(span, Phase::Tool).tool(kind).ids(Ids::new().with_tool_call(call, 1))
                .outcome(Outcome::Ok).from_mono(t0).fields(Fields::default()),
        ];
        let mut journal = vec![TimelineLine::new(Kind::Boot, p, 1, 0)];
        journal.extend(tool(2, 4, 1, ToolKind::Read, 100, 137));
        journal.extend(tool(4, 5, 2, ToolKind::Bash, 1_000, 1_850));
        // Call 3's span is still open on this poll.
        journal.push(TimelineLine::new(Kind::Begin, p, 6, 3_000).span(6, Phase::Tool).tool(ToolKind::Bash).ids(Ids::new().with_tool_call(3, 1)));
        let mut transcript = TranscriptDurations::default();
        let mut seen = RecordedCalls::default();
        let got: Vec<_> = seen.fresh(transcript.poll(&t, &journal, "nanopi")).into_iter().map(|s| (s.tool, s.class, s.ms)).collect();
        assert_eq!(got, vec![("read".into(), "read".into(), 37), ("bash".into(), "cargo test".into(), 850)]);
        journal.extend(tool(6, 6, 3, ToolKind::Bash, 3_000, 3_004)[1..].iter().cloned());
        let got: Vec<_> = seen.fresh(transcript.poll(&t, &journal, "nanopi")).into_iter().map(|s| (s.class, s.ms)).collect();
        assert_eq!(got, vec![("ls".into(), 4)]);
        assert!(seen.fresh(transcript.poll(&t, &journal, "nanopi")).is_empty(), "each call once");
        // A fresh reader over the same files yields the same keys: not re-recorded.
        assert!(seen.fresh(TranscriptDurations::default().poll(&t, &journal, "nanopi")).is_empty());
    }

    /// The same call seen on two polls is written once.
    #[test]
    fn a_call_is_recorded_once_across_polls() {
        let _home = crate::TempNanopiHome::new();
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("transcript.jsonl");
        let mut lines = Vec::new();
        lines.extend(call("c1", "bash", "cargo test", "2026-01-01T00:00:00Z", "2026-01-01T00:01:00Z", false));
        write(&t, &lines);
        let mut seen = RecordedCalls::default();
        let first = seen.fresh(TranscriptDurations::default().poll(&t, &[], "nanopi"));
        assert_eq!(first.len(), 1);
        submit_samples(first);
        let again = seen.fresh(TranscriptDurations::default().poll(&t, &[], "nanopi"));
        assert!(again.is_empty(), "already recorded");
        submit_samples(again);
        lines.extend(call("c2", "bash", "cargo test", "2026-01-01T00:02:00Z", "2026-01-01T00:02:30Z", false));
        write(&t, &lines);
        submit_samples(seen.fresh(TranscriptDurations::default().poll(&t, &[], "nanopi")));
        let r = row("nanopi", "bash", "cargo test").unwrap();
        assert_eq!((r.calls, r.total_ms, r.max_ms, r.last_ms), (2, 90_000, 60_000, 30_000));
    }

    #[test]
    fn incremental_reader_keeps_unfinished_calls_and_partial_lines() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let [start, end] = call("c", "bash", "cargo test", "2026-01-01T00:00:00Z", "2026-01-01T00:00:03Z", false);
        write(&path, &[start]);
        let mut transcript = TranscriptDurations::default();
        assert!(transcript.poll(&path, &[], "nanopi").is_empty());
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        write!(file, "{end}").unwrap();
        assert!(transcript.poll(&path, &[], "nanopi").is_empty());
        writeln!(file).unwrap();
        let samples = transcript.poll(&path, &[], "nanopi");
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].0.ms, 3_000);
        assert!(transcript.poll(&path, &[], "nanopi").is_empty());
    }

    /// A foreground `cargo test` and a background `cargo test` job land in
    /// the same `tool = bash` row; a job is recorded once.
    #[test]
    fn foreground_and_job_runs_share_one_row() {
        let _home = crate::TempNanopiHome::new();
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("transcript.jsonl");
        let job = id(3);
        let mut lines = Vec::new();
        lines.extend(call("f1", "bash", "cargo test --lib", "2026-01-01T00:00:00Z", "2026-01-01T00:00:40Z", false));
        lines.push(json!({"type":"tool_call","id":"j","tool_name":"job_start","arguments":{"command":"cargo test --all"}}));
        lines.push(json!({"type":"tool_result","tool_call_id":"j","is_error":false,"content":json!({"job": job.to_hex(), "state":"running"}).to_string()}));
        write(&t, &lines);
        let p = id(1);
        let ids = Ids::new().with_job(job, id(4));
        let journal = vec![
            TimelineLine::new(Kind::Boot, p, 1, 0),
            TimelineLine::new(Kind::Begin, p, 2, 1_000).span(5, Phase::Job).tool(ToolKind::Bash).ids(ids),
            TimelineLine::new(Kind::End, p, 3, 61_000).span(5, Phase::Job).tool(ToolKind::Bash).ids(ids)
                .outcome(Outcome::Ok).from_mono(1_000).fields(Fields::default()),
        ];
        let mut seen = RecordedCalls::default();
        for _ in 0..2 {
            let mut transcript = TranscriptDurations::default();
            let mut samples = transcript.poll(&t, &[], "nanopi");
            samples.extend(transcript.completed_jobs(&journal, "nanopi"));
            submit_samples(seen.fresh(samples));
        }
        let r = row("nanopi", "bash", "cargo test").unwrap();
        assert_eq!((r.calls, r.total_ms, r.max_ms), (2, 100_000, 60_000), "{r:?}");
        assert!(row("nanopi", "job_start", "cargo test").is_none());
    }

    /// A failed job is not recorded.
    #[test]
    fn failed_jobs_are_not_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("transcript.jsonl");
        let job = id(3);
        write(&t, &[
            json!({"type":"tool_call","id":"j","tool_name":"job_start","arguments":{"command":"cargo test"}}),
            json!({"type":"tool_result","tool_call_id":"j","is_error":false,"content":json!({"job": job.to_hex()}).to_string()}),
        ]);
        let p = id(1);
        let ids = Ids::new().with_job(job, id(4));
        let journal = vec![
            TimelineLine::new(Kind::Begin, p, 2, 0).span(5, Phase::Job).tool(ToolKind::Bash).ids(ids),
            TimelineLine::new(Kind::End, p, 3, 9_000).span(5, Phase::Job).tool(ToolKind::Bash).ids(ids)
                .outcome(Outcome::Error).from_mono(0).fields(Fields::default()),
        ];
        let mut transcript = TranscriptDurations::default();
        transcript.poll(&t, &[], "nanopi");
        assert!(transcript.completed_jobs(&journal, "nanopi").is_empty());
    }

    /// The active span's key: a running read is its own class; a running
    /// bash is its command class; a job is `bash` with its job's class.
    #[test]
    fn active_key_uses_the_span_tool_and_class() {
        let _home = crate::TempNanopiHome::new();
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("transcript.jsonl");
        write(&t, &[json!({"type":"tool_call","id":"b","tool_name":"bash","arguments":{"command":"cargo build -q"}})]);
        let p = id(1);
        let read = vec![
            TimelineLine::new(Kind::Boot, p, 1, 0),
            TimelineLine::new(Kind::Begin, p, 2, 0).span(7, Phase::Tool).tool(ToolKind::Read),
        ];
        let mut transcript = TranscriptDurations::default();
        transcript.poll(&t, &[], "nanopi");
        let key = active_baseline_key(&live_view(&read, 1_000), &read, &transcript).unwrap();
        assert_eq!((key.0.as_str(), key.1.as_str()), ("read", "read"));
        let bash = vec![
            TimelineLine::new(Kind::Boot, p, 1, 0),
            TimelineLine::new(Kind::Begin, p, 2, 0).span(8, Phase::Tool).tool(ToolKind::Bash).ids(Ids::new().with_tool_call(1, 1)),
        ];
        let key = active_baseline_key(&live_view(&bash, 1_000), &bash, &transcript).unwrap();
        assert_eq!((key.0.as_str(), key.1.as_str()), ("bash", "cargo build"));
        // Lookups: no row yet is `calls: 0`; after a record it is known.
        assert_eq!(lookup_expect("nanopi", "bash", "cargo build").unwrap().calls, 0);
        submit_samples(vec![crate::stats::tool_durations::ToolSample { repo: "nanopi".into(), tool: "bash".into(), class: "cargo build".into(), ms: 45_000 }]);
        let x = lookup_expect("nanopi", "bash", "cargo build").unwrap();
        assert!(x.known());
        assert_eq!((x.calls, x.avg_ms), (1, 45_000));
        assert_eq!(lookup_expect("nanopi", "read", "read").unwrap().calls, 0, "a read is not judged by bash");
    }
}
