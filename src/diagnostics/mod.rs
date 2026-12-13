//! Opt-in local measurements. Producers never wait for disk.
//! The writer/watchdog uses an OS thread, independent of Tokio/TUI progress.
//!
//! Off unless `--diagnostics DIR` / `NANOPI_DIAGNOSTICS_DIR` is explicitly
//! set; while off every hook is one `OnceLock::get` and returns. Two levels:
//! - `basic` (default once enabled): fixed categories (`Metric`, `Label`)
//!   and numbers only; content-free.
//! - `detailed` (opt-in, for local troubleshooting): also a few bounded text
//!   fields (`Detail`) with best-effort masking: tool name, bash command
//!   prefix, model, account, provider error text, retry reason, file
//!   basename, session id. Prompts, replies, tool output, file contents,
//!   credentials, env values and URLs are not deliberately collected, but
//!   may appear incidentally: truncation and masking do not guarantee
//!   removal of secrets, paths, quoted/positional command arguments, or user
//!   data echoed by a provider. The same caveat covers the event logs,
//!   `summary.json` and `--diagnostics-summary` output (detail value counts);
//!   review and redact them before sharing.
mod summary;
pub use summary::summarize;

use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

tokio::task_local! { static PARENT_SPAN: Cell<u64>; }

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const FILE_COUNT: usize = 3;
const QUEUE_CAPACITY: usize = 1024;
const COMPLETED_RUNS: usize = 8;
const ABANDONED_RUNS: usize = 8;
static ACTIVE: OnceLock<Arc<Shared>> = OnceLock::new();

/// Fixed categories and numeric fields; the only data written at `basic`.
/// Never pass an error string, URL, tool argument, prompt, path or content
/// here. Text goes only through `Detail`, recorded only at `detailed`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    Run,
    Turn,
    ProviderRequest,
    HttpHeaders,
    FirstByte,
    FirstContent,
    ResponseBody,
    RetryBackoff,
    ToolCall,
    ToolExecute,
    BashOutput,
    ReadInput,
    Redraw,
    TickGap,
    Queues,
    NoticeDropped,
    SteerQueued,
    Resource,
    EventLoopStalled,
    EventLoopRecovered,
    CancelRequested,
    StreamIdleTimeout,
    FinishGraceExpired,
    AutoContinue,
    RetryScheduled,
    ProviderError,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    Error,
    Incomplete,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Label {
    None,
    Openai,
    Anthropic,
    Bash,
    Read,
    Write,
    Edit,
    Find,
    Grep,
    Ls,
    External,
}

pub fn tool_label(name: &str) -> Label {
    match name {
        "bash" => Label::Bash,
        "read" => Label::Read,
        "write" => Label::Write,
        "edit" => Label::Edit,
        "find" => Label::Find,
        "grep" => Label::Grep,
        "ls" => Label::Ls,
        _ => Label::External,
    }
}

#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct Numbers {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_depth: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steer_depth: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub follow_up_depth: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rss_kib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peak_rss_kib: Option<u64>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiPhase {
    Tick,
    Keyboard,
    AgentEvent,
    Render,
    Other,
}

static UI_PHASE: AtomicU64 = AtomicU64::new(4);
pub async fn scope<F: Future>(parent_id: u64, future: F) -> F::Output {
    if parent_id == 0 {
        future.await
    } else {
        PARENT_SPAN.scope(Cell::new(parent_id), future).await
    }
}
pub fn ui_phase(phase: UiPhase) {
    if enabled() {
        UI_PHASE.store(phase as u64, Relaxed);
    }
}
fn current_ui_phase() -> UiPhase {
    match UI_PHASE.load(Relaxed) {
        0 => UiPhase::Tick,
        1 => UiPhase::Keyboard,
        2 => UiPhase::AgentEvent,
        3 => UiPhase::Render,
        _ => UiPhase::Other,
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Record {
    pub schema_version: u8,
    pub timestamp: String,
    pub run_id: String,
    pub build: String,
    pub pid: u32,
    pub seq: u64,
    pub uptime_ms: u64,
    pub operation: Metric,
    pub label: Label,
    pub outcome: Outcome,
    pub span_id: u64,
    #[serde(default)]
    pub parent_span_id: u64,
    pub duration_ms: Option<f64>,
    pub numbers: Numbers,
    pub dropped_total: u64,
    pub writer_errors: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_phase: Option<UiPhase>,
    /// Only at `detailed` level; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Detail>,
}

/// Diagnostics level: `basic` (numbers and fixed categories only) or
/// `detailed` (adds bounded `Detail` text fields with best-effort masking).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Level {
    #[default]
    Basic,
    Detailed,
}

impl Level {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "basic" => Some(Self::Basic),
            "detailed" => Some(Self::Detailed),
            _ => None,
        }
    }
}

/// Longest text kept in any `Detail` field, in chars.
pub const DETAIL_CAP: usize = 200;
/// Longest bash command prefix kept, in chars.
pub const COMMAND_PREFIX_CAP: usize = 80;

/// Bounded context fields for the `detailed` level. Every setter caps and
/// cleans its input; error, reason and command text also goes through the
/// provider error scrubber (URLs, Bearer/authorization values, keys,
/// high-entropy runs). That masking is best effort: secrets in other shapes,
/// paths and quoted/positional arguments inside a command prefix, and user
/// data echoed in provider errors can survive. The `file` field keeps only
/// a basename; other fields are not path-stripped.
#[derive(Default, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Detail {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

/// One line, printable, at most `cap` chars.
fn bounded(text: &str, cap: usize) -> Option<String> {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let out: String = collapsed.chars().take(cap).collect();
    (!out.is_empty()).then_some(out)
}

/// Identifier-like text (tool, model, account, session, basename): kept
/// verbatim but bounded. Anything that looks like a URL, an
/// authorization value or a key is dropped, not stored.
fn bounded_name(text: &str) -> Option<String> {
    let value = bounded(text, DETAIL_CAP)?;
    let lower = value.to_ascii_lowercase();
    if lower.contains("://") || lower.contains("bearer") || value.contains(' ') {
        return None;
    }
    // Scrubbing would mask it: it carries a credential-shaped run.
    // (UUID-shaped ids are not credentials, so check them first.)
    let uuid_like = value.len() == 36 && value.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    (uuid_like || crate::provider::scrub_error_text(&value) == value).then_some(value)
}

impl Detail {
    pub fn tool(mut self, name: &str) -> Self {
        self.tool = bounded_name(name);
        self
    }
    /// The scrubbed command, cut to `COMMAND_PREFIX_CAP` chars. Values of
    /// `NAME=value` words (environment assignments) are masked as well.
    pub fn command(mut self, command: &str) -> Self {
        let flat = bounded(command, 4 * DETAIL_CAP).unwrap_or_default();
        let masked: Vec<String> = flat
            .split(' ')
            .map(|word| match word.split_once('=') {
                Some((name, _))
                    if !name.is_empty()
                        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                        && !name.starts_with(|c: char| c.is_ascii_digit()) =>
                {
                    format!("{name}=***")
                }
                _ => word.to_owned(),
            })
            .collect();
        self.command = bounded(&crate::provider::scrub_error_text(&masked.join(" ")), COMMAND_PREFIX_CAP);
        self
    }
    pub fn model(mut self, model: &str) -> Self {
        self.model = bounded_name(model);
        self
    }
    pub fn account(mut self, account: &str) -> Self {
        self.account = bounded_name(account);
        self
    }
    pub fn error(mut self, text: &str) -> Self {
        let flat = bounded(text, 4 * DETAIL_CAP).unwrap_or_default();
        self.error = bounded(&crate::provider::scrub_error_text(&flat), DETAIL_CAP);
        self
    }
    pub fn reason(mut self, text: &str) -> Self {
        let flat = bounded(text, 4 * DETAIL_CAP).unwrap_or_default();
        self.reason = bounded(&crate::provider::scrub_error_text(&flat), DETAIL_CAP);
        self
    }
    /// Basename only; the directory part of a path is never kept.
    pub fn file(mut self, path: &str) -> Self {
        let base = path.rsplit(['/', '\\']).find(|p| !p.is_empty()).unwrap_or("");
        self.file = bounded_name(base);
        self
    }
    pub fn session(mut self, id: &str) -> Self {
        self.session = bounded_name(id);
        self
    }
    /// Tool name, plus the command prefix (bash) or file basename (path
    /// tools) taken from the call's arguments. Nothing else is read.
    pub fn for_tool_call(name: &str, arguments: &serde_json::Value) -> Self {
        let detail = Self::default().tool(name);
        match (name, arguments.get("command"), arguments.get("path")) {
            ("bash", Some(serde_json::Value::String(command)), _) => detail.command(command),
            ("read" | "write" | "edit" | "ls" | "find" | "grep", _, Some(serde_json::Value::String(path))) => {
                detail.file(path)
            }
            _ => detail,
        }
    }
    fn merge(&mut self, other: Detail) {
        macro_rules! take { ($($f:ident),*) => { $( if other.$f.is_some() { self.$f = other.$f; } )* } }
        take!(tool, command, model, account, error, reason, file, session);
    }
}


struct Shared {
    tx: mpsc::SyncSender<Record>,
    started: Instant,
    run_id: String,
    seq: AtomicU64,
    ids: AtomicU64,
    dropped: AtomicU64,
    writer_errors: AtomicU64,
    stop: AtomicBool,
    tui: AtomicBool,
    heartbeat_ms: AtomicU64,
    level: Level,
}

impl Shared {
    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
    fn record(
        &self,
        operation: Metric,
        label: Label,
        outcome: Outcome,
        span_id: u64,
        duration_ms: Option<f64>,
        numbers: Numbers,
    ) -> Record {
        Record {
            schema_version: 1,
            timestamp: crate::util::time::now_iso8601(),
            run_id: self.run_id.clone(),
            build: crate::build_id().to_owned(),
            pid: std::process::id(),
            seq: self.seq.fetch_add(1, Relaxed),
            uptime_ms: self.now_ms(),
            operation,
            label,
            outcome,
            span_id,
            parent_span_id: PARENT_SPAN.try_with(|parent| parent.get()).unwrap_or(0),
            duration_ms,
            numbers,
            dropped_total: self.dropped.load(Relaxed),
            writer_errors: self.writer_errors.load(Relaxed),
            ui_phase: if self.tui.load(Relaxed) {
                Some(current_ui_phase())
            } else {
                None
            },
            detail: None,
        }
    }
    fn send(&self, record: Record) {
        if self.tx.try_send(record).is_err() {
            self.dropped.fetch_add(1, Relaxed);
        }
    }
}

/// Kept by main through every exit path. Disk failure never fails a model
/// request; shutdown waits at most 1500ms for the bounded writer queue.
pub struct Guard {
    shared: Arc<Shared>,
    done: mpsc::Receiver<()>,
}
impl Drop for Guard {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        let _ = self.done.recv_timeout(Duration::from_millis(1500));
    }
}

pub fn enabled() -> bool {
    ACTIVE.get().is_some()
}

/// True only at the `detailed` level. Callers build `Detail` values only
/// behind this check (or inside the closures below), so the basic level
/// never formats any text.
pub fn detailed() -> bool {
    ACTIVE.get().is_some_and(|s| s.level == Level::Detailed)
}

pub fn init(directory: &Path, level: Level) -> io::Result<Guard> {
    let (guard, _) = start(directory, MAX_FILE_BYTES, QUEUE_CAPACITY, level)?;
    if ACTIVE.set(guard.shared.clone()).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "diagnostics already initialized",
        ));
    }
    Ok(guard)
}

fn private_directory(path: &Path) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "diagnostics needs a real directory",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.mode() & 0o077 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "diagnostics directory must be private (0700)",
                ));
            }
        }
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn start(
    directory: &Path,
    file_cap: u64,
    queue_cap: usize,
    level: Level,
) -> io::Result<(Guard, PathBuf)> {
    private_directory(directory)?;
    prune(directory);
    let run_id = crate::util::uuid::v7().to_string();
    let run = directory.join(format!("run-{run_id}"));
    private_directory(&run)?;
    let mut writer = RotatingWriter::new(&run, file_cap)?;
    let mut active = private_file(&run.join("active"))?;
    writeln!(active, "{}", std::process::id())?;
    active.sync_all()?;
    let (tx, rx) = mpsc::sync_channel(queue_cap);
    let (done_tx, done) = mpsc::channel();
    let shared = Arc::new(Shared {
        tx,
        started: Instant::now(),
        run_id,
        seq: AtomicU64::new(0),
        ids: AtomicU64::new(1),
        dropped: AtomicU64::new(0),
        writer_errors: AtomicU64::new(0),
        stop: AtomicBool::new(false),
        tui: AtomicBool::new(false),
        heartbeat_ms: AtomicU64::new(0),
        level,
    });
    let thread_shared = shared.clone();
    let thread_run = run.clone();
    std::thread::Builder::new()
        .name("nanopi-diagnostics".into())
        .spawn(move || {
            let shared = thread_shared;
            let mut monitor = Monitor::default();
            let mut sampled = Instant::now();
            write_record(
                &mut writer,
                &shared,
                &shared.record(
                    Metric::Run,
                    Label::None,
                    Outcome::Incomplete,
                    0,
                    None,
                    Numbers::default(),
                ),
            );
            loop {
                match rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(record) => write_record(&mut writer, &shared, &record),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                monitor.poll(&shared, &mut writer);
                if sampled.elapsed() >= Duration::from_secs(2) {
                    let numbers = resource_usage();
                    write_record(
                        &mut writer,
                        &shared,
                        &shared.record(
                            Metric::Resource,
                            Label::None,
                            Outcome::Ok,
                            0,
                            None,
                            numbers,
                        ),
                    );
                    sampled = Instant::now();
                }
                if shared.stop.load(Relaxed) {
                    // Producers are stopped by main's guard lifetime. The
                    // finite drain also protects shutdown against stray tasks.
                    for record in rx.try_iter().take(QUEUE_CAPACITY) {
                        write_record(&mut writer, &shared, &record);
                    }
                    write_record(
                        &mut writer,
                        &shared,
                        &shared.record(
                            Metric::Run,
                            Label::None,
                            Outcome::Ok,
                            0,
                            Some(shared.started.elapsed().as_secs_f64() * 1000.0),
                            resource_usage(),
                        ),
                    );
                    if let Some(file) = writer.file.as_mut() {
                        let _ = file.flush();
                    }
                    let summary = std::mem::take(&mut writer.collector).value(
                        &shared.run_id,
                        shared.dropped.load(Relaxed),
                        shared.writer_errors.load(Relaxed),
                    );
                    if write_summary(&thread_run, &summary).is_ok() {
                        let _ = private_file(&thread_run.join("completed"));
                    } else {
                        shared.writer_errors.fetch_add(1, Relaxed);
                    }
                    let _ = fs::remove_file(thread_run.join("active"));
                    if let Some(parent) = thread_run.parent() {
                        prune(parent);
                    }
                    break;
                }
            }
            let _ = done_tx.send(());
        })?;
    Ok((Guard { shared, done }, run))
}

fn private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

struct RotatingWriter {
    run: PathBuf,
    file: Option<File>,
    size: u64,
    cap: u64,
    collector: summary::Collector,
}
impl RotatingWriter {
    fn new(run: &Path, cap: u64) -> io::Result<Self> {
        Ok(Self {
            run: run.into(),
            file: Some(private_file(&run.join("events.jsonl"))?),
            size: 0,
            cap,
            collector: Default::default(),
        })
    }
    fn write(&mut self, record: &Record) -> io::Result<()> {
        self.collector.push(record);
        let mut bytes = serde_json::to_vec(record)?;
        bytes.push(b'\n');
        if bytes.len() as u64 > self.cap {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record too large",
            ));
        }
        if self.size + bytes.len() as u64 > self.cap {
            self.file.take();
            for i in (1..FILE_COUNT).rev() {
                let dest = self.run.join(format!("events.{i}.jsonl"));
                let source = if i == 1 {
                    self.run.join("events.jsonl")
                } else {
                    self.run.join(format!("events.{}.jsonl", i - 1))
                };
                if dest.exists() {
                    fs::remove_file(&dest)?;
                }
                if source.exists() {
                    fs::rename(source, dest)?;
                }
            }
            self.file = Some(private_file(&self.run.join("events.jsonl"))?);
            self.size = 0;
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("diagnostics writer unavailable"))?;
        file.write_all(&bytes)?;
        self.size += bytes.len() as u64;
        Ok(())
    }
}

fn write_summary(run: &Path, summary: &serde_json::Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(summary)?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "diagnostics summary exceeds its size limit",
        ));
    }
    let temp = run.join(format!(".summary-{}.tmp", std::process::id()));
    let mut file = private_file(&temp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temp, run.join("summary.json"))
}

fn write_record(writer: &mut RotatingWriter, shared: &Shared, record: &Record) {
    if writer.write(record).is_err() {
        shared.writer_errors.fetch_add(1, Relaxed);
    }
}

fn prune(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut completed = Vec::new();
    let mut abandoned = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry
            .file_type()
            .is_ok_and(|t| t.is_dir() && !t.is_symlink())
            || !entry
                .file_name()
                .to_str()
                .is_some_and(|s| s.starts_with("run-"))
        {
            continue;
        }
        if path.join("active").exists() {
            let pid = fs::read_to_string(path.join("active"))
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok());
            if pid.is_some_and(pid_alive) {
                continue;
            }
            abandoned.push(path);
        } else if path.join("completed").is_file() {
            completed.push(path);
        } else {
            abandoned.push(path);
        }
    }
    completed.sort();
    let remove = completed.len().saturating_sub(COMPLETED_RUNS);
    for path in completed.into_iter().take(remove) {
        let _ = fs::remove_dir_all(path);
    }
    abandoned.sort();
    let remove = abandoned.len().saturating_sub(ABANDONED_RUNS);
    for path in abandoned.into_iter().take(remove) {
        let _ = fs::remove_dir_all(path);
    }
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 performs only an existence/permission check.
        let result = unsafe { libc::kill(pid, 0) };
        result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        let query = format!("PID eq {pid}");
        std::process::Command::new("tasklist")
            .args(["/FI", &query, "/FO", "CSV", "/NH"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .is_some_and(|o| {
                let text = String::from_utf8_lossy(&o.stdout);
                text.lines().any(|line| {
                    line.starts_with('"')
                        && line
                            .split(',')
                            .nth(1)
                            .is_some_and(|field| field.trim_matches('"') == pid.to_string())
                })
            })
    }
    #[cfg(not(any(unix, windows)))]
    {
        true
    }
}

pub fn emit(operation: Metric, label: Label, numbers: Numbers) {
    if let Some(shared) = ACTIVE.get() {
        shared.send(shared.record(operation, label, Outcome::Ok, 0, None, numbers));
    }
}

/// `emit` plus detail fields, which are dropped unless the level is
/// `detailed`. The closure only runs at that level.
pub fn emit_detail(operation: Metric, label: Label, numbers: Numbers, detail: impl FnOnce() -> Detail) {
    if let Some(shared) = ACTIVE.get() {
        let mut record = shared.record(operation, label, Outcome::Ok, 0, None, numbers);
        if shared.level == Level::Detailed {
            record.detail = Some(detail());
        }
        shared.send(record);
    }
}

/// The span id set by the nearest enclosing `scope`, or 0.
#[cfg(test)]
pub fn current_parent() -> u64 {
    PARENT_SPAN.try_with(|parent| parent.get()).unwrap_or(0)
}

pub fn observe_duration(operation: Metric, duration: Duration) {
    if let Some(shared) = ACTIVE.get() {
        shared.send(shared.record(
            operation,
            Label::None,
            Outcome::Ok,
            0,
            Some(duration.as_secs_f64() * 1000.0),
            Numbers::default(),
        ));
    }
}

pub struct Span {
    shared: Option<Arc<Shared>>,
    operation: Metric,
    label: Label,
    id: u64,
    started: Option<Instant>,
    outcome: Outcome,
    numbers: Numbers,
    parent: u64,
    detail: Option<Detail>,
}
impl Span {
    pub fn new(operation: Metric, label: Label) -> Self {
        let shared = ACTIVE.get().cloned();
        let started = shared.as_ref().map(|_| Instant::now());
        let id = shared.as_ref().map_or(0, |s| s.ids.fetch_add(1, Relaxed));
        let parent = PARENT_SPAN.try_with(|span| span.get()).unwrap_or(0);
        Self {
            shared,
            operation,
            label,
            id,
            started,
            outcome: Outcome::Incomplete,
            numbers: Numbers::default(),
            parent,
            detail: None,
        }
    }
    /// Attach detail fields; the closure runs only at the `detailed` level.
    pub fn detail(&mut self, detail: impl FnOnce() -> Detail) {
        if self.shared.as_ref().is_some_and(|s| s.level == Level::Detailed) {
            let d = detail();
            match self.detail.as_mut() {
                Some(existing) => existing.merge(d),
                None => self.detail = Some(d),
            }
        }
    }
    pub fn id(&self) -> u64 {
        self.id
    }
    pub fn child(&self, operation: Metric, label: Label) -> Self {
        let mut span = Self::new(operation, label);
        span.parent = self.id;
        span
    }
    pub fn finish(&mut self, ok: bool) {
        self.outcome = if ok { Outcome::Ok } else { Outcome::Error };
    }
    pub fn numbers(&mut self) -> &mut Numbers {
        &mut self.numbers
    }
}
impl Drop for Span {
    fn drop(&mut self) {
        if let (Some(shared), Some(started)) = (&self.shared, self.started) {
            let mut record = shared.record(
                self.operation,
                self.label,
                self.outcome,
                self.id,
                Some(started.elapsed().as_secs_f64() * 1000.0),
                self.numbers.clone(),
            );
            record.parent_span_id = self.parent;
            record.detail = self.detail.take();
            shared.send(record);
        }
    }
}

/// A retry sleep, recorded as a `RetryBackoff` span under `parent`.
pub async fn backoff(delay: Duration, label: Label, parent: u64) {
    let mut span = Span::new(Metric::RetryBackoff, label);
    if parent != 0 {
        span.parent = parent;
    }
    tokio::time::sleep(delay).await;
    span.finish(true);
}

/// Label for a provider id (`Provider::id`).
pub fn provider_label(id: &str) -> Label {
    match id {
        "anthropic" => Label::Anthropic,
        "openai" => Label::Openai,
        _ => Label::External,
    }
}

/// Aggregates bytes and first-byte latency without logging each delta.
pub struct Body {
    span: Span,
    first: bool,
}
impl Body {
    pub fn new(label: Label, parent: u64) -> Self {
        let mut span = Span::new(Metric::ResponseBody, label);
        span.parent = parent;
        Self { span, first: true }
    }
    pub fn chunk(&mut self, bytes: usize) {
        if self.first {
            if let (Some(shared), Some(started)) = (&self.span.shared, self.span.started) {
                let mut record = shared.record(
                    Metric::FirstByte,
                    self.span.label,
                    Outcome::Ok,
                    self.span.id,
                    Some(started.elapsed().as_secs_f64() * 1000.0),
                    Numbers::default(),
                );
                record.parent_span_id = self.span.parent;
                shared.send(record);
            }
            self.first = false;
        }
        *self.span.numbers.bytes.get_or_insert(0) += bytes as u64;
        *self.span.numbers.items.get_or_insert(0) += 1;
    }
    pub fn finish(&mut self, ok: bool) {
        self.span.finish(ok);
    }
}

pub struct TuiGuard;
pub fn tui_start() -> TuiGuard {
    if let Some(shared) = ACTIVE.get() {
        shared.heartbeat_ms.store(shared.now_ms(), Relaxed);
        shared.tui.store(true, Relaxed);
    }
    TuiGuard
}
impl Drop for TuiGuard {
    fn drop(&mut self) {
        if let Some(shared) = ACTIVE.get() {
            shared.tui.store(false, Relaxed);
        }
    }
}
pub fn heartbeat() {
    if let Some(shared) = ACTIVE.get() {
        shared.heartbeat_ms.store(shared.now_ms(), Relaxed);
    }
}

#[derive(Default)]
struct Monitor {
    stalled_since_ms: Option<u64>,
}
impl Monitor {
    fn poll(&mut self, shared: &Shared, writer: &mut RotatingWriter) {
        let now = shared.now_ms();
        let lag = now.saturating_sub(shared.heartbeat_ms.load(Relaxed));
        let stalled = shared.tui.load(Relaxed) && lag > 2000;
        if stalled && self.stalled_since_ms.is_none() {
            self.stalled_since_ms = Some(now.saturating_sub(lag));
            write_record(
                writer,
                shared,
                &shared.record(
                    Metric::EventLoopStalled,
                    Label::None,
                    Outcome::Ok,
                    0,
                    Some(lag as f64),
                    Numbers::default(),
                ),
            );
        } else if !stalled {
            if let Some(since) = self.stalled_since_ms.take() {
                write_record(
                    writer,
                    shared,
                    &shared.record(
                        Metric::EventLoopRecovered,
                        Label::None,
                        Outcome::Ok,
                        0,
                        Some(now.saturating_sub(since) as f64),
                        Numbers::default(),
                    ),
                );
            }
        }
    }
}

fn resource_usage() -> Numbers {
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))] // filled only on linux
    let mut numbers = Numbers::default();
    #[cfg(target_os = "linux")]
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if line.starts_with("VmRSS:") {
                numbers.rss_kib = line.split_whitespace().nth(1).and_then(|v| v.parse().ok());
            }
            if line.starts_with("VmHWM:") {
                numbers.peak_rss_kib = line.split_whitespace().nth(1).and_then(|v| v.parse().ok());
            }
        }
    }
    numbers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(run: &Path) -> Vec<Record> {
        let mut out = Vec::new();
        for name in ["events.2.jsonl", "events.1.jsonl", "events.jsonl"] {
            if let Ok(text) = fs::read_to_string(run.join(name)) {
                out.extend(
                    text.lines()
                        .map(|s| serde_json::from_str::<Record>(s).unwrap()),
                );
            }
        }
        out
    }

    /// The unit-test process never calls `init`, so this is the disabled
    /// path every production hook takes by default: nothing is allocated,
    /// timed or queued.
    #[test]
    fn hooks_are_inert_while_disabled() {
        assert!(!enabled());
        let mut span = Span::new(Metric::ToolCall, Label::Bash);
        assert_eq!(span.id(), 0);
        assert!(span.shared.is_none() && span.started.is_none());
        span.finish(true);
        drop(span);
        emit(Metric::Queues, Label::None, Numbers::default());
        observe_duration(Metric::TickGap, Duration::from_millis(5));
        heartbeat();
        let _tui = tui_start();
        let mut body = Body::new(Label::Openai, 0);
        body.chunk(10);
        assert!(body.span.numbers.bytes.is_some(), "counted locally, never sent");
        assert_eq!(current_parent(), 0);
    }

    #[test]
    fn detail_fields_are_scrubbed_and_bounded() {
        let d = Detail::for_tool_call(
            "bash",
            &serde_json::json!({"command": "API_TOKEN=hunter2secret curl -H 'Authorization: Bearer abcDEF123456789xyz' https://user:pw@api.example.com/v1?key=sk-live0123456789abcdef && echo done"}),
        );
        let command = d.command.unwrap();
        assert!(command.chars().count() <= COMMAND_PREFIX_CAP, "{command}");
        assert!(command.starts_with("API_TOKEN=*** curl"), "{command}");
        for secret in ["hunter2secret", "abcDEF123456789xyz", "example.com", "user:pw", "sk-live"] {
            assert!(!command.contains(secret), "{secret} in {command}");
        }
        assert_eq!(d.tool.as_deref(), Some("bash"));

        let d = Detail::for_tool_call("read", &serde_json::json!({"path": "/home/someone/private/notes.txt"}));
        assert_eq!(d.file.as_deref(), Some("notes.txt"));
        assert!(d.command.is_none());

        let d = Detail::for_tool_call("mcp__github__search", &serde_json::json!({"query": "secret words"}));
        assert_eq!(d.tool.as_deref(), Some("mcp__github__search"));
        assert!(d.command.is_none() && d.file.is_none());

        let long = format!("HTTP 401: Bearer sk-ant-0123456789abcdefghij at https://gateway.internal/x {}", "x ".repeat(500));
        let e = Detail::default().error(&long).error.unwrap();
        assert!(e.chars().count() <= DETAIL_CAP);
        assert!(!e.contains("sk-ant") && !e.contains("gateway.internal"), "{e}");
        let id = "01a254cf-075d-7462-a1d6-678950997338";
        assert_eq!(Detail::default().session(id).session.as_deref(), Some(id));
        assert_eq!(Detail::default().model("anthropic/claude-opus-4").model.as_deref(), Some("anthropic/claude-opus-4"));
        assert!(Detail::default().account("https://user@host/x").account.is_none());
        assert!(Detail::default().model("sk-ant-0123456789abcdefghij").model.is_none());
        let multi = Detail::default().reason("line one\nline\ttwo").reason.unwrap();
        assert_eq!(multi, "line one line two");
    }

    #[test]
    fn rotation_is_bounded_and_summary_admits_lost_history() {
        let home = tempfile::tempdir().unwrap();
        let run = home.path().join("run-fixture");
        fs::create_dir(&run).unwrap();
        let mut writer = RotatingWriter::new(&run, 1200).unwrap();
        let (tx, _) = mpsc::sync_channel(1);
        let shared = Shared {
            tx,
            started: Instant::now(),
            run_id: "fixture".into(),
            seq: AtomicU64::new(0),
            ids: AtomicU64::new(1),
            dropped: AtomicU64::new(0),
            writer_errors: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            tui: AtomicBool::new(false),
            heartbeat_ms: AtomicU64::new(0),
            level: Level::Basic,
        };
        for _ in 0..50 {
            writer
                .write(&shared.record(
                    Metric::ToolExecute,
                    Label::Read,
                    Outcome::Ok,
                    1,
                    Some(20.0),
                    Numbers::default(),
                ))
                .unwrap();
        }
        for entry in fs::read_dir(&run).unwrap().flatten() {
            assert!(entry.metadata().unwrap().len() <= 1200);
        }
        assert!(lines(&run).len() < 50);
        let summary = summarize(&run).unwrap();
        assert_eq!(summary["incomplete"], true);
        assert_eq!(summary["groups"][0]["stats"]["p95_ms"], 20.0);
    }

    #[test]
    fn full_run_summary_preserves_counts_when_detail_rotates() {
        let home = tempfile::tempdir().unwrap();
        let run = home.path().join("run-fixture");
        fs::create_dir(&run).unwrap();
        let mut writer = RotatingWriter::new(&run, 1200).unwrap();
        let (tx, _) = mpsc::sync_channel(1);
        let shared = Shared {
            tx,
            started: Instant::now(),
            run_id: "fixture".into(),
            seq: AtomicU64::new(0),
            ids: AtomicU64::new(1),
            dropped: AtomicU64::new(0),
            writer_errors: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            tui: AtomicBool::new(false),
            heartbeat_ms: AtomicU64::new(0),
            level: Level::Basic,
        };
        writer
            .write(&shared.record(
                Metric::Run,
                Label::None,
                Outcome::Incomplete,
                0,
                None,
                Numbers::default(),
            ))
            .unwrap();
        writer
            .write(&shared.record(
                Metric::Resource,
                Label::None,
                Outcome::Ok,
                0,
                None,
                Numbers {
                    rss_kib: Some(1024),
                    peak_rss_kib: Some(2048),
                    ..Default::default()
                },
            ))
            .unwrap();
        writer
            .write(&shared.record(
                Metric::EventLoopRecovered,
                Label::None,
                Outcome::Ok,
                0,
                Some(2400.0),
                Numbers::default(),
            ))
            .unwrap();
        for _ in 0..50 {
            writer
                .write(&shared.record(
                    Metric::ToolExecute,
                    Label::Read,
                    Outcome::Ok,
                    1,
                    Some(20.0),
                    Numbers::default(),
                ))
                .unwrap();
        }
        writer
            .write(&shared.record(
                Metric::Run,
                Label::None,
                Outcome::Ok,
                0,
                Some(100.0),
                Numbers::default(),
            ))
            .unwrap();
        let totals = std::mem::take(&mut writer.collector).value("fixture", 0, 0);
        write_summary(&run, &totals).unwrap();
        let summary = summarize(&run).unwrap();
        assert_eq!(summary["incomplete"], false);
        assert_eq!(summary["detail_history_incomplete"], true);
        assert_eq!(summary["summary_records"], 54);
        assert!(summary["records"].as_u64().unwrap() < 54);
        assert_eq!(summary["run_summaries"][0]["peak_rss_kib"], 2048);
        assert_eq!(summary["run_summaries"][0]["max_ui_stall_ms"], 2400);
        let group = summary["run_summaries"][0]["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["operation"] == "tool_execute")
            .unwrap();
        assert_eq!(group["stats"]["count"], 50);
    }

    #[test]
    fn full_run_summary_keeps_dropped_counts_even_when_details_are_gone() {
        let home = tempfile::tempdir().unwrap();
        let run = home.path().join("run-fixture");
        fs::create_dir(&run).unwrap();
        let mut collector = summary::Collector::default();
        let record = Record {
            schema_version: 1,
            timestamp: "2026-12-06T00:00:00Z".into(),
            run_id: "fixture".into(),
            build: "fixture-build".into(),
            pid: 1,
            seq: 0,
            uptime_ms: 1,
            operation: Metric::ProviderRequest,
            label: Label::Openai,
            outcome: Outcome::Error,
            span_id: 1,
            parent_span_id: 0,
            duration_ms: Some(10.0),
            numbers: Numbers::default(),
            dropped_total: 7,
            writer_errors: 2,
            ui_phase: None,
            detail: None,
        };
        for _ in 0..3 {
            collector.push(&record);
        }
        write_summary(&run, &collector.value("fixture", 7, 2)).unwrap();
        let summary = summarize(&run).unwrap();
        assert_eq!(summary["dropped_records"], 7);
        assert_eq!(summary["writer_errors"], 2);
        assert_eq!(summary["incomplete"], true);
        assert_eq!(summary["detail_history_incomplete"], true);
    }

    #[test]
    fn overflow_is_nonblocking_and_reported_on_shutdown() {
        let home = tempfile::tempdir().unwrap();
        let (guard, run) = start(&home.path().join("private"), 2048, 1, Level::Basic).unwrap();
        for _ in 0..30_000 {
            guard.shared.send(guard.shared.record(
                Metric::Queues,
                Label::None,
                Outcome::Ok,
                0,
                None,
                Numbers::default(),
            ));
        }
        assert!(guard.shared.dropped.load(Relaxed) > 0);
        drop(guard);
        assert!(!run.join("active").exists());
        assert!(run.join("completed").exists());
        assert!(
            summarize(&run).unwrap()["dropped_records"]
                .as_u64()
                .unwrap()
                > 0
        );
    }

    #[test]
    fn independent_monitor_detects_and_recovers_without_a_tokio_tick() {
        let home = tempfile::tempdir().unwrap();
        let (guard, run) = start(&home.path().join("private"), 20_000, 32, Level::Basic).unwrap();
        guard.shared.tui.store(true, Relaxed);
        let deadline = Instant::now() + Duration::from_secs(4);
        while !lines(&run)
            .iter()
            .any(|r| r.operation == Metric::EventLoopStalled)
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(30));
        }
        guard
            .shared
            .heartbeat_ms
            .store(guard.shared.now_ms(), Relaxed);
        let deadline = Instant::now() + Duration::from_secs(1);
        while !lines(&run)
            .iter()
            .any(|r| r.operation == Metric::EventLoopRecovered)
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(guard);
        let recovered = lines(&run)
            .into_iter()
            .find(|r| r.operation == Metric::EventLoopRecovered)
            .unwrap();
        assert!(
            recovered.duration_ms.unwrap() >= 2000.0,
            "recovery must retain the full stall duration"
        );
    }

    #[test]
    fn fresh_heartbeats_do_not_report_stalls() {
        let home = tempfile::tempdir().unwrap();
        let (guard, run) = start(&home.path().join("private"), 20_000, 32, Level::Basic).unwrap();
        guard.shared.tui.store(true, Relaxed);
        for _ in 0..12 {
            guard
                .shared
                .heartbeat_ms
                .store(guard.shared.now_ms(), Relaxed);
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(guard);
        assert!(!lines(&run)
            .iter()
            .any(|r| r.operation == Metric::EventLoopStalled));
    }

    #[test]
    fn prune_bounds_completed_and_abandoned_runs_but_keeps_live_runs() {
        let home = tempfile::tempdir().unwrap();
        for n in 0..10 {
            let dir = home.path().join(format!("run-{n:02}"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("completed"), b"").unwrap();
        }
        for name in ["run-unknown", "run-active"] {
            fs::create_dir(home.path().join(name)).unwrap();
        }
        for n in 0..10 {
            let dir = home.path().join(format!("run-dead-{n:02}"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("active"), b"4294967295\n").unwrap();
        }
        fs::write(
            home.path().join("run-active/active"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        prune(home.path());
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 17);
        assert!(home.path().join("run-unknown").exists());
        assert!(home.path().join("run-active").exists());
    }

    #[cfg(unix)]
    #[test]
    fn permissions_are_private_and_symlinks_are_rejected() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("private");
        let (guard, run) = start(&dir, 20_000, 32, Level::Basic).unwrap();
        drop(guard);
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(run.join("events.jsonl"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        symlink(&dir, home.path().join("link")).unwrap();
        assert!(start(&home.path().join("link"), 2000, 1, Level::Basic).is_err());
    }
}
