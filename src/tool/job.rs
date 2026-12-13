//! Managed background commands — the `job_*` tool group (design §6).
//!
//! A job is a shell command that outlives the tool call that started it.
//! `job_start` returns at once; the command keeps running in its own
//! process group, its output is spooled to a private file, and the model
//! reads it with `job_output` (byte cursor) or waits for it with
//! `job_wait`. `job_cancel` stops it, `job_list` shows what is running.
//!
//! Why a separate group instead of `bash { background: true }`: `bash`'s
//! contract is "output + exit status when done", and a flag would give one
//! tool two entirely different return shapes. Reading incrementally,
//! waiting and cancelling all need the job id as an argument anyway.
//!
//! ## Output and memory (design §6.2)
//!
//! The spill mechanism is `bash`'s, not a second copy: each job writes its
//! whole output to one 0600 file capped at [`bash::MAX_OVERFLOW_BYTES`]
//! (64 MiB) and keeps only a ≤30 KB tail preview in memory. Bytes past
//! the disk cap are still read from the pipe (so the writer never blocks)
//! and counted as `lost_bytes` — the tail, exactly as `bash` drops the
//! tail of an oversized result. The file belongs to the session, is never
//! archived and is deleted when the job is cleaned up, when the session
//! ends, or 10 minutes after it exited.
//!
//! ## Success is the exit code, nothing else (design §6.3)
//!
//! `exit_code == 0` → `outcome=ok`; non-zero → `error`; killed by a signal
//! → `error` with no exit code; our own deadline → `timeout`; cancelled →
//! `cancelled`. The output text is never scanned for "error" or "success".
//!
//! ## Processes (design §6.5)
//!
//! Reuses `bash`'s `pgroup`: the shell is the leader of its own process
//! group, the group is only signalled while the leader is unreaped (so a
//! recycled pid/pgid is never hit), and the leader is reaped only after
//! both pipes reach EOF. Cancel (and a timeout) is SIGTERM to the group,
//! a 3 s grace, then SIGKILL. Known limit, same as `bash`: a descendant
//! that leaves the group (`setsid`, `setpgid`, double-fork daemons) is
//! not reached — see `cancel_does_not_reach_a_setsid_descendant`.
//!
//! Jobs belong to the agent that started them: another agent cannot read,
//! wait on or cancel them, and there is no detach. Dropping the manager
//! (the agent's session ending) stops every job it still owns.
//!
//! ## Observation (design §6.7)
//!
//! Each job is one `Phase::Job` span in the worker timeline (`tool=bash`,
//! `out_bytes` progress, `end` carrying `outcome`/`exit_code`). The
//! `job_start`/`job_wait`/… tool spans carry the same `corr`, which is
//! what joins the tool call, the background lane and the wait into one
//! line in the timeline view. No command text, path or output body ever
//! reaches the timeline: those fields do not exist there.
//!
//! Completion injects one message into the owning agent's context through
//! the same outbox background agents report through
//! (`AgentRegistry::push_entry`), and the user sees it in scrollback.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::agent::context::ToolSpec;
use crate::agent::worker_timeline::{
    self as timeline, Fields, Id, Ids, Outcome, Phase, SpanGuard, TimelineWriter, ToolKind,
};
use crate::tool::bash::{self, OutputSpill};
#[cfg(unix)]
use crate::tool::bash::pgroup::GroupKill;
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

/// `job_start.timeout_secs` default and hard bound (design §6.1). Longer
/// than `bash`'s hour because a job does not block the agent.
const DEFAULT_TIMEOUT_SECS: u64 = 3600;
const MAX_TIMEOUT_SECS: u64 = 86_400;
/// `job_wait.max_wait_ms` default and bound.
const DEFAULT_WAIT_MS: u64 = 300_000;
const MAX_WAIT_MS: u64 = 600_000;
/// `job_output.max_bytes` default and bound (30 KB).
const DEFAULT_READ_BYTES: u64 = 30_000;
const MAX_READ_BYTES: u64 = 30_000;
/// Tail preview kept in memory per job (design §6.2, §7).
const PREVIEW_BYTES: usize = 30_000;
/// SIGTERM → grace → SIGKILL on cancel and on a job timeout (§6.5).
const CANCEL_GRACE: Duration = Duration::from_secs(3);
#[cfg(unix)]
const CANCEL_POLL: Duration = Duration::from_millis(25);
/// How long to wait for a SIGKILLed leader to be reaped.
const REAP_GRACE: Duration = Duration::from_secs(2);
/// How long to keep draining already-buffered pipe bytes after a kill.
const POST_KILL_DRAIN: Duration = Duration::from_millis(300);
/// A finished job's output file is deleted this long after its exit.
const KEEP_AFTER_EXIT: Duration = Duration::from_secs(600);
/// Concurrency caps (§6.6): in memory, never a queue.
const MAX_RUNNING_PER_AGENT: usize = 4;
const MAX_RUNNING_PER_SESSION: usize = 16;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Closed state set (design §1.3). `Failed` means it could not run or was
/// killed by a signal; `Exited` is a real exit code, zero or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Running,
    Cancelling,
    Exited,
    Failed,
    Cancelled,
    TimedOut,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Cancelling => "cancelling",
            Self::Exited => "exited",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }

    /// Whether nothing will change this job any more.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Exited | Self::Failed | Self::Cancelled | Self::TimedOut)
    }
}

/// Limits are data, not constants, so the tests can reach the boundary
/// without starting 17 processes or writing 64 MiB.
#[derive(Debug, Clone, Copy)]
struct Limits {
    agent: usize,
    session: usize,
    spill_cap: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            agent: MAX_RUNNING_PER_AGENT,
            session: MAX_RUNNING_PER_SESSION,
            spill_cap: bash::MAX_OVERFLOW_BYTES,
        }
    }
}

/// Where a finished job's notification goes. The default pushes it into
/// the agent's own context outbox; tests substitute a collector.
type Notifier = Arc<dyn Fn(String) + Send + Sync>;

fn default_notifier() -> Notifier {
    Arc::new(|text: String| match crate::agent_registry::global() {
        Some(reg) => reg.push_entry(text),
        // No registry (a bare `-p` library run): the line still has to be
        // somewhere a person can see it.
        None => crate::note!("{text}"),
    })
}

/// One job. Everything a reader needs is here, so the manager can drop
/// (and cancel) without the monitor task holding the manager alive.
struct Job {
    id: Id,
    corr: Id,
    spill_path: PathBuf,
    state: Mutex<JobState>,
    /// The exit code of a real exit; `None` while running and for a
    /// signal death.
    exit_code: Mutex<Option<i32>>,
    outcome: Mutex<Option<Outcome>>,
    /// Bytes read from the pipes.
    total: AtomicU64,
    /// Bytes on disk.
    saved: AtomicU64,
    /// Bytes read but not saved (past the disk cap).
    lost: AtomicU64,
    /// `timeline::mono_now()` of the last output byte.
    last_out: AtomicU64,
    /// `timeline::mono_now()` at exit, for a frozen `elapsed_ms`.
    ended: AtomicU64,
    started: Instant,
    started_mono: u64,
    tail: Mutex<VecDeque<u8>>,
    spill_error: Mutex<Option<String>>,
    /// The group kill, armed only while the leader is unreaped.
    #[cfg(unix)]
    group: Mutex<Option<GroupKill>>,
    /// The `Phase::Job` span, ended exactly once.
    span: Mutex<Option<SpanGuard>>,
    timeline: TimelineWriter,
    cancel: CancellationToken,
    /// Signalled at every terminal transition.
    done: Notify,
    /// One completion notification per job.
    notified: AtomicBool,
    notify: Notifier,
    session_running: Arc<AtomicUsize>,
}

impl Job {
    fn state(&self) -> JobState {
        *lock(&self.state)
    }

    fn is_terminal(&self) -> bool {
        self.state().is_terminal()
    }

    fn out_bytes(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// Milliseconds since the last output byte (design §1.3 `quiet_ms`).
    fn quiet_ms(&self) -> u64 {
        timeline::mono_now().saturating_sub(self.last_out.load(Ordering::Relaxed))
    }

    fn elapsed_ms(&self) -> u64 {
        let ended = self.ended.load(Ordering::Relaxed);
        let end = if ended > 0 { ended } else { timeline::mono_now() };
        end.saturating_sub(self.started_mono)
    }

    /// Short display form (`j-7f3a`), used in notifications and listings.
    fn short(&self) -> String {
        format!("j-{}", self.id.short())
    }

    /// Account for one chunk: bounded tail preview in memory, everything
    /// to the spill file, counters for the reader.
    fn record(&self, bytes: &[u8], spill: &mut Option<OutputSpill>) {
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        self.total.fetch_add(len, Ordering::Relaxed);
        self.last_out.store(timeline::mono_now(), Ordering::Relaxed);
        if let Some(spill) = spill.as_mut() {
            if let Err(e) = spill.append(bytes) {
                *lock(&self.spill_error) = Some(e);
            }
            self.saved.store(spill.written() as u64, Ordering::Relaxed);
        }
        self.lost.store(
            self.total.load(Ordering::Relaxed).saturating_sub(self.saved.load(Ordering::Relaxed)),
            Ordering::Relaxed,
        );
        let mut tail = lock(&self.tail);
        tail.extend(bytes.iter().copied());
        while tail.len() > PREVIEW_BYTES {
            tail.pop_front();
        }
        drop(tail);
        self.progress();
    }

    /// Rate-limited output-growth sample on the job lane.
    fn progress(&self) {
        let span = lock(&self.span);
        if let Some(guard) = span.as_ref() {
            self.timeline.progress(
                guard,
                Fields { out_bytes: Some(self.out_bytes()), quiet_ms: Some(self.quiet_ms()), ..Fields::default() },
            );
        }
    }

    /// End the `job` span, exactly once.
    fn end_span(&self, outcome: Outcome) {
        let guard = lock(&self.span).take();
        if let Some(guard) = guard {
            guard.end(
                outcome,
                Fields {
                    out_bytes: Some(self.out_bytes()),
                    exit_code: *lock(&self.exit_code),
                    quiet_ms: Some(self.quiet_ms()),
                    ..Fields::default()
                },
            );
        }
    }

    /// The terminal transition. Idempotent: only the first caller wins, so
    /// a manager drop and a monitor finalize cannot double-end the span or
    /// send two notifications.
    fn finish(&self, state: JobState, exit_code: Option<i32>, outcome: Outcome) -> bool {
        {
            let mut cur = lock(&self.state);
            if cur.is_terminal() {
                return false;
            }
            *cur = state;
        }
        *lock(&self.exit_code) = exit_code;
        *lock(&self.outcome) = Some(outcome);
        self.ended.store(timeline::mono_now().max(1), Ordering::Relaxed);
        self.end_span(outcome);
        if !self.notified.swap(true, Ordering::Relaxed) {
            let text = self.notice_text(state, exit_code, outcome);
            (self.notify)(text);
        }
        // Decrement only after the notice is queued: print mode's
        // `wait_all_session_jobs` treats 0 as "every notice is in", so a
        // decrement before the notify could let it drain the reports first
        // and lose this job's notice.
        self.session_running.fetch_sub(1, Ordering::Release);
        self.done.notify_waiters();
        true
    }

    fn notice_text(&self, state: JobState, exit_code: Option<i32>, outcome: Outcome) -> String {
        let after = crate::goal::format_duration(self.started.elapsed());
        let size = format_bytes(self.out_bytes());
        let how = match (state, exit_code) {
            (JobState::Exited, Some(code)) => format!("exited {code}"),
            (JobState::Failed, Some(code)) => format!("exited {code}"),
            (JobState::Failed, None) => "killed by a signal".to_string(),
            (JobState::Cancelled, _) => "cancelled".to_string(),
            (JobState::TimedOut, _) => "timed out".to_string(),
            _ => outcome_label(outcome).to_string(),
        };
        format!(
            "[job {} {how} after {after} · {size} output · use job_output to read]",
            self.short()
        )
    }
}

fn outcome_label(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Ok => "ok",
        Outcome::Error => "error",
        Outcome::Cancelled => "cancelled",
        Outcome::Timeout => "timeout",
        Outcome::Interrupted => "interrupted",
    }
}

/// Decimal units: a build log that "looks like 1.2 MB" should read that
/// way in the notification.
fn format_bytes(n: u64) -> String {
    if n < 1000 {
        return format!("{n} B");
    }
    let kb = n as f64 / 1000.0;
    if kb < 1000.0 {
        return format!("{kb:.1} KB");
    }
    let mb = kb / 1000.0;
    if mb < 1000.0 {
        return format!("{mb:.1} MB");
    }
    format!("{:.1} GB", mb / 1000.0)
}

/// Owns every job of one session (design §6). The manager is shared by the
/// five tools of one registry and, in practice, one agent process; another
/// agent's manager is another process, which is what makes "other agents
/// cannot read or cancel this job" true by construction.
pub struct JobManager {
    owner: String,
    jobs: Mutex<HashMap<Id, Arc<Job>>>,
    /// Created on first use, removed when the session ends.
    spill_dir: Mutex<Option<PathBuf>>,
    timeline: TimelineWriter,
    limits: Limits,
    session_running: Arc<AtomicUsize>,
    notify: Notifier,
}

impl JobManager {
    /// The session's manager (one per process). A registry rebuilt by a
    /// plugin reload reuses it, so jobs do not vanish with the registry.
    /// Held weakly: when the last registry holding it drops, the manager
    /// drops and stops its jobs (design §6.5, no detach).
    pub fn shared() -> Arc<Self> {
        let mut slot = lock(Self::session_slot());
        if let Some(existing) = slot.upgrade() {
            return existing;
        }
        let manager = Arc::new(Self::new());
        *slot = Arc::downgrade(&manager);
        manager
    }

    /// The session manager without creating one (`None` when this process
    /// never ran a job). For the print-mode drain: peeking avoids
    /// conjuring a manager — and its spill dir cleanup task — into a
    /// process that never started a job at all.
    pub fn shared_peeked() -> Option<Arc<Self>> {
        lock(Self::session_slot()).upgrade()
    }

    /// The one weak slot behind [`shared`](Self::shared) and
    /// [`shared_peeked`](Self::shared_peeked).
    ///
    /// A named function rather than a `static` inside each: two
    /// function-local statics of the same name are two different
    /// statics, and when `shared_peeked` had its own it upgraded
    /// `Weak::new()` forever — the print-mode job-notice drain returned
    /// at once, and a finished job's notice stayed in the outbox until
    /// the process exited with it unprinted.
    fn session_slot() -> &'static Mutex<Weak<JobManager>> {
        static SESSION: OnceLock<Mutex<Weak<JobManager>>> = OnceLock::new();
        SESSION.get_or_init(|| Mutex::new(Weak::new()))
    }

    /// A fresh manager for one agent/session.
    pub fn new() -> Self {
        Self::with(
            owner_id(),
            Limits::default(),
            TimelineWriter::global(),
            default_notifier(),
            Arc::new(AtomicUsize::new(0)),
        )
    }

    fn with(
        owner: String,
        limits: Limits,
        timeline: TimelineWriter,
        notify: Notifier,
        session_running: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            owner,
            jobs: Mutex::new(HashMap::new()),
            spill_dir: Mutex::new(None),
            timeline,
            limits,
            session_running,
            notify,
        }
    }

    #[cfg(test)]
    fn for_test(owner: &str, limits: Limits, timeline: TimelineWriter, notify: Notifier) -> Self {
        Self::with(owner.to_string(), limits, timeline, notify, Arc::new(AtomicUsize::new(0)))
    }

    fn find(&self, handle: &str) -> Option<Arc<Job>> {
        let jobs = lock(&self.jobs);
        let want = handle.trim();
        if let Some(id) = Id::from_hex(want) {
            return jobs.get(&id).cloned();
        }
        let short = want.strip_prefix("j-").unwrap_or(want);
        let mut hits = jobs
            .values()
            .filter(|j| j.id.to_hex().starts_with(&short.to_ascii_lowercase()))
            .cloned();
        let first = hits.next()?;
        hits.next().is_none().then_some(first)
    }

    /// Directory for this session's job output, 0700, created once.
    fn dir(&self) -> Result<PathBuf, ToolError> {
        let mut slot = lock(&self.spill_dir);
        if let Some(dir) = slot.as_ref() {
            return Ok(dir.clone());
        }
        let dir = std::env::temp_dir().join(format!("nanopi-jobs-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(&dir)
            .map_err(|e| ToolError::Execution(format!("cannot create the job spool directory: {e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        *slot = Some(dir.clone());
        Ok(dir)
    }

    /// Spawn the command, register the job and return at once (design
    /// §6.1). Argument validation failures never create a job; the
    /// concurrency cap is an in-band error, never a queue.
    async fn start(
        &self,
        cmd: String,
        timeout: Duration,
        cwd: &Path,
    ) -> Result<(ToolOutput, Option<(Id, Id)>), ToolError> {
        if cmd.trim().is_empty() {
            return Err(ToolError::InvalidArgs("command must not be empty".into()));
        }
        // Same per-command policy as `bash`: a command it would refuse is
        // refused here too, before any process exists.
        if let Err(refusal) = crate::sudo::check(&cmd).await {
            return Ok((
                ToolOutput {
                    content: format!("sudo refused: {refusal}"),
                    is_error: true,
                    metadata: None,
                    images: Vec::new(),
                },
                None,
            ));
        }
        let dir = self.dir()?;
        // Check and reserve under one lock: two concurrent starts can
        // never both see a free slot.
        let mut jobs = lock(&self.jobs);
        let agent_running =
            jobs.values().filter(|j| !j.is_terminal()).count();
        if agent_running >= self.limits.agent {
            return Ok((limit_error(format!(
                "job not started: this agent already has {} running (max {}). Use job_wait or job_cancel on one of them first — jobs are never queued.",
                agent_running, self.limits.agent
            )), None));
        }
        let session_running = self.session_running.load(Ordering::Relaxed);
        if session_running >= self.limits.session {
            return Ok((limit_error(format!(
                "job not started: this session already has {} running (max {}). Use job_wait or job_cancel before starting another — jobs are never queued.",
                session_running, self.limits.session
            )), None));
        }
        let id = Id::random();
        let spill_path = dir.join(format!("{}.out", id.to_hex()));
        let spill = OutputSpill::create_with_cap(spill_path.clone(), self.limits.spill_cap)
            .map_err(|e| ToolError::Execution(format!("cannot create the job output file: {e}")))?;
        let sh = crate::util::shell::shell();
        let mut command = Command::new(sh);
        command
            .arg("-c")
            .arg(&cmd)
            .current_dir(cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .kill_on_drop(true);
        // Own process group, exactly as `bash` does: the caller's group is
        // never a kill target.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                return Err(ToolError::Execution(format!("failed to spawn {sh}: {e}")));
            }
        };
        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                let _ = child.start_kill();
                return Err(ToolError::Execution("job stdout not captured".into()));
            }
        };
        let stderr = match child.stderr.take() {
            Some(stderr) => stderr,
            None => {
                let _ = child.start_kill();
                return Err(ToolError::Execution("job stderr not captured".into()));
            }
        };
        #[cfg(unix)]
        let group = child.id().and_then(GroupKill::new);

        let now = timeline::mono_now();
        let corr = Id::random();
        let span = self.timeline.span(
            Phase::Job,
            Ids::new().with_job(id, corr),
            Some(ToolKind::Bash),
        );
        let job = Arc::new(Job {
            id,
            corr,
            spill_path,
            state: Mutex::new(JobState::Running),
            exit_code: Mutex::new(None),
            outcome: Mutex::new(None),
            total: AtomicU64::new(0),
            saved: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            last_out: AtomicU64::new(now),
            ended: AtomicU64::new(0),
            started: Instant::now(),
            started_mono: now,
            tail: Mutex::new(VecDeque::new()),
            spill_error: Mutex::new(None),
            #[cfg(unix)]
            group: Mutex::new(group),
            span: Mutex::new(Some(span)),
            timeline: self.timeline.clone(),
            cancel: CancellationToken::new(),
            done: Notify::new(),
            notified: AtomicBool::new(false),
            notify: self.notify.clone(),
            session_running: self.session_running.clone(),
        });
        self.session_running.fetch_add(1, Ordering::Relaxed);
        jobs.insert(id, job.clone());
        drop(jobs);
        tokio::spawn(monitor(job.clone(), child, stdout, stderr, Some(spill), timeout));
        Ok((
            ToolOutput {
                content: json!({"job": id.to_hex(), "state": JobState::Running.as_str()})
                    .to_string(),
                is_error: false,
                metadata: Some(json!({
                    "job": id.to_hex(),
                    "short": job.short(),
                    "state": "running",
                })),
                images: Vec::new(),
            },
            Some((id, corr)),
        ))
    }

    /// `job_output`: bytes from `cursor`, cut on a UTF-8 boundary.
    fn output(&self, job: &Job, cursor: u64, max_bytes: u64) -> ToolOutput {
        let saved = job.saved.load(Ordering::Relaxed);
        let mut cursor = cursor.min(saved);
        let state = job.state();
        let lost = job.lost.load(Ordering::Relaxed);
        let mut buf = Vec::new();
        match read_from(&job.spill_path, cursor, max_bytes) {
            Ok(bytes) => {
                let take = utf8_cut(&bytes, max_bytes as usize);
                buf.extend_from_slice(&bytes[..take]);
                cursor += take as u64;
            }
            Err(e) => {
                // The file is gone or unreadable: fall back to the tail
                // preview, which is what "the last 30 KB" means anyway.
                let tail: Vec<u8> = lock(&job.tail).iter().copied().collect();
                if cursor == 0 && !tail.is_empty() {
                    let text = String::from_utf8_lossy(&tail).into_owned();
                    return ok_json(
                        json!({
                            "output": text,
                            "next_cursor": saved,
                            "truncated": true,
                            "lost_bytes": lost,
                            "eof": state.is_terminal(),
                            "state": state.as_str(),
                            "quiet_ms": job.quiet_ms(),
                            "spill_error": e,
                        }),
                        false,
                    );
                }
                return ok_json(
                    json!({
                        "output": "",
                        "next_cursor": cursor,
                        "truncated": false,
                        "lost_bytes": lost,
                        "eof": state.is_terminal(),
                        "state": state.as_str(),
                        "quiet_ms": job.quiet_ms(),
                        "spill_error": e,
                    }),
                    false,
                );
            }
        }
        let more = cursor < saved;
        let output = String::from_utf8_lossy(&buf).into_owned();
        let mut value = json!({
            "output": output,
            "next_cursor": cursor,
            "truncated": more || lost > 0,
            "lost_bytes": lost,
            "eof": state.is_terminal() && !more,
            "state": state.as_str(),
            "quiet_ms": job.quiet_ms(),
        });
        // A disk write that failed means the cursors are still honest but
        // the file is short; say so instead of leaving a silent hole.
        if let Some(error) = lock(&job.spill_error).as_ref() {
            value["spill_error"] = json!(error);
        }
        ok_json(value, false)
    }

    /// `job_wait`: block, bounded, until the job is terminal.
    async fn wait(&self, job: &Arc<Job>, max_wait: Duration) -> ToolOutput {
        let deadline = tokio::time::Instant::now() + max_wait;
        loop {
            if job.is_terminal() {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let step = (deadline - tokio::time::Instant::now()).min(Duration::from_millis(50));
            // Woken at exit (and by a cancel, which always ends in one);
            // the 50 ms cap keeps a missed wake-up to one poll.
            tokio::select! {
                _ = job.done.notified() => {}
                _ = tokio::time::sleep(step) => {}
            }
        }
        let state = job.state();
        let exit_code = *lock(&job.exit_code);
        let outcome = *lock(&job.outcome);
        let is_error = matches!(outcome, Some(Outcome::Error) | Some(Outcome::Timeout));
        ok_json(
            json!({
                "state": state.as_str(),
                "exit_code": exit_code,
                "outcome": outcome.map(outcome_label),
                "out_bytes": job.out_bytes(),
                "next_cursor": job.saved.load(Ordering::Relaxed),
                "quiet_ms": job.quiet_ms(),
            }),
            is_error,
        )
    }

    /// `job_cancel`: request the SIGTERM→SIGKILL path and report what
    /// happened. Waits long enough for the grace to play out, so a plain
    /// `job_cancel` normally reports `cancelled` rather than `cancelling`.
    async fn cancel(&self, job: &Arc<Job>) -> ToolOutput {
        job.cancel.cancel();
        {
            // The monitor owns the real transition, but saying `cancelling`
            // now is what the caller of `job_cancel` can act on even when
            // the grace does not finish inside the wait below.
            let mut state = lock(&job.state);
            if *state == JobState::Running {
                *state = JobState::Cancelling;
            }
        }
        let budget = CANCEL_GRACE + REAP_GRACE + Duration::from_millis(500);
        let deadline = tokio::time::Instant::now() + budget;
        while !job.is_terminal() && tokio::time::Instant::now() < deadline {
            tokio::select! {
                _ = job.done.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
        }
        ok_json(json!({"state": job.state().as_str()}), false)
    }

    fn list(&self) -> ToolOutput {
        let jobs: Vec<Value> = {
            let map = lock(&self.jobs);
            let mut views: Vec<(u64, Value)> = map
                .values()
                .map(|job| {
                    let elapsed = job.elapsed_ms();
                    (
                        elapsed,
                        json!({
                            "job": job.short(),
                            "job_id": job.id.to_hex(),
                            "corr": job.corr.to_hex(),
                            "state": job.state().as_str(),
                            "elapsed_ms": elapsed,
                            "quiet_ms": job.quiet_ms(),
                            "out_bytes": job.out_bytes(),
                            "outcome": lock(&job.outcome).map(outcome_label),
                            "exit_code": *lock(&job.exit_code),
                        }),
                    )
                })
                .collect();
            views.sort_by_key(|(elapsed, _)| *elapsed);
            views.into_iter().map(|(_, v)| v).collect()
        };
        ok_json(json!({"agent": self.owner, "jobs": jobs}), false)
    }

    /// Stop everything this manager still owns and end its spans as
    /// cancelled (design §6.5: the owning agent exiting stops all jobs).
    fn stop_all(&self) {
        let jobs: Vec<Arc<Job>> = lock(&self.jobs).values().cloned().collect();
        for job in jobs {
            if job.is_terminal() {
                continue;
            }
            job.cancel.cancel();
            #[cfg(unix)]
            {
                // SIGKILL straight away: an exiting process has no 3 s to
                // spend on a polite signal.
                if let Some(group) = lock(&job.group).take() {
                    group.kill();
                }
            }
            // Read it into a local first: `*lock(..)` in the argument
            // would hold the guard for the whole statement, and `finish`
            // locks the same mutex (a self-deadlock on a std mutex).
            let exit_code = *lock(&job.exit_code);
            job.finish(JobState::Cancelled, exit_code, Outcome::Cancelled);
        }
    }
}

impl Drop for JobManager {
    fn drop(&mut self) {
        self.stop_all();
        if let Some(dir) = lock(&self.spill_dir).take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn limit_error(msg: String) -> ToolOutput {
    ToolOutput {
        content: msg,
        is_error: true,
        metadata: None,
        images: Vec::new(),
    }
}

fn ok_json(value: Value, is_error: bool) -> ToolOutput {
    ToolOutput {
        content: value.to_string(),
        is_error,
        metadata: Some(value),
        images: Vec::new(),
    }
}

/// Read at most `max` bytes at `cursor`, plus up to 3 bytes to complete a
/// trailing UTF-8 sequence.
fn read_from(path: &Path, cursor: u64, max: u64) -> Result<Vec<u8>, String> {
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    file.seek(SeekFrom::Start(cursor)).map_err(|e| e.to_string())?;
    let want = usize::try_from(max).unwrap_or(usize::MAX).saturating_add(4);
    let mut buf = Vec::with_capacity(want.min(64 * 1024));
    file.take(want as u64)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    Ok(buf)
}

/// How many of `buf` to hand back for a `max` byte budget: never more
/// than `max`, never half a character at the cut, and never nothing at
/// all when one character is wider than `max` (a `max_bytes=1` read of
/// CJK output must still make progress).
fn utf8_cut(buf: &[u8], max: usize) -> usize {
    let limit = max.min(buf.len());
    let take = utf8_prefix(&buf[..limit]);
    if take > 0 || limit == buf.len() {
        return take;
    }
    // A single character is wider than the budget: return it whole.
    utf8_prefix(&buf[..(limit + 3).min(buf.len())]).max(1)
}

/// How many bytes of `buf` end on a character boundary: a partial
/// multibyte sequence at the very end is held back for the next read, so
/// a 10-byte read of CJK text never emits half a character. Invalid bytes
/// in the middle are kept (rendered lossily) rather than dropping data.
fn utf8_prefix(buf: &[u8]) -> usize {
    match std::str::from_utf8(buf) {
        Ok(_) => buf.len(),
        Err(e) => match e.error_len() {
            // Incomplete trailing sequence: hold it back.
            None => e.valid_up_to(),
            // Genuinely invalid bytes: keep everything, render lossily.
            Some(_) => buf.len(),
        },
    }
}

/// Drain both pipes into the job until EOF. Cancel-safe: a read that is
/// dropped mid-flight loses nothing already delivered, and EOF is sticky,
/// so this can be called again after a kill for the buffered tail.
async fn pump(
    job: &Job,
    stdout: &mut ChildStdout,
    stderr: &mut ChildStderr,
    spill: &mut Option<OutputSpill>,
) {
    let mut out_eof = false;
    let mut err_eof = false;
    let mut out = [0u8; 8192];
    let mut err = [0u8; 8192];
    while !out_eof || !err_eof {
        tokio::select! {
            read = stdout.read(&mut out), if !out_eof => match read {
                Ok(0) => out_eof = true,
                Ok(n) => job.record(&out[..n], spill),
                Err(_) => out_eof = true,
            },
            read = stderr.read(&mut err), if !err_eof => match read {
                Ok(0) => err_eof = true,
                Ok(n) => job.record(&err[..n], spill),
                Err(_) => err_eof = true,
            },
        }
    }
}

/// The per-job supervisor: drain, then either reap a normal exit or run
/// the SIGTERM → grace → SIGKILL cancellation path, then finalize.
async fn monitor(
    job: Arc<Job>,
    mut child: Child,
    mut stdout: ChildStdout,
    mut stderr: ChildStderr,
    mut spill: Option<OutputSpill>,
    timeout: Duration,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    enum End {
        /// Both pipes closed: the command finished on its own.
        Closed,
        Cancelled,
        TimedOut,
    }
    let end = {
        let cancelled = job.cancel.cancelled();
        tokio::pin!(cancelled);
        tokio::select! {
            _ = pump(&job, &mut stdout, &mut stderr, &mut spill) => End::Closed,
            _ = &mut cancelled => End::Cancelled,
            _ = tokio::time::sleep_until(deadline) => End::TimedOut,
        }
    };
    match end {
        End::Closed => {
            // Disarm BEFORE reaping: observe the leader's exit without
            // reaping it (`waitid(WNOWAIT)`), take the group out of its
            // mutex and disarm it, and only then reap. `stop_all` takes the
            // group under the same mutex, so it either signals a still-
            // unreaped leader (pgid reserved) or finds nothing — never a
            // reaped, possibly recycled pgid.
            #[cfg(unix)]
            let forced = reap_ready(&job, &child, deadline).await;
            #[cfg(not(unix))]
            let forced: Option<(JobState, Outcome)> = None;
            #[cfg(unix)]
            if let Some(mut group) = lock(&job.group).take() {
                group.disarm();
            }
            let status = child.wait().await;
            if let Some((state, outcome)) = forced {
                job.finish(state, None, outcome);
                return finish_spill(spill);
            }
            let (exit_code, ok) = match status {
                Ok(status) => (status.code(), status.success()),
                Err(_) => (None, false),
            };
            if ok {
                job.finish(JobState::Exited, exit_code, Outcome::Ok);
            } else {
                job.finish(JobState::Failed, exit_code, Outcome::Error);
            }
        }
        End::Cancelled | End::TimedOut => {
            let (state, outcome) = match end {
                End::Cancelled => (JobState::Cancelled, Outcome::Cancelled),
                _ => (JobState::TimedOut, Outcome::Timeout),
            };
            {
                let mut cur = lock(&job.state);
                if *cur == JobState::Running {
                    *cur = JobState::Cancelling;
                }
            }
            #[cfg(unix)]
            if let Some(group) = lock(&job.group).as_ref() {
                group.signal(libc::SIGTERM);
            }
            #[cfg(not(unix))]
            let _ = child.start_kill();
            // Grace: poll for the leader's exit WITHOUT reaping it, then
            // SIGKILL whatever is left in the group. Keeping the leader
            // unreaped is what makes the pgid safe to signal here.
            #[cfg(unix)]
            let grace_started = Instant::now();
            #[cfg(unix)]
            while grace_started.elapsed() < CANCEL_GRACE {
                if leader_exited(&child) {
                    break;
                }
                tokio::time::sleep(CANCEL_POLL).await;
            }
            #[cfg(not(unix))]
            {
                tokio::time::sleep(CANCEL_GRACE).await;
            }
            #[cfg(unix)]
            if let Some(group) = lock(&job.group).as_ref() {
                group.kill();
            }
            #[cfg(not(unix))]
            let _ = child.start_kill();
            let (reaped, exit_code) = match tokio::time::timeout(REAP_GRACE, child.wait()).await {
                // A command that had already exited on SIGTERM still has a
                // real status worth reporting; a SIGKILLed one has none.
                Ok(Ok(status)) => (true, status.code()),
                _ => (false, None),
            };
            #[cfg(unix)]
            if reaped {
                if let Some(mut group) = lock(&job.group).take() {
                    group.disarm();
                }
            }
            #[cfg(not(unix))]
            let _ = reaped;
            // Everything the group wrote before dying is still in the
            // pipes; take it, bounded in case something escaped the group
            // and still holds them open.
            let _ = tokio::time::timeout(
                POST_KILL_DRAIN,
                pump(&job, &mut stdout, &mut stderr, &mut spill),
            )
            .await;
            job.finish(state, exit_code, outcome);
        }
    }
    finish_spill(spill);
}

/// The output file outlives the job for a while so the model can still
/// read the tail it never asked for, then goes away on its own (design
/// §6.2). The session's Drop removes the whole directory.
fn finish_spill(spill: Option<OutputSpill>) {
    if let Some(mut spill) = spill {
        // `close` flushes and marks the file kept; a plain drop would
        // unlink it and `job_output` would lose the whole body.
        let _ = spill.close();
        let path = spill.path().to_path_buf();
        drop(spill);
        tokio::spawn(async move {
            tokio::time::sleep(KEEP_AFTER_EXIT).await;
            let _ = std::fs::remove_file(path);
        });
    }
}

/// Wait — without reaping — until the leader has exited. The pipes are
/// already closed here, so this is normally immediate; a leader that
/// closed its pipes but keeps running is still killed (while unreaped)
/// on cancel or timeout.
///
/// Returns the terminal state forced by such a kill, if any.
#[cfg(unix)]
async fn reap_ready(job: &Job, child: &Child, deadline: tokio::time::Instant) -> Option<(JobState, Outcome)> {
    let mut forced = None;
    while !leader_exited(child) {
        if forced.is_none() {
            if job.cancel.is_cancelled() {
                forced = Some((JobState::Cancelled, Outcome::Cancelled));
            } else if tokio::time::Instant::now() >= deadline {
                forced = Some((JobState::TimedOut, Outcome::Timeout));
            }
            if forced.is_some() {
                if let Some(group) = lock(&job.group).as_ref() {
                    group.kill();
                }
            }
        }
        tokio::time::sleep(CANCEL_POLL).await;
    }
    forced
}

/// Whether the leader has exited, without reaping it (`waitid(WNOWAIT)`
/// leaves the zombie in place, so its pid — and therefore the pgid we are
/// about to SIGKILL — stays reserved).
#[cfg(unix)]
fn leader_exited(child: &Child) -> bool {
    let Some(pid) = child.id() else { return true };
    let Ok(pid) = i32::try_from(pid) else { return true };
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a valid, zeroed siginfo_t and the pid is a live
    // child of this process; WNOWAIT only observes.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // On success the kernel filled in si_pid == pid for a child that is
    // ready to be reaped; otherwise it is still running.
    // SAFETY: `si_pid` reads the union member the kernel just filled in
    // for a WEXITED wait, which is the only member this call asks about.
    rc == 0 && unsafe { info.si_pid() } == pid
}

/// Which agent owns this process's jobs.
fn owner_id() -> String {
    match std::env::var("NANOPI_AGENT_ID") {
        Ok(id) if !id.trim().is_empty() => id,
        _ => "main".to_string(),
    }
}

/// One integer argument, validated rather than clamped: a float, a
/// string, `null`, zero or an out-of-range value is an error, never a
/// silent substitution.
fn int_arg(args: &Value, key: &str, default: u64, min: u64, max: u64) -> Result<u64, ToolError> {
    let Some(v) = args.get(key) else {
        return Ok(default);
    };
    match v.as_u64() {
        Some(n) if (min..=max).contains(&n) => Ok(n),
        _ => Err(ToolError::InvalidArgs(format!(
            "{key} must be an integer between {min} and {max}, got {}",
            describe(v)
        ))),
    }
}

fn describe(v: &Value) -> String {
    match v {
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        Value::String(_) => "a string".into(),
        Value::Array(_) => "an array".into(),
        Value::Object(_) => "an object".into(),
    }
}

fn job_arg(args: &Value) -> Result<String, ToolError> {
    match args.get("job").and_then(Value::as_str) {
        Some(id) if !id.trim().is_empty() => Ok(id.trim().to_string()),
        _ => Err(ToolError::InvalidArgs(
            "job must be a job id (as returned by job_start, or its j-1234 short form)".into(),
        )),
    }
}

fn unknown_job(handle: &str) -> ToolOutput {
    limit_error(format!(
        "job {handle} not found in this agent's jobs. Job ids come from job_start; other agents' jobs are not visible here."
    ))
}

/// Hand the current `job_*` call's linkage (job id, `corr`) to the
/// dispatch loop, which owns the single `Phase::Tool` span for every tool
/// call (design §6.7). The job tools emit no `Phase::Tool` span of their
/// own — that used to double every job call in the journal once
/// `run_one_tool` started emitting per-call spans — while the `Phase::Job`
/// lane span keeps its `corr`. The loop reads the stash right after the
/// tool returns and amends it onto its own span.
///
/// A tokio task-local: `job_*` tools run inline on the tool future, so the
/// value set here is read by `run_one_tool_in_batch` on the same task.
fn tool_span(jobs: &JobManager, kind: ToolKind, corr: Option<(Id, Id)>) -> SpanGuard {
    if let Some((job, corr)) = corr {
        // No-op outside [`job_corr_scope`] (unit tests call the tools
        // directly): the stash only exists under the loop's scope.
        let _ = JOB_CORR.try_with(|cell| cell.set(Some((job, corr))));
    }
    let _ = (jobs, kind);
    SpanGuard::inactive()
}

tokio::task_local! {
    static JOB_CORR: core::cell::Cell<Option<(Id, Id)>>;
}

/// Run `f` with the `job_*` → loop linkage stash available. The dispatch
/// loop wraps every tool call in this (see `run_one_tool_in_batch`); a
/// task-local follows the task across worker threads, so tool and reader
/// see the same cell however the runtime schedules them.
pub async fn job_corr_scope<F: std::future::Future>(f: F) -> F::Output {
    JOB_CORR.scope(core::cell::Cell::new(None), f).await
}

/// Pop the linkage stashed by the last `job_*` tool executed on this task,
/// if any. Called by the agent loop after each tool call.
pub fn take_job_corr() -> Option<(Id, Id)> {
    JOB_CORR.try_with(|cell| cell.replace(None)).unwrap_or(None)
}

/// Bounded wait until every job this session started is terminal (or
/// `max` elapsed). Print mode calls this before draining the outbox:
/// a job the model never `job_wait`ed on would otherwise still be
/// running — its completion notice not yet queued — when the drain
/// fires, so the notice would be lost at process exit.
pub async fn wait_all_session_jobs(max: std::time::Duration) {
    let Some(manager) = JobManager::shared_peeked() else { return };
    let deadline = tokio::time::Instant::now() + max;
    while manager.session_running.load(Ordering::Acquire) > 0 {
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

pub struct JobStartTool {
    jobs: Arc<JobManager>,
}

impl JobStartTool {
    pub fn new(jobs: Arc<JobManager>) -> Self {
        Self { jobs }
    }
}

#[async_trait]
impl Tool for JobStartTool {
    /// Like `bash`: the command is opaque, so nothing can be proven safe
    /// against a parallel batch and the batch runs one call at a time.
    /// (`job_output`/`job_wait`/`job_list` read only, `job_cancel` only
    /// signals a job, so those stay parallel.)
    fn execution_mode(&self) -> crate::tool::ExecutionMode {
        crate::tool::ExecutionMode::Sequential
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "job_start".into(),
            description: "Start a shell command in the background; returns its job id at once. Read it with job_output, wait with job_wait — never poll with `sleep` and `tail`. Success is only the exit code. When it finishes you are notified automatically. At most 4 per agent, 16 per session; never queued.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command to run in the background."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_TIMEOUT_SECS,
                        "description": "Optional job timeout in seconds, integer 1-86400. Default 3600. On timeout the process group is killed and the job ends timed_out."
                    }
                },
                "required": ["command"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let cmd = args["command"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("command must be a string".into()))?
            .to_string();
        let timeout = Duration::from_secs(int_arg(
            &args,
            "timeout_secs",
            DEFAULT_TIMEOUT_SECS,
            1,
            MAX_TIMEOUT_SECS,
        )?);
        let (out, ids) = self.jobs.start(cmd, timeout, &ctx.cwd).await?;
        let span = tool_span(&self.jobs, ToolKind::JobStart, ids);
        if out.is_error {
            span.end(Outcome::Error, Fields::default());
        } else {
            span.end(Outcome::Ok, Fields::default());
        }
        Ok(out)
    }
}

pub struct JobOutputTool {
    jobs: Arc<JobManager>,
}

impl JobOutputTool {
    pub fn new(jobs: Arc<JobManager>) -> Self {
        Self { jobs }
    }
}

#[async_trait]
impl Tool for JobOutputTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "job_output".into(),
            description: "Read a job's output from a byte cursor (read-only): bytes after `cursor`, `next_cursor`, lost/finished flags. Pass `next_cursor` back to follow a running job. At most 30 KB per call, never splitting a character.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "job": {
                        "type": "string",
                        "description": "Job id from job_start (the full id, or its short j-1234 form)."
                    },
                    "cursor": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Byte offset to read from. Default 0; use the previous next_cursor to continue."
                    },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_READ_BYTES,
                        "description": "Maximum bytes to return, at most 30000. Default 30000."
                    }
                },
                "required": ["job"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let handle = job_arg(&args)?;
        let cursor = int_arg(&args, "cursor", 0, 0, u64::MAX)?;
        let max_bytes = int_arg(&args, "max_bytes", DEFAULT_READ_BYTES, 1, MAX_READ_BYTES)?;
        let _ = ctx;
        let Some(job) = self.jobs.find(&handle) else {
            return Ok(unknown_job(&handle));
        };
        let span = tool_span(&self.jobs, ToolKind::JobOutput, Some((job.id, job.corr)));
        let out = self.jobs.output(&job, cursor, max_bytes);
        span.end(Outcome::Ok, Fields { out_bytes: Some(job.out_bytes()), ..Fields::default() });
        Ok(out)
    }
}

pub struct JobWaitTool {
    jobs: Arc<JobManager>,
}

impl JobWaitTool {
    pub fn new(jobs: Arc<JobManager>) -> Self {
        Self { jobs }
    }
}

#[async_trait]
impl Tool for JobWaitTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "job_wait".into(),
            description: "Wait for a job to finish (bounded by max_wait_ms), then return its state, exit code, outcome and output size; read the output with job_output. If the wait itself times out the job keeps running and its current state is returned — this replaces `sleep` loops.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "job": {
                        "type": "string",
                        "description": "Job id from job_start (the full id, or its short j-1234 form)."
                    },
                    "max_wait_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": MAX_WAIT_MS,
                        "description": "Longest wait in milliseconds, at most 600000. Default 300000."
                    }
                },
                "required": ["job"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let handle = job_arg(&args)?;
        let max_wait = Duration::from_millis(int_arg(&args, "max_wait_ms", DEFAULT_WAIT_MS, 0, MAX_WAIT_MS)?);
        let Some(job) = self.jobs.find(&handle) else {
            return Ok(unknown_job(&handle));
        };
        let span = tool_span(&self.jobs, ToolKind::JobWait, Some((job.id, job.corr)));
        let out = self.jobs.wait(&job, max_wait).await;
        span.end(
            if out.is_error { Outcome::Error } else { Outcome::Ok },
            Fields { out_bytes: Some(job.out_bytes()), exit_code: *lock(&job.exit_code), ..Fields::default() },
        );
        Ok(out)
    }
}

pub struct JobCancelTool {
    jobs: Arc<JobManager>,
}

impl JobCancelTool {
    pub fn new(jobs: Arc<JobManager>) -> Self {
        Self { jobs }
    }
}

#[async_trait]
impl Tool for JobCancelTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "job_cancel".into(),
            description: "Stop a job: SIGTERM to its process group, 3 s grace, then SIGKILL. Children in the group die with it; a `setsid`/double-fork descendant is not reached. Returns the state afterwards.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "job": {
                        "type": "string",
                        "description": "Job id from job_start (the full id, or its short j-1234 form)."
                    }
                },
                "required": ["job"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let handle = job_arg(&args)?;
        let Some(job) = self.jobs.find(&handle) else {
            return Ok(unknown_job(&handle));
        };
        let span = tool_span(&self.jobs, ToolKind::JobCancel, Some((job.id, job.corr)));
        let out = self.jobs.cancel(&job).await;
        span.end(Outcome::Ok, Fields::default());
        Ok(out)
    }
}

pub struct JobListTool {
    jobs: Arc<JobManager>,
}

impl JobListTool {
    pub fn new(jobs: Arc<JobManager>) -> Self {
        Self { jobs }
    }
}

#[async_trait]
impl Tool for JobListTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "job_list".into(),
            description: "List this agent's jobs with state, elapsed time, quiet time, output bytes and outcome (read-only).".into(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        }
    }

    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let span = tool_span(&self.jobs, ToolKind::JobList, None);
        let out = self.jobs.list();
        span.end(Outcome::Ok, Fields::default());
        Ok(out)
    }
}

/// Every job tool, for the registries that get the group.
pub(crate) fn tools(jobs: Arc<JobManager>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(JobStartTool::new(jobs.clone())),
        Arc::new(JobOutputTool::new(jobs.clone())),
        Arc::new(JobWaitTool::new(jobs.clone())),
        Arc::new(JobCancelTool::new(jobs.clone())),
        Arc::new(JobListTool::new(jobs)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One manager with a real timeline writer and a notification
    /// collector standing in for the agent's outbox.
    struct Harness {
        jobs: Option<Arc<JobManager>>,
        notes: Arc<Mutex<Vec<String>>>,
        timeline: TimelineWriter,
        dir: crate::ScratchPath,
        cwd: crate::ScratchPath,
    }

    struct Res {
        v: Value,
        err: bool,
        text: String,
    }

    fn parse(out: ToolOutput) -> Res {
        Res {
            v: serde_json::from_str(&out.content)
                .unwrap_or_else(|_| json!({"text": out.content.clone()})),
            err: out.is_error,
            text: out.content,
        }
    }

    impl Harness {
        fn new(limits: Limits) -> Self {
            let dir = crate::ScratchPath::dir("nanopi-job-timeline-");
            let cwd = crate::ScratchPath::dir("nanopi-job-cwd-");
            let notes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let sink = notes.clone();
            let timeline = TimelineWriter::for_dir(dir.to_path_buf());
            let manager = Arc::new(JobManager::for_test(
                "a1",
                limits,
                timeline.clone(),
                Arc::new(move |text: String| lock(&sink).push(text)),
            ));
            Self { jobs: Some(manager), notes, timeline, dir, cwd }
        }

        fn manager(&self) -> Arc<JobManager> {
            self.jobs.clone().expect("the harness still owns its manager")
        }

        /// Drop the manager the way an exiting agent does.
        fn close(&mut self) {
            self.jobs = None;
        }

        fn ctx(&self) -> ToolContext {
            ToolContext { cwd: self.cwd.to_path_buf() }
        }

        async fn start(&self, command: &str) -> Res {
            parse(
                JobStartTool::new(self.manager())
                    .execute(json!({"command": command}), &self.ctx())
                    .await
                    .unwrap(),
            )
        }

        async fn output(&self, job: &str, cursor: u64, max_bytes: u64) -> Res {
            parse(
                JobOutputTool::new(self.manager())
                    .execute(json!({"job": job, "cursor": cursor, "max_bytes": max_bytes}), &self.ctx())
                    .await
                    .unwrap(),
            )
        }

        async fn wait(&self, job: &str, max_wait_ms: u64) -> Res {
            parse(
                JobWaitTool::new(self.manager())
                    .execute(json!({"job": job, "max_wait_ms": max_wait_ms}), &self.ctx())
                    .await
                    .unwrap(),
            )
        }

        async fn cancel(&self, job: &str) -> Res {
            parse(
                JobCancelTool::new(self.manager())
                    .execute(json!({"job": job}), &self.ctx())
                    .await
                    .unwrap(),
            )
        }

        async fn list(&self) -> Res {
            parse(
                JobListTool::new(self.manager())
                    .execute(json!({}), &self.ctx())
                    .await
                    .unwrap(),
            )
        }

        fn notes(&self) -> Vec<String> {
            lock(&self.notes).clone()
        }

        /// The timeline as JSON values, after draining the writer.
        ///
        /// `flush` is bounded: under load it can report "not drained", in
        /// which case the tail of the journal is not on disk yet. Retry
        /// until two consecutive flushes agree on the line count rather
        /// than asserting against a half-written file.
        fn lines(&self) -> Vec<Value> {
            let read = || -> Vec<Value> {
                let text =
                    std::fs::read_to_string(self.dir.join(timeline::FILE)).unwrap_or_default();
                text.lines()
                    .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                    .collect()
            };
            let mut last = Vec::new();
            for _ in 0..200 {
                if !self.timeline.flush() {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                let now = read();
                if !now.is_empty() && now.len() == last.len() {
                    return now;
                }
                last = now;
                std::thread::sleep(Duration::from_millis(20));
            }
            read()
        }

        /// Wait for a file a job was told to write (the command itself
        /// runs in another process; the test's runtime still has to
        /// drain its pipes, so this yields).
        async fn file(&self, name: &str) -> String {
            let path = self.cwd.join(name);
            for _ in 0..200 {
                if let Ok(text) = std::fs::read_to_string(&path) {
                    if !text.trim().is_empty() {
                        return text.trim().to_string();
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("job never wrote {name}");
        }
    }

    fn job_id(res: &Res) -> String {
        res.v["job"].as_str().unwrap_or_else(|| panic!("no job id: {}", res.text)).to_string()
    }

    /// A live process (zombies still count, which is what the group-kill
    /// guarantee needs).
    #[cfg(unix)]
    fn alive(pid: &str) -> bool {
        let Ok(pid) = pid.trim().parse::<i32>() else { return false };
        // SAFETY: signal 0 only probes for the process.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// Gone or an unreaped zombie: a SIGKILLed child stays in the process
    /// table until its parent reaps it, and `kill(pid, 0)` still succeeds
    /// for a zombie.
    #[cfg(target_os = "linux")]
    fn zombie(pid: &str) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid.trim())) else {
            return true;
        };
        stat.rsplit_once(')')
            .map(|(_, rest)| rest.trim_start().starts_with('Z'))
            .unwrap_or(false)
    }

    #[cfg(unix)]
    async fn dead(pid: &str) -> bool {
        // Generous: a CI/box under heavy load still has to reap through
        // the monitor task, and a false "survived" is a maddening flake.
        for _ in 0..400 {
            #[cfg(target_os = "linux")]
            if !alive(pid) || zombie(pid) {
                return true;
            }
            #[cfg(not(target_os = "linux"))]
            if !alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    /// T27: start → running → exit 0; `job_wait` says ok; exactly one
    /// notification; the `job` lane span keeps its `corr`; the job tools
    /// emit no `Phase::Tool` span of their own — they stash their linkage
    /// for the dispatch loop, which amends it onto its own per-call span
    /// (the test replays that amend exactly as `run_one_tool` does).
    #[tokio::test]
    async fn t27_lifecycle_wait_notification_and_shared_corr() {
        let h = Harness::new(Limits::default());
        job_corr_scope(async {
        let started = h.start("echo hi").await;
        assert!(!started.err, "{}", started.text);
        assert_eq!(started.v["state"], "running");
        let id = job_id(&started);

        // The hand-off: what `job_start` stashed is exactly the lane's
        // linkage (`take_job_corr` pops, so each call is read once).
        let (stashed_job, stashed_corr) = take_job_corr().expect("job_start stashed its linkage");
        assert_eq!(stashed_job.to_hex(), id);
        let corr = stashed_corr.to_hex();
        assert!(!corr.is_empty());

        let waited = h.wait(&id, 10_000).await;
        assert!(!waited.err, "{}", waited.text);
        assert_eq!(waited.v["state"], "exited");
        assert_eq!(waited.v["exit_code"], 0);
        assert_eq!(waited.v["outcome"], "ok");
        let (job2, corr2) = take_job_corr().expect("job_wait stashed its linkage");
        assert_eq!((job2.to_hex(), corr2.to_hex()), (id.clone(), corr.clone()));

        let out = h.output(&id, 0, 30_000).await;
        assert_eq!(out.v["output"], "hi\n");
        assert_eq!(out.v["eof"], true);
        assert_eq!(out.v["truncated"], false);

        let notes = h.notes();
        assert_eq!(notes.len(), 1, "one notification per job: {notes:?}");
        assert!(notes[0].starts_with("[job j-"), "{notes:?}");
        assert!(notes[0].contains(&format!("job j-{}", &id[..4])), "{notes:?}");
        assert!(notes[0].contains("exited 0"), "{notes:?}");
        assert!(notes[0].contains("use job_output to read"), "{notes:?}");
        assert!(!notes[0].contains("hi"), "no output body in the notice: {notes:?}");

        let lines = h.lines();
        let hex = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let lane = lines
            .iter()
            .find(|l| l["k"] == "begin" && l["ph"] == "job" && hex(&l["job"]) == id)
            .unwrap_or_else(|| panic!("no job span: {lines:#?}"));
        assert_eq!(hex(&lane["tool"]), "bash", "the job lane is a bash-class span");
        let lane_end = lines
            .iter()
            .find(|l| l["k"] == "end" && l["ph"] == "job" && hex(&l["job"]) == id)
            .expect("the job span must end");
        assert_eq!(hex(&lane_end["corr"]), corr, "job span end keeps the corr");
        assert_eq!(lane_end["outcome"], "ok");
        assert_eq!(lane_end["exit_code"], 0);
        assert_eq!(lane_end["out_bytes"], 3);

        // The tools emit no `Phase::Tool` span of their own (the dispatch
        // loop owns the single per-call span): a `job_*` begin here would
        // mean the old duplication is back.
        let job_tool_begins = lines
            .iter()
            .filter(|l| l["k"] == "begin" && l["ph"] == "tool")
            .filter(|l| {
                let t = l["tool"].as_str().unwrap_or_default();
                t == "job_start" || t == "job_wait" || t == "job_output" || t == "job_cancel"
            })
            .count();
        assert_eq!(job_tool_begins, 0, "job tools must not emit their own tool spans: {lines:#?}");

        // The amend, replayed as the dispatch loop does it: open the
        // per-call span, amend the stash onto it, close it — the closed
        // span now carries the job and the corr in the journal.
        let mut span = h.timeline.span(Phase::Tool, Ids::new(), Some(ToolKind::JobStart));
        span.amend_ids(Ids::new().with_job(stashed_job, stashed_corr));
        span.end(Outcome::Ok, Fields::default());
        let lines = h.lines();
        let amended = lines
            .iter()
            .find(|l| l["k"] == "end" && l["ph"] == "tool" && hex(&l["corr"]) == corr)
            .unwrap_or_else(|| panic!("no amended tool span: {lines:#?}"));
        assert_eq!(hex(&amended["job"]), id, "amend links the job");
        assert_eq!(hex(&amended["corr"]), corr, "amend links the corr");
        }).await;
    }

    /// T28: only the exit code decides. "error" in the output with exit 0
    /// is `ok`; "success" with exit 2 is `error`.
    #[tokio::test]
    async fn t28_exit_code_decides_not_the_text() {
        let h = Harness::new(Limits::default());
        let noisy_ok = h.start("echo 'error: everything is broken'; exit 0").await;
        let waited = h.wait(&job_id(&noisy_ok), 10_000).await;
        assert_eq!(waited.v["outcome"], "ok");
        assert_eq!(waited.v["exit_code"], 0);
        assert_eq!(waited.v["state"], "exited");
        assert!(!waited.err);

        let quiet_fail = h.start("echo 'success: all tests passed'; exit 2").await;
        let waited = h.wait(&job_id(&quiet_fail), 10_000).await;
        assert_eq!(waited.v["outcome"], "error");
        assert_eq!(waited.v["exit_code"], 2);
        assert_eq!(waited.v["state"], "failed");
        assert!(waited.err, "a failed job must be an is_error result");
    }

    /// T29 (first half): cursor reads with `max_bytes=10` over multibyte
    /// UTF-8 neither repeat nor split a character.
    #[tokio::test]
    async fn t29_cursor_reads_never_split_a_character() {
        let h = Harness::new(Limits::default());
        let text = "héllo wörld ✓✓✓ — 你好世界";
        let started = h.start(&format!("printf '%s' '{text}'")).await;
        let id = job_id(&started);
        let waited = h.wait(&id, 10_000).await;
        assert_eq!(waited.v["outcome"], "ok", "{}", waited.text);

        let mut cursor = 0u64;
        let mut seen = String::new();
        for _ in 0..64 {
            let chunk = h.output(&id, cursor, 10).await;
            let piece = chunk.v["output"].as_str().unwrap_or_default().to_string();
            assert!(piece.len() <= 10, "a read returned more than max_bytes: {piece:?}");
            assert!(std::str::from_utf8(piece.as_bytes()).is_ok());
            let next = chunk.v["next_cursor"].as_u64().unwrap();
            assert!(next >= cursor);
            cursor = next;
            seen.push_str(&piece);
            if chunk.v["eof"] == true {
                break;
            }
            assert!(!piece.is_empty(), "no progress with eof=false: {}", chunk.text);
        }
        assert_eq!(seen, text, "cursor reads must reproduce the output exactly");
        assert_eq!(cursor, text.len() as u64);
    }

    /// T29 (second half): bytes past the disk cap are counted, not
    /// silently dropped, and the tail preview still reflects the newest
    /// output.
    #[tokio::test]
    async fn t29_bytes_past_the_disk_cap_are_reported_as_lost() {
        let h = Harness::new(Limits { agent: 4, session: 16, spill_cap: 100 });
        let started = h.start("head -c 500 /dev/zero | tr '\\0' x").await;
        let id = job_id(&started);
        let waited = h.wait(&id, 10_000).await;
        assert_eq!(waited.v["outcome"], "ok", "{}", waited.text);
        assert_eq!(waited.v["out_bytes"], 500);

        let out = h.output(&id, 0, 30_000).await;
        assert_eq!(out.v["lost_bytes"], 400, "{}", out.text);
        assert_eq!(out.v["truncated"], true);
        assert_eq!(out.v["output"].as_str().unwrap().len(), 100);
        assert_eq!(out.v["eof"], true);
        assert_eq!(bash::MAX_OVERFLOW_BYTES, 64 * 1024 * 1024);
    }

    /// The 30 KB tail preview is what a reader gets when the spill file
    /// has gone away, and it is bounded.
    #[tokio::test]
    async fn a_missing_spill_file_falls_back_to_the_bounded_tail() {
        let h = Harness::new(Limits::default());
        let started = h.start("head -c 40000 /dev/zero | tr '\\0' y").await;
        let id = job_id(&started);
        assert_eq!(h.wait(&id, 10_000).await.v["outcome"], "ok");
        let job = h.manager().find(&id).expect("job");
        std::fs::remove_file(&job.spill_path).expect("spill file exists before the read");
        let out = h.output(&id, 0, 30_000).await;
        assert_eq!(out.v["truncated"], true);
        let text = out.v["output"].as_str().unwrap();
        assert_eq!(text.len(), PREVIEW_BYTES, "the preview is the last 30 KB");
        assert!(text.bytes().all(|b| b == b'y'));
    }

    /// T30: cancel reaches the whole process group, background children
    /// included.
    #[cfg(unix)]
    #[tokio::test]
    async fn t30_cancel_kills_the_whole_group_including_background_children() {
        let h = Harness::new(Limits::default());
        let started = h
            .start("echo $$ > leader.pid; sleep 30 & echo $! > child.pid; wait")
            .await;
        let id = job_id(&started);
        let leader = h.file("leader.pid").await;
        let child = h.file("child.pid").await;
        assert!(alive(&leader) && alive(&child));

        let cancelled = h.cancel(&id).await;
        assert_eq!(cancelled.v["state"], "cancelled", "{}", cancelled.text);
        assert!(dead(&leader).await, "the group leader survived a cancel");
        assert!(dead(&child).await, "a background child survived a cancel");
        assert_eq!(h.list().await.v["jobs"].as_array().unwrap().len(), 1);
    }

    /// The documented limit, same as `bash`: a descendant that leaves the
    /// group with `setsid` is not reached by the group kill.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancel_does_not_reach_a_setsid_descendant() {
        if !Path::new("/usr/bin/setsid").exists() && !Path::new("/bin/setsid").exists() {
            return; // util-linux not installed: nothing to assert
        }
        let h = Harness::new(Limits::default());
        let started = h
            .start("setsid sh -c 'echo $$ > escaped.pid; sleep 30' & sleep 30")
            .await;
        let id = job_id(&started);
        let escaped = h.file("escaped.pid").await;
        assert!(alive(&escaped));
        assert_eq!(h.cancel(&id).await.v["state"], "cancelled");
        // Still alive: outside the group by construction, and that is the
        // known limitation the design documents (§9).
        assert!(alive(&escaped), "setsid descendants cannot be reached");
        // SAFETY: cleaning up our own test process.
        unsafe {
            libc::kill(escaped.trim().parse::<i32>().unwrap(), libc::SIGKILL);
        }
    }

    /// T31: the owning agent going away stops every running job, and the
    /// timeline records them as cancelled.
    #[cfg(unix)]
    #[tokio::test]
    async fn t31_dropping_the_manager_cancels_every_running_job() {
        let mut h = Harness::new(Limits::default());
        let a = job_id(&h.start("echo $$ > a.pid; sleep 30").await);
        let b = job_id(&h.start("echo $$ > b.pid; sleep 30").await);
        let pa = h.file("a.pid").await;
        let pb = h.file("b.pid").await;
        assert!(alive(&pa) && alive(&pb));

        h.close();
        for pid in [&pa, &pb] {
            assert!(dead(pid).await, "job process {pid} survived the session ending");
        }
        let lines = h.lines();
        let ended = lines
            .iter()
            .filter(|l| {
                l["k"] == "end"
                    && l["ph"] == "job"
                    && l["outcome"] == "cancelled"
                    && [&a, &b].contains(&&l["job"].as_str().unwrap_or_default().to_string())
            })
            .count();
        assert_eq!(ended, 2, "both job spans must end cancelled: {lines:#?}");
    }

    /// Finding 23: the completion notice is queued *before* the session
    /// counter drops, so a print-mode drain that sees 0 running jobs always
    /// finds every notice already queued.
    #[tokio::test]
    async fn finish_notifies_before_the_session_counter_drops() {
        let running = Arc::new(AtomicUsize::new(0));
        let seen_at_notify: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
        let (probe, sink) = (running.clone(), seen_at_notify.clone());
        let manager = Arc::new(JobManager::with(
            "a1".into(),
            Limits::default(),
            TimelineWriter::default(),
            Arc::new(move |_text: String| lock(&sink).push(probe.load(Ordering::Acquire))),
            running.clone(),
        ));
        let cwd = crate::ScratchPath::dir("nanopi-job-order-");
        let ctx = ToolContext { cwd: cwd.to_path_buf() };
        let out = JobStartTool::new(manager.clone()).execute(json!({"command": "true"}), &ctx).await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        for _ in 0..200 {
            if running.load(Ordering::Acquire) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(running.load(Ordering::Acquire), 0);
        assert_eq!(*lock(&seen_at_notify), vec![1], "the notice went out while the job still counted as running");
    }

    /// Finding 24: the monitor disarms the group before it reaps the
    /// leader, so once the job is terminal no armed group is left for
    /// `stop_all` to signal (a reaped pgid could already be recycled).
    #[cfg(unix)]
    #[tokio::test]
    async fn the_group_is_disarmed_before_the_leader_is_reaped() {
        let h = Harness::new(Limits::default());
        let started = h.start("exit 3").await;
        let id = job_id(&started);
        let res = h.wait(&id, 5_000).await;
        assert_eq!(res.v["exit_code"], 3, "{}", res.text);
        let job = h.manager().find(&id).expect("job");
        assert!(lock(&job.group).is_none(), "no armed group survives the reap");
        // A late stop_all (the manager-drop path) has nothing to signal.
        h.manager().stop_all();
        assert_eq!(job.state(), JobState::Failed, "a finished job keeps its outcome");
    }

    /// Finding 24, the monitor side: a leader that closed its pipes but is
    /// still running is not reaped (so its pgid stays reserved) until it
    /// exits; a cancel during that window still kills it through the armed
    /// group.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_leader_that_closed_its_pipes_stays_signalable_until_it_exits() {
        let h = Harness::new(Limits::default());
        let started = h.start("exec >/dev/null 2>&1; echo $$ > lead.pid; sleep 30").await;
        let id = job_id(&started);
        let pid = h.file("lead.pid").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let job = h.manager().find(&id).expect("job");
        assert!(lock(&job.group).is_some(), "the group stays armed while the leader runs");
        assert!(!job.is_terminal());
        let _ = h.cancel(&id).await;
        assert!(dead(&pid).await, "the cancel reached the leader");
        let res = h.wait(&id, 5_000).await;
        assert!(res.v["state"] != "running", "{}", res.text);
    }

    /// T32: a rule that denies `bash` denies `job_start` too, and the
    /// hook name alias is what makes a `bash` matcher reach it.
    #[tokio::test]
    async fn t32_a_bash_deny_rule_also_denies_job_start() {
        crate::sudo::set_policy(crate::sudo::Policy {
            mode: crate::sudo::SudoMode::Never,
            agents: false,
            availability: crate::sudo::Availability::NeedsPassword,
            role: crate::sudo::Role::Agent,
        });
        let h = Harness::new(Limits::default());
        let refused = h.start("sudo -n true").await;
        assert!(refused.err, "{}", refused.text);
        assert!(refused.text.starts_with("sudo refused:"), "{}", refused.text);
        assert_eq!(
            h.list().await.v["jobs"].as_array().unwrap().len(),
            0,
            "a refused command must not create a job"
        );
        // The hook/deny-rule alias: `bash` gating must reach `job_start`.
        assert_eq!(crate::tool::hook_tool_name("job_start"), "bash");
        assert!(crate::agent::hook::matcher_matches(
            "bash",
            crate::tool::hook_tool_name("job_start")
        ));
        assert_eq!(crate::tool::hook_tool_name("read"), "read");
    }

    /// T32 (end-to-end half): a real `tool_execution_start` hook whose
    /// matcher is the literal `bash` blocks a `job_start` call through
    /// the same `run_hooks` the agent loop uses — the alias is what the
    /// loop passes as the hook's subject, so a deny rule written for
    /// `bash` cannot be slipped past by starting the command as a job.
    ///
    /// The hook is a real command hook that exits 2; no registry, no
    /// provider, no turn is involved.
    #[cfg(unix)]
    #[tokio::test]
    async fn t32_a_real_bash_matcher_hook_blocks_job_start() {
        use crate::agent::hook::{run_hooks, HookConfig, HookEvent, HookOutcome};
        let hook = HookConfig {
            matcher: "bash".into(),
            kind: "command".into(),
            command: "exit 2".into(),
            timeout: 5_000,
        };
        let cwd = h_cwd();
        let (outcome, _) = run_hooks(
            std::slice::from_ref(&hook),
            HookEvent::ToolExecutionStart,
            crate::tool::hook_tool_name("job_start"),
            Some("call-1"),
            json!({"command": "echo hi"}),
            &cwd,
            Some("s1"),
        )
        .await;
        assert!(
            matches!(outcome, HookOutcome::Block { .. }),
            "a `bash` matcher must block job_start, got {outcome:?}"
        );
        // And the alias does not stop other tools from being seen as
        // themselves: `read` stays `read`, so a `bash` rule leaves it be.
        let (outcome, _) = run_hooks(
            std::slice::from_ref(&hook),
            HookEvent::ToolExecutionStart,
            crate::tool::hook_tool_name("read"),
            Some("call-2"),
            json!({}),
            &cwd,
            Some("s1"),
        )
        .await;
        assert!(matches!(outcome, HookOutcome::Allow), "read must not match `bash`");
    }

    fn h_cwd() -> std::path::PathBuf {
        std::env::temp_dir()
    }

    /// The model is told it gets a completion notice, so it ends the
    /// turn instead of waiting on the job just to learn that it ended.
    #[test]
    fn job_start_description_says_completion_is_notified() {
        let h = Harness::new(Limits::default());
        let d = JobStartTool::new(h.manager()).spec().description;
        assert!(d.contains("When it finishes you are notified automatically."), "{d}");
    }

    /// T33: the 5th concurrent job is refused in band, never queued.
    #[tokio::test]
    async fn t33_a_fifth_concurrent_job_is_rejected_inline() {
        let h = Harness::new(Limits::default());
        for n in 0..4 {
            let started = h.start("sleep 30").await;
            assert!(!started.err, "job {n}: {}", started.text);
            assert_eq!(started.v["state"], "running");
        }
        let fifth = h.start("sleep 30").await;
        assert!(fifth.err, "the 5th job must be refused: {}", fifth.text);
        assert!(fifth.text.contains("never queued"), "{}", fifth.text);
        assert!(fifth.text.contains("max 4") || fifth.text.contains("max 4."), "{}", fifth.text);
        let listed = h.list().await;
        assert_eq!(listed.v["jobs"].as_array().unwrap().len(), 4, "nothing queued");
        assert_eq!(listed.v["agent"], "a1");
    }

    /// Arguments are validated, never clamped, and an unknown job is an
    /// in-band error rather than a tool failure.
    #[tokio::test]
    async fn bad_arguments_and_unknown_jobs_are_errors_not_panics() {
        let h = Harness::new(Limits::default());
        let start = JobStartTool::new(h.manager());
        for args in [
            json!({"command": "true", "timeout_secs": 0}),
            json!({"command": "true", "timeout_secs": 86_401}),
            json!({"command": "true", "timeout_secs": 1.5}),
            json!({"command": 3}),
            json!({}),
        ] {
            let err = start.execute(args.clone(), &h.ctx()).await.expect_err("must be refused");
            assert!(matches!(err, ToolError::InvalidArgs(_)), "{args}: {err}");
        }
        let output = JobOutputTool::new(h.manager());
        for args in [
            json!({"job": "j-0000"}),
            json!({"job": "nope"}),
        ] {
            let out = output.execute(args.clone(), &h.ctx()).await.unwrap();
            assert!(out.is_error, "{args}");
            assert!(out.content.contains("not found"), "{}", out.content);
        }
        for args in [
            json!({"job": "j-0000", "max_bytes": 30_001}),
            json!({"job": "j-0000", "max_bytes": 0}),
            json!({"job": "j-0000", "cursor": -1}),
        ] {
            let err = output.execute(args.clone(), &h.ctx()).await.expect_err("must be refused");
            assert!(matches!(err, ToolError::InvalidArgs(_)), "{args}: {err}");
        }
        let wait = JobWaitTool::new(h.manager());
        let err = wait
            .execute(json!({"job": "j-0000", "max_wait_ms": 600_001}), &h.ctx())
            .await
            .expect_err("must be refused");
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    /// A job that nobody waits for still finishes, notifies once, and its
    /// output is readable afterwards; `job_list` reports it as terminal.
    #[tokio::test]
    async fn a_job_nobody_waits_for_still_reports_once() {
        let h = Harness::new(Limits::default());
        let started = h.start("printf done").await;
        let id = job_id(&started);
        let job = h.manager().find(&id).expect("job");
        for _ in 0..400 {
            if job.is_terminal() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(job.is_terminal());
        assert_eq!(h.notes().len(), 1);
        let listed = h.list().await;
        let row = &listed.v["jobs"][0];
        assert_eq!(row["job"], format!("j-{}", &id[..4]));
        assert_eq!(row["job_id"], id);
        assert_eq!(row["state"], "exited");
        assert_eq!(row["outcome"], "ok");
        assert_eq!(row["out_bytes"], 4);
        assert!(row["elapsed_ms"].as_u64().is_some());
        // `job_wait` on a finished job returns at once, not after the cap.
        let started_at = Instant::now();
        let waited = h.wait(&format!("j-{}", &id[..4]), 300_000).await;
        assert!(started_at.elapsed() < Duration::from_secs(2));
        assert_eq!(waited.v["state"], "exited");
    }

    /// `job_wait` gives up at its own cap and leaves the job running.
    #[tokio::test]
    async fn job_wait_times_out_without_stopping_the_job() {
        let h = Harness::new(Limits::default());
        let id = job_id(&h.start("sleep 30").await);
        let waited = h.wait(&id, 50).await;
        assert_eq!(waited.v["state"], "running");
        assert_eq!(waited.v["outcome"], Value::Null);
        assert!(!waited.err, "a wait timeout is not a job failure");
        assert_eq!(h.cancel(&id).await.v["state"], "cancelled");
    }

    /// The job's own deadline kills it and labels it `timed_out`.
    #[tokio::test]
    async fn a_job_timeout_kills_the_group_and_reports_timed_out() {
        let h = Harness::new(Limits::default());
        let out = JobStartTool::new(h.manager())
            .execute(json!({"command": "sleep 30", "timeout_secs": 1}), &h.ctx())
            .await
            .unwrap();
        let started = parse(out);
        assert!(!started.err);
        let started_at = Instant::now();
        let waited = h.wait(&job_id(&started), 20_000).await;
        assert_eq!(waited.v["state"], "timed_out");
        assert_eq!(waited.v["outcome"], "timeout");
        assert!(started_at.elapsed() < Duration::from_secs(10), "the grace must be bounded");
        assert_eq!(h.notes().len(), 1);
        assert!(h.notes()[0].contains("timed out"), "{:?}", h.notes());
    }

    /// Nothing about a job's command or output reaches the timeline: only
    /// the closed vocabulary and numbers (design §7).
    #[tokio::test]
    async fn the_timeline_never_contains_the_command_or_its_output() {
        let h = Harness::new(Limits::default());
        let id = job_id(&h.start("printf 'SECRET_OUTPUT'").await);
        assert_eq!(h.wait(&id, 10_000).await.v["outcome"], "ok");
        // `lines()` drains the writer, so the journal is on disk by now.
        assert!(!h.lines().is_empty());
        let text = std::fs::read_to_string(h.dir.join(timeline::FILE)).unwrap();
        assert!(!text.contains("SECRET_OUTPUT"), "{text}");
        assert!(!text.contains("printf"), "{text}");
        assert!(!text.contains(&h.cwd.display().to_string()), "{text}");
    }
}
