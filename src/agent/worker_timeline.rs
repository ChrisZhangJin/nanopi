//! Shared worker timeline: event model, writer, reader and reducer (design §1).
//!
//! One `timeline.jsonl` per worker archive directory, always on for workers
//! (a non-worker process pays one `OnceLock` check per call and allocates
//! nothing). Lines carry **fixed enums, numbers and random ids only** — no
//! prompt, reply, command, path, provider text, host or upstream call id can
//! be expressed by these types, so none can reach disk through this module
//! (design §1.2, §7).
//!
//! # API for hook points
//!
//! Producers in the worker process use the module-level functions; they are
//! no-ops outside a worker (`NANOPI_WORKER_DIR` unset).
//!
//! | Function | Hook point |
//! |---|---|
//! | [`boot()`] | once per worker process start, after the prompts are built |
//! | [`span()`] + [`SpanGuard::end`] | any begin/end pair below |
//! | [`complete()`] | a span that is only known afterwards (`from_mono`) |
//! | [`progress()`] | long spans: bash output growth, body bytes, job output |
//! | [`span_tool()`] | the same, for `tool` / `exec` / `job` spans (tool enum) |
//! | [`recovered()`] | adapter, when a retried request finally succeeded |
//! | [`RequestIds`] (`next`, `ids`, `retry`) | the adapter's per-request / per-attempt keys |
//! | [`next_req()`] / [`next_turn()`] / [`next_batch()`] / [`next_call()`] | id allocation for the hooks below |
//! | [`set_call_base()`] | a child that resumes an existing transcript (`call` continues above it) |
//!
//! Span hook points (`Phase` in parentheses):
//!
//! | Hook location | Call |
//! |---|---|
//! | `agent::loop_::Agent::run_turn` / `run_turn_inner` | `span(Phase::Turn, ids)` |
//! | `provider::{anthropic,openai}` request loop, after the `HttpHeaders` child span opens | `span(Phase::Headers, ids{req, try_, ..})` |
//! | same, after headers are handed to the body reader | `span(Phase::Body, ids)` + `progress()` on bytes |
//! | same, inside `provider::retry::backoff` sleep | `span(Phase::RetryWait, ids)` with `wait_ms` |
//! | same, when a retried request succeeds | `recovered(req, try_)` |
//! | `agent::loop_::run_one_tool` (`ToolExecute` inner) | `span(Phase::Tool, ids{call, batch, ..})`, `span(Phase::Exec, ..)` inside |
//! | `agent::loop_::Agent::maybe_compact` (only when it actually compacts) | `span(Phase::Compact, ids)` |
//! | `tool::agent` supervisor lifecycle (`WorkerClock`, spawn, wait, merge) | [`TimelineWriter::for_dir`] + `span(Phase::{Queue,Startup,Merge,Verify})`, [`TimelineWriter::begin_run`], [`TimelineWriter::proc_start`], [`TimelineWriter::proc_exit`], [`TimelineWriter::end_run`] |
//! | `mode::worker_pause` (from `pause.ack` to resume/exit) | `span(Phase::Pause, ..)` on the child writer, or `for_dir` writer |
//! | `JobManager` (design §6.7) | `span(Phase::Job, ids{job, corr, ..})`, `job_*` tool spans share `corr` |
//!
//! Readers/reducers (supervisor, TUI) use [`TimelineReader`], [`aggregate`],
//! [`live_view`] and [`summary`]. Nothing here calls into the UI and nothing
//! in the UI is required for the writer to work.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::agent::worker_events::DIR_ENV;
use crate::provider::Cause;

/// Schema version of `TimelineLine`. A breaking change bumps it; readers
/// skip lines from unknown versions instead of failing.
pub const VERSION: u8 = 1;
/// Appended journal inside the worker directory.
pub const FILE: &str = "timeline.jsonl";
/// Short-lived live snapshot (replaced, never a history).
pub const LIVE_FILE: &str = "timeline.live";
/// Terminal summary cache, rebuilt when its source stamp does not match.
pub const SUMMARY_FILE: &str = "timeline-summary.json";
/// Sidecar used to serialise appends from several writers.
pub const LOCK: &str = ".timeline.lock";
/// Identity hand-off: the child process adopts the `proc` id the supervisor
/// recorded as `proc_start.target_proc`, so its lines are attributed to the
/// dispatch (design §1.2). Set on the child's command, never inherited from a
/// grandparent (the supervisor always overwrites it).
pub const PROC_ENV: &str = "NANOPI_TIMELINE_PROC";
/// Identity hand-off: the child adopts the supervisor's `dispatch` id, so its
/// lines carry the same execution id. Same rules as [`PROC_ENV`].
pub const DISPATCH_ENV: &str = "NANOPI_TIMELINE_DISPATCH";

/// Bounded producer queue: producers `try_send` and never block.
const QUEUE: usize = 1024;
/// Hard per-line limit; longer lines are dropped, never truncated mid-JSON.
pub const MAX_LINE: usize = 2048;
/// Soft budget: past this the writer stops `progress` samples and low
/// priority `begin` lines (design §1.4).
pub const SOFT_CAP: u64 = 18 * 1024 * 1024;
/// Hard budget for one worker's journal.
pub const HARD_CAP: u64 = 20 * 1024 * 1024;
/// Tail space kept for `cap_reached`, terminal records and the summary.
const RESERVE: u64 = 64 * 1024;

/// Journal budgets. The defaults are the design's 18/20 MiB; tests use small
/// values so the cap behaviour is exercised without writing 18 MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    pub soft: u64,
    pub hard: u64,
    pub reserve: u64,
}

impl Default for Caps {
    fn default() -> Self {
        Self { soft: SOFT_CAP, hard: HARD_CAP, reserve: RESERVE }
    }
}
/// Minimum spacing between two `progress` lines of the same span.
pub const PROGRESS_INTERVAL_MS: u64 = 30_000;
/// `timeline.live` is republished at most this often.
const LIVE_INTERVAL: Duration = Duration::from_millis(1000);
/// Heartbeat refresh even when nothing changed.
const HEARTBEAT: Duration = Duration::from_secs(15);
/// Active spans kept in the live snapshot.
const LIVE_SPANS: usize = 32;
/// Serialised live snapshot budget.
const LIVE_BYTES: usize = 4096;
/// Summary cache budget.
pub const SUMMARY_MAX: usize = 16 * 1024;

// ---------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------

/// Random 128-bit identifier (`proc`, `dispatch`, `job`, `corr`).
///
/// Serialised as 32 lowercase hex chars. Random, never a PID, a file maximum
/// or a `--continue` counter (design §1.2).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id([u8; 16]);

impl Id {
    /// A fresh random id.
    pub fn random() -> Self {
        let mut bytes = [0u8; 16];
        let rng = ring::rand::SystemRandom::new();
        if ring::rand::SecureRandom::fill(&rng, &mut bytes).is_err() {
            // Entropy failure must not stop a worker: UUID v7 is still unique.
            bytes = *crate::util::uuid::v7().as_bytes();
        }
        Self(bytes)
    }

    /// 32 lowercase hex characters.
    pub fn to_hex(self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(32);
        for b in self.0 {
            out.push(HEX[usize::from(b >> 4)] as char);
            out.push(HEX[usize::from(b & 0xf)] as char);
        }
        out
    }

    /// Parse 32 hex characters; `None` for anything else.
    pub fn from_hex(text: &str) -> Option<Self> {
        if text.len() != 32 {
            return None;
        }
        let mut bytes = [0u8; 16];
        for (i, chunk) in text.as_bytes().chunks(2).enumerate() {
            let hi = (chunk[0] as char).to_digit(16)?;
            let lo = (chunk[1] as char).to_digit(16)?;
            bytes[i] = u8::try_from(hi * 16 + lo).ok()?;
        }
        Some(Self(bytes))
    }

    /// Short display form (`j-7f3a` style prefixes use this).
    pub fn short(self) -> String {
        self.to_hex()[..4].to_string()
    }
}

impl std::fmt::Debug for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl std::fmt::Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl Serialize for Id {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        Self::from_hex(&text).ok_or_else(|| serde::de::Error::custom("id must be 32 hex chars"))
    }
}

// ---------------------------------------------------------------------------
// Event model (design §1.2)
// ---------------------------------------------------------------------------

/// Record kind. Closed vocabulary; a v1 reader knows every value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Supervisor: a dispatch starts (queue → terminal publish).
    RunStart,
    /// Supervisor: the dispatch reached a terminal state.
    RunEnd,
    /// Supervisor: a child process was started (`target_proc`).
    ProcStart,
    /// Child: its loop is up (first actual operation).
    Boot,
    /// Supervisor: the child process exited (`target_proc`).
    ProcExit,
    /// A span starts (`id`, `ph` and scope ids).
    Begin,
    /// A span ends (`id`); with `from_mono` + `ph` it is self-sufficient.
    End,
    /// A rate-limited mid-span sample (bytes, quiet time).
    Progress,
    /// Worker submitted a plan step; only its ordinal is recorded.
    Step,
    /// The request `(req, try)` succeeded: clears its retry marker.
    Recovered,
    /// The writer stopped recording detail: the journal is capped.
    CapReached,
}

/// Phase of a span. `Local` and `Unknown` are only ever produced by the
/// reducer, never written: they are the remainder of the sweep line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Queue,
    Startup,
    Turn,
    Request,
    Proc,
    Headers,
    Body,
    RetryWait,
    Pause,
    Tool,
    Exec,
    Compact,
    Merge,
    Verify,
    Job,
}

impl Phase {
    /// Whether this phase takes wall-clock time in the sweep line. Containers
    /// (`turn`, `request`, `proc`), the inner `exec` detail span and the
    /// separate `job` lane do not (design §5.1 step 3).
    pub fn is_leaf(self) -> bool {
        !matches!(self, Self::Turn | Self::Request | Self::Proc | Self::Exec | Self::Job)
    }

    /// Priority for the sweep line: lower wins (design §5.1).
    fn priority(self) -> u8 {
        match self {
            Self::Pause => 0,
            Self::RetryWait => 1,
            Self::Tool => 2,
            Self::Compact => 3,
            Self::Headers => 4,
            Self::Body => 5,
            Self::Startup => 6,
            Self::Queue => 7,
            Self::Merge => 8,
            Self::Verify => 9,
            // Not allocated by the sweep; kept last so the mapping is total.
            Self::Turn | Self::Request | Self::Proc | Self::Exec | Self::Job => 10,
        }
    }

    /// Wall-clock bucket name, matching the design's table order.
    pub fn label(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::Startup => "startup",
            Self::Turn => "turn",
            Self::Request => "request",
            Self::Proc => "proc",
            Self::Headers => "headers",
            Self::Body => "body",
            Self::RetryWait => "retry_wait",
            Self::Pause => "pause",
            Self::Tool => "tool",
            Self::Exec => "exec",
            Self::Compact => "compact",
            Self::Merge => "merge",
            Self::Verify => "verify",
            Self::Job => "job",
        }
    }

    /// Phases whose `begin` line survives the cap (design §1.4).
    fn important(self) -> bool {
        matches!(self, Self::Pause | Self::RetryWait | Self::Tool | Self::Headers | Self::Body | Self::Compact)
    }
}

/// Fixed tool vocabulary. Anything that is not a known built-in is
/// `external`; MCP tools (`mcp__*`) are `mcp` (design §1.2, §5.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Bash,
    Read,
    Write,
    Edit,
    Find,
    Grep,
    Ls,
    Agent,
    StepDone,
    JobStart,
    JobOutput,
    JobWait,
    JobCancel,
    JobList,
    SessionRecall,
    Mcp,
    External,
}

impl ToolKind {
    /// Map a tool name to the closed vocabulary.
    pub fn from_tool_name(name: &str) -> Self {
        match name {
            "bash" => Self::Bash,
            "read" => Self::Read,
            "write" => Self::Write,
            "edit" => Self::Edit,
            "find" => Self::Find,
            "grep" => Self::Grep,
            "ls" => Self::Ls,
            "agent" => Self::Agent,
            "step_done" => Self::StepDone,
            "job_start" => Self::JobStart,
            "job_output" => Self::JobOutput,
            "job_wait" => Self::JobWait,
            "job_cancel" => Self::JobCancel,
            "job_list" => Self::JobList,
            "session_recall" => Self::SessionRecall,
            other => {
                if other.starts_with("mcp__") {
                    Self::Mcp
                } else {
                    Self::External
                }
            }
        }
    }

    /// Stable display name.
    pub fn label(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Read => "read",
            Self::Write => "write",
            Self::Edit => "edit",
            Self::Find => "find",
            Self::Grep => "grep",
            Self::Ls => "ls",
            Self::Agent => "agent",
            Self::StepDone => "step_done",
            Self::JobStart => "job_start",
            Self::JobOutput => "job_output",
            Self::JobWait => "job_wait",
            Self::JobCancel => "job_cancel",
            Self::JobList => "job_list",
            Self::SessionRecall => "session_recall",
            Self::Mcp => "mcp",
            Self::External => "external",
        }
    }

    /// Whether the tool may run for a long time (job lane / quiet rules).
    pub fn is_command(self) -> bool {
        matches!(self, Self::Bash | Self::JobStart | Self::JobWait)
    }
}

/// Terminal outcome of a span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    Error,
    Cancelled,
    Timeout,
    Interrupted,
}

/// One line of `timeline.jsonl` (schema v1).
///
/// Every field is an enum, a number or a random id. There is deliberately no
/// free-text field: no prompt, reply, command, path, provider body, error
/// text or upstream call id can be represented.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineLine {
    /// Schema version; readers skip lines from unknown versions.
    pub v: u8,
    /// Monotone per writer process, assigned before enqueue.
    pub seq: u64,
    /// Writer's random 128-bit process id.
    pub proc: Id,
    /// Unix milliseconds: display and cross-reopen ordering only.
    pub at: u64,
    /// Monotone milliseconds inside the writing process: all durations.
    pub mono: u64,
    /// Record kind.
    pub k: Kind,
    /// 1-based plan step number for a `step` record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<u8>,
    /// Execution this record belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<Id>,
    /// Child process a supervisor `proc_start` / `proc_exit` refers to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_proc: Option<Id>,
    /// Routing attempt; a route switch increments it and clears `cont`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    /// Same-route auto-continuation count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cont: Option<u32>,
    /// Span key, unique per process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u32>,
    /// Parent span in the same process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u32>,
    /// Turn number inside the process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u32>,
    /// `execute_tool_calls` batch number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<u32>,
    /// Provider request key `(proc, req)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub req: Option<u32>,
    /// Physical attempt key `(proc, req, try)`, from 0.
    #[serde(default, rename = "try", skip_serializing_if = "Option::is_none")]
    pub try_: Option<u32>,
    /// 1-based `tool_call` ordinal in this dispatch's transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<u32>,
    /// Background job id (session scoped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<Id>,
    /// Locally generated correlation key joining start / lane / wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corr: Option<Id>,
    /// Span phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ph: Option<Phase>,
    /// Tool class for `tool` / `exec` / `job` spans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<ToolKind>,
    /// Terminal outcome of an `end` line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    /// HTTP status digits only, never a body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Closed network cause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
    /// Job numeric exit code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Cumulative response bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// Cumulative tool output bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_bytes: Option<u64>,
    /// Body first-byte offset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttfb_ms: Option<u64>,
    /// Milliseconds since the last corresponding byte progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_ms: Option<u64>,
    /// Planned wait length (retry backoff, continuation cooldown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    /// Start of the span on the writer's own clock, for a self-sufficient end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_mono: Option<u64>,
    /// Writer's cumulative number of failed enqueues/writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped: Option<u64>,
    /// Optional shared-monotone sample for cross-process projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_mono: Option<u64>,
}

impl TimelineLine {
    /// A record with only the required fields filled (`at` mirrors `mono`).
    /// The writer builds its own lines; this is for fixtures and for tools
    /// that replay a journal.
    pub fn new(k: Kind, proc: Id, seq: u64, mono: u64) -> Self {
        Self {
            v: VERSION,
            seq,
            proc,
            at: mono,
            mono,
            k,
            step: None,
            dispatch: None,
            target_proc: None,
            attempt: None,
            cont: None,
            id: None,
            parent: None,
            turn: None,
            batch: None,
            req: None,
            try_: None,
            call: None,
            job: None,
            corr: None,
            ph: None,
            tool: None,
            outcome: None,
            status: None,
            cause: None,
            exit_code: None,
            bytes: None,
            out_bytes: None,
            ttfb_ms: None,
            quiet_ms: None,
            wait_ms: None,
            from_mono: None,
            dropped: None,
            anchor_mono: None,
        }
    }

    /// Set the wall-clock timestamp explicitly (fixtures only).
    pub fn at(mut self, at: u64) -> Self {
        self.at = at;
        self
    }

    /// Mark this line as a span `begin`/`end` for `id` in `ph`.
    pub fn span(mut self, id: u32, ph: Phase) -> Self {
        self.id = Some(id);
        self.ph = Some(ph);
        self
    }

    /// Attach scope ids.
    pub fn ids(mut self, ids: Ids) -> Self {
        let k = self.k;
        if k != Kind::RunStart && k != Kind::RunEnd {
            ids.apply(&mut self);
        }
        self
    }

    /// Attach a tool class.
    pub fn tool(mut self, tool: ToolKind) -> Self {
        self.tool = Some(tool);
        self
    }

    /// Attach a terminal outcome.
    pub fn outcome(mut self, outcome: Outcome) -> Self {
        self.outcome = Some(outcome);
        self
    }

    /// Attach numeric/typed fields.
    pub fn fields(mut self, fields: Fields) -> Self {
        fields.apply(&mut self);
        self
    }

    /// Attach the execution id.
    pub fn dispatch(mut self, dispatch: Id) -> Self {
        self.dispatch = Some(dispatch);
        self
    }

    /// Name the child process this supervisor record refers to.
    pub fn target(mut self, target: Id) -> Self {
        self.target_proc = Some(target);
        self
    }

    /// Declare where the span started (`end + from_mono` is self-sufficient).
    pub fn from_mono(mut self, from_mono: u64) -> Self {
        self.from_mono = Some(from_mono);
        self
    }
}

/// Numbers a hook may attach to a span end or a `progress` sample.
/// Unknown stays `None`; it is never written as zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttfb_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
}

impl Fields {
    /// A `wait_ms` for a retry/cooldown span.
    pub fn wait(wait_ms: u64) -> Self {
        Self { wait_ms: Some(wait_ms), ..Self::default() }
    }

    /// A failure described by an HTTP status and/or a closed cause.
    pub fn failure(status: Option<u16>, cause: Option<Cause>) -> Self {
        Self { status, cause, ..Self::default() }
    }

    fn apply(self, line: &mut TimelineLine) {
        line.bytes = self.bytes;
        line.out_bytes = self.out_bytes;
        line.ttfb_ms = self.ttfb_ms;
        line.quiet_ms = self.quiet_ms;
        line.wait_ms = self.wait_ms;
        line.exit_code = self.exit_code;
        line.status = self.status;
        line.cause = self.cause;
    }
}

/// Scope ids for a span. All optional; the writer fills `proc`, `id` and the
/// clock fields.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ids {
    pub dispatch: Option<Id>,
    pub attempt: Option<u32>,
    pub cont: Option<u32>,
    pub parent: Option<u32>,
    pub turn: Option<u32>,
    pub batch: Option<u32>,
    pub req: Option<u32>,
    pub try_: Option<u32>,
    pub call: Option<u32>,
    pub job: Option<Id>,
    pub corr: Option<Id>,
}

impl Ids {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_dispatch(mut self, dispatch: Id) -> Self {
        self.dispatch = Some(dispatch);
        self
    }

    pub fn with_turn(mut self, turn: u32) -> Self {
        self.turn = Some(turn);
        self
    }

    pub fn with_tool_call(mut self, call: u32, batch: u32) -> Self {
        self.call = Some(call);
        self.batch = Some(batch);
        self
    }

    pub fn with_request(mut self, req: u32, try_: u32) -> Self {
        self.req = Some(req);
        self.try_ = Some(try_);
        self
    }

    pub fn with_job(mut self, job: Id, corr: Id) -> Self {
        self.job = Some(job);
        self.corr = Some(corr);
        self
    }

    fn apply(self, line: &mut TimelineLine) {
        // Never clear an id that was already set: builders are order-free.
        line.dispatch = self.dispatch.or(line.dispatch);
        line.attempt = self.attempt;
        line.cont = self.cont;
        line.parent = self.parent;
        line.turn = self.turn;
        line.batch = self.batch;
        line.req = self.req;
        line.try_ = self.try_;
        line.call = self.call;
        line.job = self.job;
        line.corr = self.corr;
    }
}

/// A job's `(job id, corr)` pair as the dispatch loop receives it from
/// the `job_*` tools' stash. Named so `run_one_tool_in_batch` can hand it
/// back without restating the tuple.
pub type JobLink = (Id, Id);

/// Identity handed over by the supervisor, if the environment carries it.
fn adopted_identity() -> Option<(Option<Id>, Option<Id>)> {
    let read = |name: &str| {
        std::env::var_os(name)
            .and_then(|v| v.to_str().map(str::to_owned))
            .and_then(|v| Id::from_hex(&v))
    };
    let (proc, dispatch) = (read(PROC_ENV), read(DISPATCH_ENV));
    (proc.is_some() || dispatch.is_some()).then_some((proc, dispatch))
}

// ---------------------------------------------------------------------------
// Clock
// ---------------------------------------------------------------------------

fn clock_base() -> Instant {
    static BASE: OnceLock<Instant> = OnceLock::new();
    *BASE.get_or_init(Instant::now)
}

/// Milliseconds since this process started. Durations use only this clock.
pub fn mono_now() -> u64 {
    u64::try_from(clock_base().elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The system-wide monotone clock in ms (`CLOCK_MONOTONIC`, design §1.2
/// `anchor_mono`): the same base for every process of one boot on one host,
/// so a supervisor and its child can be placed on one axis exactly. `None`
/// off Linux (the wall-clock fallback applies there).
pub fn anchor_now() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: valid out-pointer; CLOCK_MONOTONIC is always available.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } == 0 {
            let ms = i128::from(ts.tv_sec) * 1000 + i128::from(ts.tv_nsec) / 1_000_000;
            return u64::try_from(ms).ok();
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Unix milliseconds, for display and ordering across reopens.
pub fn at_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

enum Msg {
    Line(Box<TimelineLine>),
    Flush(mpsc::Sender<()>),
}

struct Inner {
    dir: PathBuf,
    caps: Caps,
    proc: Id,
    /// Execution this writer belongs to, when the supervisor handed one
    /// over through [`DISPATCH_ENV`]. Every line then carries it, so the
    /// child's own records are attributed to the same dispatch.
    dispatch: Option<Id>,
    seq: AtomicU64,
    /// Real losses only: a failed enqueue (full queue) or a failed write.
    dropped: AtomicU64,
    /// Lines the cap policy deliberately skipped (design §1.4). Not a loss:
    /// never counted as `dropped` and never an `unknown: dropped` reason.
    cap_rejected: AtomicU64,
    /// Whether this writer owns `timeline.live`. Only the worker's own
    /// writer publishes it; the supervisor's `for_dir` writer never does, so
    /// two processes never fight over one snapshot file (finding 4).
    live: bool,
    /// `timeline.live` replaces performed (tests check the 1 Hz throttle).
    live_writes: AtomicU64,
    tx: mpsc::SyncSender<Msg>,
    span_ids: AtomicU64,
    reqs: AtomicU64,
    turns: AtomicU64,
    batches: AtomicU64,
    calls: AtomicU64,
}

impl Inner {
    fn line(&self, k: Kind) -> TimelineLine {
        TimelineLine {
            v: VERSION,
            seq: self.seq.fetch_add(1, Ordering::Relaxed),
            proc: self.proc,
            at: at_now(),
            mono: mono_now(),
            k,
            step: None,
            dispatch: self.dispatch,
            target_proc: None,
            attempt: None,
            cont: None,
            id: None,
            parent: None,
            turn: None,
            batch: None,
            req: None,
            try_: None,
            call: None,
            job: None,
            corr: None,
            ph: None,
            tool: None,
            outcome: None,
            status: None,
            cause: None,
            exit_code: None,
            bytes: None,
            out_bytes: None,
            ttfb_ms: None,
            quiet_ms: None,
            wait_ms: None,
            from_mono: None,
            dropped: None,
            anchor_mono: None,
        }
    }

    fn send(&self, line: TimelineLine) {
        if self.tx.try_send(Msg::Line(Box::new(line))).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn next(&self, counter: &AtomicU64) -> u32 {
        u32::try_from(counter.fetch_add(1, Ordering::Relaxed) + 1).unwrap_or(u32::MAX)
    }
}

/// Handle to one worker directory's journal.
///
/// Cloning is cheap (an `Arc`); a writer that is not active (no worker
/// directory) turns every call into a no-op, so hook points need no guard.
#[derive(Clone)]
pub struct TimelineWriter {
    inner: Option<Arc<Inner>>,
}

impl Default for TimelineWriter {
    fn default() -> Self {
        Self { inner: None }
    }
}

impl std::fmt::Debug for TimelineWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            Some(i) => f.debug_struct("TimelineWriter").field("dir", &i.dir).field("proc", &i.proc).finish(),
            None => f.write_str("TimelineWriter(inactive)"),
        }
    }
}

/// This process's own writer, once something used it.
static GLOBAL: OnceLock<TimelineWriter> = OnceLock::new();

/// Normal-exit drain of this process's writer (design §1.4: "normal exit is
/// drained by the background writer"; finding 12). The writer thread is a
/// detached OS thread that dies with the process, so a worker that returns
/// from `main` must wait for its queued tail (final `end` records) first.
/// Bounded: at most `budget`, then give up (the summary is partial). A no-op
/// when the writer was never started — it never starts one.
pub fn shutdown(budget: Duration) -> bool {
    let Some(writer) = GLOBAL.get() else { return true };
    if !writer.active() {
        return true;
    }
    let deadline = Instant::now() + budget;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        // A full queue rejects the flush message: retry until the deadline.
        if writer.flush_within(left) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// The supervisor-side writers, one per worker directory ([`TimelineWriter::for_dir`]).
fn dir_writers() -> std::sync::MutexGuard<'static, HashMap<PathBuf, TimelineWriter>> {
    static DIRS: OnceLock<Mutex<HashMap<PathBuf, TimelineWriter>>> = OnceLock::new();
    DIRS.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(|e| e.into_inner())
}

/// `(proc, next seq)` of evicted supervisor writers, per directory: a few
/// dozen bytes each instead of a thread.
fn retired_identities() -> std::sync::MutexGuard<'static, HashMap<PathBuf, (Id, u64)>> {
    static RETIRED: OnceLock<Mutex<HashMap<PathBuf, (Id, u64)>>> = OnceLock::new();
    RETIRED.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(|e| e.into_inner())
}

/// A cached writer whose run ended is evicted after this much quiet.
#[cfg(not(test))]
const EVICT_AFTER_END: Duration = Duration::from_secs(30);
#[cfg(test)]
const EVICT_AFTER_END: Duration = Duration::from_millis(300);
/// A cached writer that never saw `run_end` is evicted after this much quiet.
const EVICT_IDLE: Duration = Duration::from_secs(600);

/// Writer thread: drop this writer's [`dir_writers`] entry when nothing but
/// the cache and the thread itself still holds it. Checked under the map
/// lock, and new handles are only cloned out under that lock, so no
/// producer can appear after the check. Returns whether the thread may exit.
fn evict_if_unused(inner: &Arc<Inner>) -> bool {
    let mut map = dir_writers();
    let ours = map.get(&inner.dir).and_then(|w| w.inner.as_ref()).is_some_and(|i| Arc::ptr_eq(i, inner));
    // 2 = the cache entry + this thread's own reference.
    if ours && Arc::strong_count(inner) == 2 {
        map.remove(&inner.dir);
        retired_identities().insert(inner.dir.clone(), (inner.proc, inner.seq.load(Ordering::Relaxed)));
        return true;
    }
    false
}

impl TimelineWriter {
    /// This process's writer, built from [`DIR_ENV`]. `inactive` outside a
    /// worker: no directory, no thread, no allocation.
    pub fn global() -> Self {
        GLOBAL
            .get_or_init(|| match std::env::var_os(DIR_ENV).map(PathBuf::from) {
                // The supervisor hands the child its `proc` and `dispatch` so
                // both sides of one execution share an identity (see
                // [`PROC_ENV`] / [`DISPATCH_ENV`]); without them the writer
                // picks its own random proc id.
                Some(dir) => Self::start_adopting(dir),
                None => Self::default(),
            })
            .clone()
    }

    /// Prefer the child's adopted identity. A standalone `--brief` run
    /// has no supervisor-provided writer, so use its archive directly.
    pub(crate) fn for_worker_archive(dir: &Path) -> Self {
        let worker = Self::global();
        if worker.inner.as_ref().is_some_and(|inner| {
            fs::canonicalize(&inner.dir).is_ok_and(|path| path == dir)
        }) {
            worker
        } else {
            Self::for_dir(dir)
        }
    }

    /// Writer for a child's directory, for the supervisor side (queue,
    /// startup, process boundaries, merge/verify, pause and continuation
    /// cooldown). Cached per path, so repeated lookups are cheap.
    ///
    /// The cache does not pin the thread forever (finding 14): once the run
    /// ended (or after a long idle spell) and no handle besides the cache is
    /// left, the writer thread evicts its own entry and exits; a later
    /// lookup starts a fresh one.
    pub fn for_dir(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        let mut map = dir_writers();
        map.entry(dir.clone())
            .or_insert_with(|| {
                // A writer re-created after eviction keeps this process's
                // identity for the directory: same `proc` (same clock axis,
                // already placed by the earlier `run_start`) and `seq`
                // continuing above the last one, so `(proc, seq)` stays unique.
                let retired = retired_identities().remove(&dir);
                let writer = Self::start_seeded(dir, Caps::default(), retired.map(|(proc, _)| (Some(proc), None)), false);
                if let (Some(inner), Some((_, seq))) = (&writer.inner, retired) {
                    inner.seq.store(seq, Ordering::Relaxed);
                }
                writer
            })
            .clone()
    }

    /// An uncached supervisor-style writer (tests).
    #[cfg(test)]
    fn start(dir: PathBuf) -> Self {
        Self::start_seeded(dir, Caps::default(), None, false)
    }

    /// Writer with explicit journal budgets (used by the cap tests).
    #[cfg(test)]
    fn start_with(dir: PathBuf, caps: Caps) -> Self {
        Self::start_seeded(dir, caps, None, true)
    }

    /// The worker's own writer: adopt the identity the supervisor passed on
    /// its command line, so `proc_start.target_proc` and `run_start.dispatch`
    /// line up with the records this process writes.
    fn start_adopting(dir: PathBuf) -> Self {
        Self::start_seeded(dir, Caps::default(), adopted_identity(), true)
    }

    fn start_seeded(dir: PathBuf, caps: Caps, adopted: Option<(Option<Id>, Option<Id>)>, live: bool) -> Self {
        let (proc, dispatch) = adopted.unwrap_or_default();
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let inner = Arc::new(Inner {
            dir: dir.clone(),
            caps,
            proc: proc.unwrap_or_else(Id::random),
            dispatch,
            seq: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            cap_rejected: AtomicU64::new(0),
            live,
            live_writes: AtomicU64::new(0),
            tx,
            span_ids: AtomicU64::new(0),
            reqs: AtomicU64::new(0),
            turns: AtomicU64::new(0),
            batches: AtomicU64::new(0),
            calls: AtomicU64::new(0),
        });
        if let Err(e) = fs::create_dir_all(&dir) {
            crate::note!("nanopi: cannot create timeline directory: {e}");
            return Self::default();
        }
        let thread_inner = inner.clone();
        // A dedicated OS thread: producers never wait for the disk, and the
        // TUI's async runtime is never blocked by this writer.
        let spawned = std::thread::Builder::new()
            .name("nanopi-timeline".into())
            .spawn(move || writer_loop(thread_inner, rx));
        if let Err(e) = spawned {
            crate::note!("nanopi: cannot start timeline writer: {e}");
            return Self::default();
        }
        Self { inner: Some(inner) }
    }

    /// Writer with explicit journal budgets (used by the cap tests).
    #[cfg(test)]
    fn for_tests(dir: impl Into<PathBuf>, caps: Caps) -> Self {
        Self::start_with(dir.into(), caps)
    }

    /// Whether this handle writes anything.
    pub fn active(&self) -> bool {
        self.inner.is_some()
    }

    /// Worker directory this handle appends to.
    pub fn dir(&self) -> Option<&Path> {
        self.inner.as_ref().map(|i| i.dir.as_path())
    }

    /// This writer's random process id. The supervisor passes it as
    /// `target_proc` when it references a child.
    pub fn proc_id(&self) -> Option<Id> {
        self.inner.as_ref().map(|i| i.proc)
    }

    /// Supervisor: start a dispatch, returning its id.
    pub fn begin_run(&self) -> Id {
        let dispatch = Id::random();
        if let Some(inner) = &self.inner {
            let mut line = inner.line(Kind::RunStart);
            line.dispatch = Some(dispatch);
            line.anchor_mono = anchor_now();
            inner.send(line);
        }
        dispatch
    }

    /// Supervisor: the dispatch reached a terminal state.
    pub fn end_run(&self, dispatch: Id, outcome: Outcome) {
        if let Some(inner) = &self.inner {
            let mut line = inner.line(Kind::RunEnd);
            line.dispatch = Some(dispatch);
            line.outcome = Some(outcome);
            inner.send(line);
        }
    }

    /// Supervisor: a child process started (queue → startup boundary).
    pub fn proc_start(&self, dispatch: Id, target: Id, attempt: u32, cont: u32) {
        if let Some(inner) = &self.inner {
            let mut line = inner.line(Kind::ProcStart);
            line.dispatch = Some(dispatch);
            line.target_proc = Some(target);
            line.attempt = Some(attempt);
            line.cont = Some(cont);
            line.anchor_mono = anchor_now();
            inner.send(line);
        }
    }

    /// Supervisor: a child process exited (`interrupted` when it was killed).
    pub fn proc_exit(&self, dispatch: Id, target: Id, outcome: Outcome, exit_code: Option<i32>) {
        if let Some(inner) = &self.inner {
            let mut line = inner.line(Kind::ProcExit);
            line.dispatch = Some(dispatch);
            line.target_proc = Some(target);
            line.outcome = Some(outcome);
            line.exit_code = exit_code;
            inner.send(line);
        }
    }

    /// Child: the loop is up. First record of every worker stream.
    ///
    /// Carries no `attempt`/`cont`: the child does not know them. They come
    /// only from the supervisor's `proc_start` (finding 3).
    pub fn boot(&self) {
        if let Some(inner) = &self.inner {
            let mut line = inner.line(Kind::Boot);
            line.anchor_mono = anchor_now();
            inner.send(line);
        }
    }

    pub(crate) fn step(&self, num: u8) {
        if let Some(inner) = &self.inner {
            let mut line = inner.line(Kind::Step);
            line.step = Some(num);
            inner.send(line);
        }
    }

    /// The request `(req, try)` succeeded. Clears the retry marker of that
    /// request immediately; no decay timer is involved (design §2.2 rule 3).
    pub fn recovered(&self, req: u32, try_: u32) {
        if let Some(inner) = &self.inner {
            let mut line = inner.line(Kind::Recovered);
            line.req = Some(req);
            line.try_ = Some(try_);
            inner.send(line);
        }
    }

    /// Begin a span; the guard ends it, or ends it as `cancelled` on drop.
    pub fn span(&self, phase: Phase, ids: Ids, tool: Option<ToolKind>) -> SpanGuard {
        let Some(inner) = &self.inner else {
            return SpanGuard::inactive();
        };
        let id = u32::try_from(inner.span_ids.fetch_add(1, Ordering::Relaxed)).unwrap_or(u32::MAX);
        let mut line = inner.line(Kind::Begin);
        ids.apply(&mut line);
        line.id = Some(id);
        line.ph = Some(phase);
        line.tool = tool;
        let start = line.mono;
        inner.send(line);
        SpanGuard {
            writer: self.clone(),
            id,
            phase,
            ids,
            tool,
            start_mono: start,
            last_progress: std::cell::Cell::new(start),
            ended: false,
            active: true,
        }
    }

    /// Write a span that is only known after the fact: `end + ph + from_mono`
    /// is a complete span by itself (design §1.2).
    pub fn complete(&self, phase: Phase, from_mono: u64, outcome: Outcome, fields: Fields) {
        let Some(inner) = &self.inner else { return };
        let mut line = inner.line(Kind::End);
        line.ph = Some(phase);
        line.from_mono = Some(from_mono);
        line.outcome = Some(outcome);
        fields.apply(&mut line);
        inner.send(line);
    }

    /// Write a span that both started and ended in the past
    /// (`from_mono..to_mono`), for a hook that measures one step of a longer
    /// block: supervisor merge and pre-merge verify run inside one blocking
    /// call that reports each duration only when it is over. Added as a
    /// minimal extension — [`TimelineWriter::complete`] always ends "now".
    pub fn complete_span(
        &self,
        phase: Phase,
        ids: Ids,
        from_mono: u64,
        to_mono: u64,
        outcome: Outcome,
        fields: Fields,
    ) {
        let Some(inner) = &self.inner else { return };
        let mut line = inner.line(Kind::End);
        ids.apply(&mut line);
        line.mono = to_mono.max(from_mono);
        line.ph = Some(phase);
        line.from_mono = Some(from_mono);
        line.outcome = Some(outcome);
        fields.apply(&mut line);
        inner.send(line);
    }

    /// Amend a live span's scope ids on a follow-up line (`id` + `ph` must
    /// match the open span; the reducer applies them and the live view keeps
    /// only the last value). Superseded by `SpanGuard::amend_ids`, which
    /// also updates the closing record.
    pub fn amend_ids(&self, id: u32, phase: Phase, ids: Ids) {
        let Some(inner) = &self.inner else { return };
        let mut line = inner.line(Kind::Begin);
        line.id = Some(id);
        line.ph = Some(phase);
        ids.apply(&mut line);
        inner.send(line);
    }

    /// One rate-limited mid-span sample (`progress` uses the same fields).
    pub fn progress(&self, guard: &SpanGuard, fields: Fields) -> bool {
        guard.progress_at(self, fields)
    }

    /// Next provider request id, `(proc, req)`.
    pub fn next_req(&self) -> u32 {
        self.inner.as_ref().map_or(0, |i| i.next(&i.reqs))
    }

    /// Next turn number inside this process.
    pub fn next_turn(&self) -> u32 {
        self.inner.as_ref().map_or(0, |i| i.next(&i.turns))
    }

    /// Next `execute_tool_calls` batch number.
    pub fn next_batch(&self) -> u32 {
        self.inner.as_ref().map_or(0, |i| i.next(&i.batches))
    }

    /// Next 1-based `tool_call` ordinal in this dispatch's transcript.
    pub fn next_call(&self) -> u32 {
        self.inner.as_ref().map_or(0, |i| i.next(&i.calls))
    }

    /// Continue the `call` ordinal after existing transcript entries (a child
    /// resuming an older transcript starts above them).
    pub fn set_call_base(&self, base: u32) {
        if let Some(inner) = &self.inner {
            inner.calls.fetch_max(u64::from(base), Ordering::Relaxed);
        }
    }

    /// Ask the writer thread to drain; waits at most one second. Returns
    /// whether the queue was drained (a `false` means the summary is partial).
    pub fn flush(&self) -> bool {
        self.flush_within(Duration::from_secs(1))
    }

    /// Ask the writer thread to drain without waiting for it (finding 22):
    /// for async contexts (a `Drop` on a tokio worker) that must not block
    /// a runtime thread behind the cross-process `.timeline.lock`. The
    /// writer appends after every burst anyway; this only nudges it.
    pub fn request_drain(&self) {
        if let Some(inner) = &self.inner {
            let (tx, _rx) = mpsc::channel();
            let _ = inner.tx.try_send(Msg::Flush(tx));
        }
    }

    /// [`Self::flush`] off the async runtime: the wait runs on the blocking
    /// pool, so a tokio worker is never parked for up to a second (finding 22).
    pub async fn flush_async(&self) -> bool {
        let writer = self.clone();
        tokio::task::spawn_blocking(move || writer.flush()).await.unwrap_or(false)
    }

    fn flush_within(&self, wait: Duration) -> bool {
        let Some(inner) = &self.inner else { return true };
        let (tx, rx) = mpsc::channel();
        if inner.tx.try_send(Msg::Flush(tx)).is_err() {
            return false;
        }
        rx.recv_timeout(wait).is_ok()
    }

    /// Cumulative number of failed enqueues/writes in this process.
    pub fn dropped(&self) -> u64 {
        self.inner.as_ref().map_or(0, |i| i.dropped.load(Ordering::Relaxed))
    }

    /// Cumulative number of lines the journal cap skipped on purpose. Kept
    /// apart from [`Self::dropped`]: a capped run lost nothing it promised.
    pub fn cap_rejected(&self) -> u64 {
        self.inner.as_ref().map_or(0, |i| i.cap_rejected.load(Ordering::Relaxed))
    }
}

/// RAII span handle from [`TimelineWriter::span`] / [`span`].
///
/// Ends the span exactly once: [`SpanGuard::end`], or `cancelled` when the
/// guard is dropped without ending (an early return, a cancelled future).
pub struct SpanGuard {
    writer: TimelineWriter,
    id: u32,
    phase: Phase,
    ids: Ids,
    tool: Option<ToolKind>,
    start_mono: u64,
    last_progress: std::cell::Cell<u64>,
    ended: bool,
    active: bool,
}

impl SpanGuard {
    /// A no-op guard for tests and for code that must hand back *something*
    /// without touching a writer (the job tools now only stash their `corr`
    /// and return one of these).
    pub fn inactive() -> Self {
        Self {
            writer: TimelineWriter::default(),
            id: 0,
            phase: Phase::Tool,
            ids: Ids::default(),
            tool: None,
            start_mono: 0,
            last_progress: std::cell::Cell::new(0),
            ended: true,
            active: false,
        }
    }

    /// Span key inside this process.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Phase this span was opened with.
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// Whether this guard writes anything (false outside a worker).
    pub fn active(&self) -> bool {
        self.active
    }

    /// Monotone start of the span (the writer's own clock).
    pub fn start_mono(&self) -> u64 {
        self.start_mono
    }

    /// A cloneable handle for reporting progress from another task that does
    /// not own this guard (the bash pipe reader, design §1.2 `out_bytes`).
    /// Minimal extension: the guard itself is neither `Sync` nor movable.
    pub fn handle(&self) -> ProgressHandle {
        ProgressHandle {
            writer: self.writer.clone(),
            id: self.id,
            phase: self.phase,
            ids: self.ids,
            tool: self.tool,
            start_mono: self.start_mono,
            last: Arc::new(AtomicU64::new(self.start_mono)),
            active: self.active,
        }
    }

    /// Amend a live span's scope ids: writes a fresh `begin` for the same
    /// `(id, ph)` carrying the merged ids (the reducer merges it into the
    /// open span, the live view keeps the existing entry) and updates the
    /// guard so the closing `end` carries them too. Minimal extension: the
    /// dispatch loop learns the job `corr` only after `job_start` returns
    /// (it is generated inside the `JobManager`), while its `Phase::Tool`
    /// span is already open — the loop amends `corr` onto that span instead
    /// of letting the job tools emit a second duplicate span (design §6.7).
    pub fn amend_ids(&mut self, ids: Ids) {
        if ids.job.is_some() {
            self.ids.job = ids.job;
        }
        if ids.corr.is_some() {
            self.ids.corr = ids.corr;
        }
        if !self.active {
            return;
        }
        let Some(inner) = &self.writer.inner else { return };
        let mut line = inner.line(Kind::Begin);
        line.id = Some(self.id);
        line.ph = Some(self.phase);
        self.ids.apply(&mut line);
        inner.send(line);
    }

    /// End the span with a terminal outcome and typed fields.
    pub fn end(mut self, outcome: Outcome, fields: Fields) {
        self.ended = true;
        if !self.active {
            return;
        }
        let Some(inner) = &self.writer.inner else { return };
        let mut line = inner.line(Kind::End);
        self.ids.apply(&mut line);
        line.id = Some(self.id);
        line.ph = Some(self.phase);
        line.tool = self.tool;
        line.outcome = Some(outcome);
        line.from_mono = Some(self.start_mono);
        fields.apply(&mut line);
        inner.send(line);
    }

    /// End the span as successful.
    pub fn ok(self) {
        self.end(Outcome::Ok, Fields::default());
    }

    /// End the span as failed.
    pub fn failed(self, fields: Fields) {
        self.end(Outcome::Error, fields);
    }

    /// Returns whether a sample was queued (false when rate-limited or
    /// inactive), so a caller can keep unreported progress for the next one.
    fn progress_at(&self, writer: &TimelineWriter, fields: Fields) -> bool {
        if !self.active {
            return false;
        }
        let now = mono_now();
        // At most one sample per span per 30 s (design §1.3, §7).
        if now.saturating_sub(self.last_progress.get()) < PROGRESS_INTERVAL_MS {
            return false;
        }
        self.last_progress.set(now);
        let Some(inner) = &writer.inner else { return false };
        let mut line = inner.line(Kind::Progress);
        self.ids.apply(&mut line);
        line.id = Some(self.id);
        line.ph = Some(self.phase);
        line.tool = self.tool;
        line.from_mono = Some(self.start_mono);
        fields.apply(&mut line);
        inner.send(line);
        true
    }
}

impl Drop for SpanGuard {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        self.ended = true;
        if !self.active {
            return;
        }
        let Some(inner) = &self.writer.inner else { return };
        let mut line = inner.line(Kind::End);
        self.ids.apply(&mut line);
        line.id = Some(self.id);
        line.ph = Some(self.phase);
        line.tool = self.tool;
        line.outcome = Some(Outcome::Cancelled);
        line.from_mono = Some(self.start_mono);
        inner.send(line);
    }
}

/// Cloneable identity of a live span, for a task that reports progress on a
/// span it does not own. Rate-limited exactly like [`progress`]: at most one
/// line per span per [`PROGRESS_INTERVAL_MS`], and the shared `last` stamp
/// means two handles of the same span still sample once.
#[derive(Clone, Debug)]
pub struct ProgressHandle {
    writer: TimelineWriter,
    id: u32,
    phase: Phase,
    ids: Ids,
    tool: Option<ToolKind>,
    start_mono: u64,
    last: Arc<AtomicU64>,
    active: bool,
}

impl ProgressHandle {
    /// Record one sample (dropped unless the interval has elapsed).
    pub fn progress(&self, fields: Fields) {
        if !self.active {
            return;
        }
        let now = mono_now();
        let last = self.last.load(Ordering::Relaxed);
        if now.saturating_sub(last) < PROGRESS_INTERVAL_MS {
            return;
        }
        if self
            .last
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let Some(inner) = &self.writer.inner else { return };
        let mut line = inner.line(Kind::Progress);
        self.ids.apply(&mut line);
        line.id = Some(self.id);
        line.ph = Some(self.phase);
        line.tool = self.tool;
        line.from_mono = Some(self.start_mono);
        fields.apply(&mut line);
        inner.send(line);
    }
}

tokio::task_local! {
    /// Span that command output growth belongs to, for tools executed inline
    /// in the same task (see [`scope_command`]).
    static COMMAND_SPAN: ProgressHandle;
}

/// Run `f` with `handle` bound as the span that command output growth
/// belongs to. Hooks: `run_one_tool`'s `tool` span (see
/// [`command_output`]).
pub async fn scope_command<F: std::future::Future>(handle: ProgressHandle, f: F) -> F::Output {
    COMMAND_SPAN.scope(handle, f).await
}

/// Report cumulative command output bytes for the bound [`scope_command`]
/// span. A no-op outside a worker or outside a bound tool call — the bash
/// pipe reader calls it once per read, and the rate limit keeps the cost to
/// one relaxed atomic load.
pub fn command_output(out_bytes: u64) {
    let _ = COMMAND_SPAN.try_with(|handle| {
        handle.progress(Fields { out_bytes: Some(out_bytes), ..Fields::default() });
    });
}

// ---- module-level producer API (no-ops outside a worker) ------------------

/// Begin a span on this process's writer. Outside a worker this returns an
/// inactive guard and allocates nothing.
///
/// Hook points: `run_turn` (`Phase::Turn`), the adapter's `HttpHeaders` child
/// span (`Phase::Headers`), the body reader (`Phase::Body`), `backoff`
/// (`Phase::RetryWait`), `run_one_tool` (`Phase::Tool`, `Phase::Exec`),
/// `maybe_compact` (`Phase::Compact`).
pub fn span(phase: Phase, ids: Ids) -> SpanGuard {
    TimelineWriter::global().span(phase, ids, None)
}

/// Begin a span with a tool class. Hook points: `run_one_tool`
/// (`Phase::Tool`), its `ToolExecute` inner span (`Phase::Exec`) and
/// `JobManager` (`Phase::Job`, design §6.7).
pub fn span_tool(phase: Phase, ids: Ids, tool: ToolKind) -> SpanGuard {
    TimelineWriter::global().span(phase, ids, Some(tool))
}

/// Write a span that is already over (`end + ph + from_mono`), for hooks that
/// only know the start afterwards: `WorkerClock::{start,stop}`
/// (`Phase::Queue`, `Phase::Startup`), supervisor merge/verify
/// (`Phase::Merge`, `Phase::Verify`) and `pause.ack`→resume (`Phase::Pause`).
pub fn complete(phase: Phase, from_mono: u64, outcome: Outcome, fields: Fields) {
    TimelineWriter::global().complete(phase, from_mono, outcome, fields);
}

/// Rate-limited mid-span sample (≤1 per 30 s per span).
///
/// Hook points: `sse::observed_bytes` (`bytes`), `BashOutput`
/// (`out_bytes`) and a job's output growth.
pub fn progress(guard: &SpanGuard, fields: Fields) -> bool {
    guard.progress_at(&TimelineWriter::global(), fields)
}

/// The request `(req, try)` succeeded: clear its retry marker now.
///
/// Hook point: the adapter, when a retried request finally completed — not on
/// HTTP 2xx (design §2.2 rule 3).
pub fn recovered(req: u32, try_: u32) {
    TimelineWriter::global().recovered(req, try_);
}

/// First record of this worker process. Hook point: worker startup, after the
/// prompts are built and before the first provider request.
pub fn boot() {
    TimelineWriter::global().boot();
}

/// Provider request ids: `req` is allocated once per logical request, `try_`
/// counts its physical attempts from 0 (design §1.2).
///
/// Hook point: the adapter request loop in `provider::{anthropic,openai}` —
/// allocate once per `ProviderRequest`, then use [`RequestIds::ids`] for each
/// attempt and [`RequestIds::retry`] before the next try. Pair the retry with
/// [`recovered`] once the request finally succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestIds {
    /// `(proc, req)` key of this request.
    pub req: u32,
    /// Physical attempt, from 0.
    pub try_: u32,
}

impl RequestIds {
    /// Allocate a new request on this process's writer (`req` is 0 outside a
    /// worker, where every hook is a no-op anyway).
    pub fn next() -> Self {
        Self { req: next_req(), try_: 0 }
    }

    /// Scope ids for the current attempt: `(req, try_)`.
    pub fn ids(&self) -> Ids {
        Ids::new().with_request(self.req, self.try_)
    }

    /// Scope ids for the current attempt plus `extra` (turn, batch, …).
    pub fn with(&self, extra: Ids) -> Ids {
        Ids { req: Some(self.req), try_: Some(self.try_), ..extra }
    }

    /// Move to the next physical attempt of the same request.
    pub fn retry(&mut self) -> Ids {
        self.try_ = self.try_.saturating_add(1);
        self.ids()
    }
}

/// `req` of the last provider request that completed successfully in this
/// process (`0` = none since the last [`take_completed_request`]). A worker
/// runs one provider request at a time, so the loop can clear it before a
/// round and read it after: the value then names the request whose response
/// carried that round's tool calls. Never guessed from timing.
static COMPLETED_REQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Hook point: the adapter, when a logical request completed (next to the
/// `request` span's `ok`). A no-op for `req == 0` (outside a worker).
pub fn request_completed(req: u32) {
    if req != 0 {
        COMPLETED_REQ.store(req, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Read and clear the last completed request (`None` when none completed
/// since the previous call).
pub fn take_completed_request() -> Option<u32> {
    let req = COMPLETED_REQ.swap(0, std::sync::atomic::Ordering::Relaxed);
    (req != 0).then_some(req)
}

/// Next provider request id for this process (`0` outside a worker).
pub fn next_req() -> u32 {
    TimelineWriter::global().next_req()
}

/// Next turn number for this process (`0` outside a worker).
pub fn next_turn() -> u32 {
    TimelineWriter::global().next_turn()
}

/// Next tool batch number for this process (`0` outside a worker).
pub fn next_batch() -> u32 {
    TimelineWriter::global().next_batch()
}

/// Next `tool_call` ordinal for this process (`0` outside a worker).
pub fn next_call() -> u32 {
    TimelineWriter::global().next_call()
}

/// Continue the `call` ordinal above an existing transcript's entries.
pub fn set_call_base(base: u32) {
    TimelineWriter::global().set_call_base(base);
}

// ---- writer thread -------------------------------------------------------

#[derive(Default)]
struct LiveTrack {
    ended: bool,
    spans: BTreeMap<u32, LiveSpan>,
    counters: LiveCounters,
    dispatch: Option<Id>,
    attempt: Option<u32>,
    cont: Option<u32>,
}

fn writer_loop(inner: Arc<Inner>, rx: mpsc::Receiver<Msg>) {
    let path = inner.dir.join(FILE);
    seal_torn_tail(&path);
    let mut len = file_len(&path);
    let caps = inner.caps;
    let mut soft = len >= caps.soft;
    let mut cap_sent = false;
    let mut track = LiveTrack::default();
    let mut last_live = Instant::now() - LIVE_INTERVAL - HEARTBEAT;
    let mut dirty = false;
    let mut last_msg = Instant::now();
    loop {
        let idle = if track.spans.is_empty() {
            Duration::from_millis(1000)
        } else {
            Duration::from_millis(250)
        };
        let first = match rx.recv_timeout(idle) {
            Ok(msg) => {
                last_msg = Instant::now();
                Some(msg)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let quiet = last_msg.elapsed();
                if (quiet >= EVICT_AFTER_END && track.ended || quiet >= EVICT_IDLE) && evict_if_unused(&inner) {
                    // No producer is left: whatever is still queued is
                    // written by the drain below, then the thread ends.
                    let mut out = Vec::new();
                    while let Ok(msg) = rx.try_recv() {
                        take_msg(&inner, msg, &mut out, &mut len, &mut soft, &mut cap_sent, &mut track, &mut dirty);
                    }
                    let _ = append(&inner, &path, &out);
                    break;
                }
                None
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // Drain whatever the producers already queued, then stop.
                let mut out = Vec::new();
                while let Ok(msg) = rx.try_recv() {
                    take_msg(&inner, msg, &mut out, &mut len, &mut soft, &mut cap_sent, &mut track, &mut dirty);
                }
                let _ = append(&inner, &path, &out);
                break;
            }
        };
        let mut out: Vec<String> = Vec::new();
        if let Some(msg) = first {
            take_msg(&inner, msg, &mut out, &mut len, &mut soft, &mut cap_sent, &mut track, &mut dirty);
        }
        // Coalesce a burst into one append and one lock acquisition.
        for _ in 0..256 {
            match rx.try_recv() {
                Ok(msg) => take_msg(&inner, msg, &mut out, &mut len, &mut soft, &mut cap_sent, &mut track, &mut dirty),
                Err(_) => break,
            }
        }
        if !out.is_empty() {
            len = append(&inner, &path, &out).unwrap_or(len);
        }
        // A dirty snapshot is published at most once per LIVE_INTERVAL
        // (design §1.3, finding 13): a trickle of lines would otherwise cost
        // one atomic file replace per burst. `dirty` stays set, so the
        // change still lands on a later pass.
        let since = last_live.elapsed();
        if (dirty && since >= LIVE_INTERVAL) || since >= HEARTBEAT {
            publish_live(&inner, &track, dirty);
            dirty = false;
            last_live = Instant::now();
        }
    }
    publish_live(&inner, &track, true);
}

#[allow(clippy::too_many_arguments)]
fn take_msg(
    inner: &Arc<Inner>,
    msg: Msg,
    out: &mut Vec<String>,
    len: &mut u64,
    soft: &mut bool,
    cap_sent: &mut bool,
    track: &mut LiveTrack,
    dirty: &mut bool,
) {
    match msg {
        Msg::Flush(ack) => {
            if !out.is_empty() {
                if let Ok(written) = append(inner, &inner.dir.join(FILE), out) {
                    *len = written;
                }
                out.clear();
            }
            let _ = ack.send(());
        }
        Msg::Line(line) => {
            track.observe(&line);
            *dirty = true;
            if !admit(*len, *soft, *cap_sent, &line, &inner.caps) {
                // A deliberate cap skip, not a queue/disk loss (finding 9).
                inner.cap_rejected.fetch_add(1, Ordering::Relaxed);
                return;
            }
            if *len >= inner.caps.soft {
                *soft = true;
            }
            if line.k == Kind::CapReached {
                *cap_sent = true;
            }
            let mut line = *line;
            let dropped = inner.dropped.load(Ordering::Relaxed);
            if dropped > 0 {
                line.dropped = Some(dropped);
            }
            match serde_json::to_string(&line) {
                Ok(text) if text.len() <= MAX_LINE => {
                    *len += text.len() as u64 + 1;
                    out.push(text);
                }
                Ok(_) => {
                    inner.dropped.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {
                    inner.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
            // Crossing the budget stops detail recording with one marker line.
            if !*cap_sent && *len >= inner.caps.soft {
                if let Some(marker) = cap_marker(inner) {
                    if let Ok(text) = serde_json::to_string(&marker) {
                        *len += text.len() as u64 + 1;
                        *cap_sent = true;
                        out.push(text);
                    }
                }
            }
        }
    }
}

/// Cap policy (design §1.4): past the soft threshold `progress` samples and
/// low-priority `begin` lines stop; terminal and important records survive
/// until the hard budget, which is never crossed. Written lines are never
/// rotated or deleted.
fn admit(len: u64, soft: bool, cap_sent: bool, line: &TimelineLine, caps: &Caps) -> bool {
    if line.k == Kind::CapReached {
        return !cap_sent && len < caps.hard;
    }
    if len >= caps.hard {
        // Absolute budget: the journal never grows past this.
        return false;
    }
    if len >= caps.hard.saturating_sub(caps.reserve) {
        // The reserve exists for the terminal records (design §1.4). Process
        // and run boundaries carry no `ph`, so only a span `end` is filtered
        // by phase importance.
        return match line.k {
            Kind::RunEnd | Kind::ProcExit | Kind::Recovered | Kind::Step => true,
            Kind::End => line.ph.is_some_and(Phase::important),
            _ => false,
        };
    }
    if soft || len >= caps.soft {
        return match line.k {
            Kind::Progress => false,
            Kind::Begin => line.ph.is_some_and(Phase::important),
            _ => true,
        };
    }
    true
}

fn cap_marker(inner: &Inner) -> Option<TimelineLine> {
    let mut line = inner.line(Kind::CapReached);
    line.dropped = Some(inner.dropped.load(Ordering::Relaxed));
    Some(line)
}

/// Append whole lines under the sidecar lock. Returns the new file length.
fn append(inner: &Arc<Inner>, path: &Path, lines: &[String]) -> io::Result<u64> {
    if lines.is_empty() {
        return Ok(file_len(path));
    }
    let lock = OpenOptions::new().create(true).write(true).truncate(false).open(inner.dir.join(LOCK))?;
    lock.lock()?;
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let mut written = 0u64;
    for line in lines {
        // Line and newline in one write: with O_APPEND a single write lands
        // contiguously, so even a writer that lost the lock cannot split a
        // record from its terminator (finding 28).
        let mut record = Vec::with_capacity(line.len() + 1);
        record.extend_from_slice(line.as_bytes());
        record.push(b'\n');
        if let Err(e) = file.write_all(&record) {
            inner.dropped.fetch_add(1, Ordering::Relaxed);
            crate::note!("nanopi: cannot append timeline: {e}");
            break;
        }
        written += line.len() as u64 + 1;
    }
    let _ = file.flush();
    let len = file.metadata().map(|m| m.len()).unwrap_or(written);
    // Dropping `lock` releases the advisory lock.
    Ok(len)
}

/// A crash can leave a half line; closing it keeps the next append from being
/// swallowed into a broken record (design §1.4).
///
/// Runs under the sidecar `.timeline.lock` (finding 11): the other process
/// appends only while holding it, so the last byte cannot change between
/// the check and the write. The newline goes through `O_APPEND`, so it
/// lands at the true end even if the length moved before the lock.
fn seal_torn_tail(path: &Path) {
    let Some(dir) = path.parent() else { return };
    let Ok(lock) = OpenOptions::new().create(true).write(true).truncate(false).open(dir.join(LOCK)) else { return };
    if lock.lock().is_err() {
        return;
    }
    let Ok(mut file) = OpenOptions::new().read(true).append(true).open(path) else { return };
    let Ok(meta) = file.metadata() else { return };
    if meta.len() == 0 {
        return;
    }
    let mut last = [0u8; 1];
    if file.seek(SeekFrom::End(-1)).and_then(|_| file.read_exact(&mut last)).is_ok() && last[0] != b'\n' {
        let _ = file.write_all(b"\n");
    }
    // Dropping `lock` releases the advisory lock.
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn publish_live(inner: &Arc<Inner>, track: &LiveTrack, _changed: bool) {
    if !inner.live {
        return;
    }
    if track.ended {
        // The dispatch reached a terminal state: the snapshot must not keep
        // breathing for a process that is gone.
        return;
    }
    let mut active: Vec<LiveSpan> = track.spans.values().cloned().collect();
    // Keep the request/pause spans and the longest tools (design §1.3).
    active.sort_by(|a, b| {
        let rank = |s: &LiveSpan| match s.ph {
            Phase::Pause | Phase::RetryWait => 0u8,
            Phase::Request | Phase::Headers | Phase::Body => 1,
            Phase::Tool | Phase::Job => 2,
            _ => 3,
        };
        rank(a).cmp(&rank(b)).then(b.ms.cmp(&a.ms))
    });
    active.truncate(LIVE_SPANS);
    let mut snapshot = LiveSnapshot {
        v: VERSION,
        proc: inner.proc,
        seq: inner.seq.load(Ordering::Relaxed),
        at: at_now(),
        mono: mono_now(),
        dispatch: track.dispatch,
        attempt: track.attempt,
        cont: track.cont,
        active,
        counters: track.counters,
    };
    // 4 KiB budget: drop the least important spans until it fits.
    loop {
        let Ok(body) = serde_json::to_string(&snapshot) else { return };
        if body.len() <= LIVE_BYTES {
            let _ = crate::migration::publish(&inner.dir.join(LIVE_FILE), &body, true);
            inner.live_writes.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if snapshot.active.pop().is_none() {
            return;
        }
    }
}

impl LiveTrack {
    fn observe(&mut self, line: &TimelineLine) {
        if let Some(dispatch) = line.dispatch {
            self.dispatch = Some(dispatch);
        }
        if line.attempt.is_some() {
            self.attempt = line.attempt;
        }
        if line.cont.is_some() {
            self.cont = line.cont;
        }
        match line.k {
            Kind::Begin => {
                if let (Some(id), Some(ph)) = (line.id, line.ph) {
                    // A re-`begin` for a live span id is an id amend (see
                    // `TimelineWriter::amend_ids`): merge into the existing
                    // entry instead of resetting it — an amend line carries
                    // no `tool` label and must not clear one.
                    use std::collections::btree_map::Entry;
                    if let Entry::Vacant(e) = self.spans.entry(id) {
                        let at = line.mono;
                        e.insert(LiveSpan {
                            id,
                            ph,
                            tool: line.tool,
                            req: line.req,
                            try_: line.try_,
                            since_ms: at,
                            ms: 0,
                            out_bytes: line.out_bytes,
                            quiet_ms: line.quiet_ms,
                            wait_ms: line.wait_ms,
                        });
                        match ph {
                            Phase::Job => self.counters.jobs += 1,
                            Phase::Tool => self.counters.tools += 1,
                            Phase::RetryWait => self.counters.retries += 1,
                            Phase::Request => self.counters.requests += 1,
                            Phase::Turn => self.counters.turns += 1,
                            _ => {}
                        }
                    }
                }
            }
            Kind::RunEnd => self.ended = true,
            Kind::End | Kind::Recovered => {
                if let Some(id) = line.id {
                    self.spans.remove(&id);
                }
            }
            Kind::Progress => {
                if let Some(id) = line.id {
                    if let Some(span) = self.spans.get_mut(&id) {
                        span.out_bytes = line.out_bytes.or(span.out_bytes);
                        span.quiet_ms = line.quiet_ms.or(span.quiet_ms);
                        span.ms = line.mono.saturating_sub(span.since_ms);
                    }
                }
            }
            _ => {}
        }
        self.counters.dropped = line.dropped.unwrap_or(self.counters.dropped);
        let now = line.mono;
        for span in self.spans.values_mut() {
            span.ms = now.saturating_sub(span.since_ms);
        }
    }
}

/// `timeline.live` payload (design §1.3). Not a history: it is replaced at
/// most once a second and disappears with the archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveSnapshot {
    pub v: u8,
    pub proc: Id,
    pub seq: u64,
    pub at: u64,
    pub mono: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cont: Option<u32>,
    #[serde(default)]
    pub active: Vec<LiveSpan>,
    #[serde(default)]
    pub counters: LiveCounters,
}

/// One active span in the live snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LiveSpan {
    pub id: u32,
    pub ph: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<ToolKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub req: Option<u32>,
    #[serde(default, rename = "try", skip_serializing_if = "Option::is_none")]
    pub try_: Option<u32>,
    /// Monotone start of the span (projected onto the supervisor axis when it
    /// was derived from the journal).
    pub since_ms: u64,
    /// Age at the time of the snapshot.
    pub ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
}

/// Counters carried by the live snapshot.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LiveCounters {
    #[serde(default)]
    pub turns: u32,
    #[serde(default)]
    pub requests: u32,
    #[serde(default)]
    pub retries: u32,
    #[serde(default)]
    pub tools: u32,
    #[serde(default)]
    pub jobs: u32,
    #[serde(default)]
    pub dropped: u64,
}

// ---------------------------------------------------------------------------
// Reader
// ---------------------------------------------------------------------------

/// Source identity and position in the journal: the file identity (device and
/// inode, hashed), its length and the last `seq` processed. Stored next to the
/// summary cache so a stale cache is provably stale.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStamp {
    /// Hashed device+inode of `timeline.jsonl`; changes when the file is replaced.
    #[serde(default)]
    pub ident: u64,
    #[serde(default)]
    pub file_len: u64,
    #[serde(default)]
    pub last_seq: u64,
}

/// Stable identity of one journal file (device and inode on Unix).
fn ident_of(meta: &fs::Metadata) -> u64 {
    let (device, inode) = file_identity(meta);
    // FNV-1a over the pair: stable, and a replacement file changes it.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in device.to_le_bytes().into_iter().chain(inode.to_le_bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Result of one incremental read.
#[derive(Debug, Default)]
pub struct Poll {
    /// Complete lines, in file order.
    pub lines: Vec<TimelineLine>,
    /// The file was replaced or truncated: the cache was cleared and the read
    /// restarted from the beginning.
    pub reset: bool,
    /// Lines skipped in this poll (bad JSON or unknown version).
    pub skipped: u64,
}

/// Incremental reader with a saved offset (design §1.4).
///
/// Reads only new bytes, returns only newline-terminated records (a half
/// line stays on disk for the next poll), skips bad lines and unknown schema
/// versions, and restarts from byte 0 when the file is truncated or replaced.
pub struct TimelineReader {
    path: PathBuf,
    identity: Option<(u64, u64)>,
    offset: u64,
    stamp: SourceStamp,
    skipped: u64,
    unknown_version: u64,
}

/// Bytes read per poll; the rest arrives on the next poll.
const READ_CHUNK: u64 = 1 << 20;

impl TimelineReader {
    /// Reader for a worker directory's journal.
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join(FILE),
            identity: None,
            offset: 0,
            stamp: SourceStamp::default(),
            skipped: 0,
            unknown_version: 0,
        }
    }

    /// Current position after the last poll.
    pub fn stamp(&self) -> SourceStamp {
        self.stamp
    }

    /// Total skipped lines since construction.
    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    /// Skipped lines that carried a schema version this reader does not know.
    pub fn unknown_version(&self) -> u64 {
        self.unknown_version
    }

    /// Read what has been appended since the previous poll.
    pub fn poll(&mut self) -> Poll {
        let mut poll = Poll::default();
        let Ok(meta) = fs::metadata(&self.path) else {
            // A missing file is not an error: nothing has been written yet.
            return poll;
        };
        let identity = file_identity(&meta);
        if self.identity.is_some_and(|known| known != identity) || meta.len() < self.offset {
            self.offset = 0;
            self.stamp = SourceStamp::default();
            poll.reset = true;
        }
        self.identity = Some(identity);
        self.stamp.ident = ident_of(&meta);
        if meta.len() <= self.offset {
            self.stamp.file_len = meta.len();
            return poll;
        }
        let Ok(mut file) = File::open(&self.path) else { return poll };
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return poll;
        }
        let mut buf = Vec::new();
        if file.take(READ_CHUNK).read_to_end(&mut buf).is_err() {
            return poll;
        }
        let Some(end) = buf.iter().rposition(|b| *b == b'\n') else {
            // Only a half line so far: leave it for the next poll.
            self.stamp.file_len = meta.len();
            return poll;
        };
        for raw in buf[..end].split(|b| *b == b'\n') {
            if raw.is_empty() {
                continue;
            }
            match serde_json::from_slice::<TimelineLine>(raw) {
                Ok(line) if line.v == VERSION => {
                    self.stamp.last_seq = self.stamp.last_seq.max(line.seq);
                    poll.lines.push(line);
                }
                Ok(_) => {
                    self.skipped += 1;
                    self.unknown_version += 1;
                    poll.skipped += 1;
                }
                Err(_) => {
                    self.skipped += 1;
                    poll.skipped += 1;
                }
            }
        }
        self.offset += (end + 1) as u64;
        self.stamp.file_len = meta.len();
        poll
    }

    /// Read from the beginning in one call (fresh reader, nothing cached).
    pub fn read_all(dir: &Path) -> Poll {
        let mut reader = Self::new(dir);
        let mut poll = reader.poll();
        // A journal larger than one chunk is read in bounded steps.
        while reader.offset < reader.stamp.file_len {
            let next = reader.poll();
            if next.lines.is_empty() && next.skipped == 0 {
                break;
            }
            poll.lines.extend(next.lines);
            poll.skipped += next.skipped;
        }
        poll
    }
}

fn file_identity(meta: &fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        (0, meta.len())
    }
}

/// Every parseable line of a worker directory, in file order.
pub fn read_lines(dir: &Path) -> Vec<TimelineLine> {
    TimelineReader::read_all(dir).lines
}

// ---------------------------------------------------------------------------
// Reducer types (design §1.3, §5.1)
// ---------------------------------------------------------------------------

/// How much of the timeline could be reconciled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataQuality {
    /// Every line closed, the run ended, nothing was dropped.
    Complete,
    /// Gaps, drops, unclosed spans or a missing `run_end`.
    Partial,
    /// No v1 journal: only `worker-timings.json` / `events.jsonl` existed.
    Legacy,
}

/// Closed set of unknown-time reasons (design §1.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownReason {
    /// Between a process exit and the next process start.
    BetweenProcs,
    /// After a process that died without closing its spans.
    CrashGap,
    /// Records were lost (writer queue or disk).
    Dropped,
    /// Wall clock and monotone clock disagree; the window is unusable.
    ClockJump,
    /// Nothing was recorded at all.
    NoData,
}

/// Non-overlapping wall clock per phase. `local_ms` is "child alive, no leaf
/// span"; `unknown` is reported separately in [`TimelineSummary`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WallMs {
    #[serde(default)]
    pub tool_ms: u64,
    #[serde(default)]
    pub body_ms: u64,
    #[serde(default)]
    pub headers_ms: u64,
    #[serde(default)]
    pub retry_wait_ms: u64,
    #[serde(default)]
    pub pause_ms: u64,
    #[serde(default)]
    pub compact_ms: u64,
    #[serde(default)]
    pub queue_ms: u64,
    #[serde(default)]
    pub local_ms: u64,
    #[serde(default)]
    pub startup_ms: u64,
    #[serde(default)]
    pub merge_ms: u64,
    #[serde(default)]
    pub verify_ms: u64,
}

impl WallMs {
    fn add(&mut self, phase: Phase, ms: u64) {
        let slot = match phase {
            Phase::Tool => &mut self.tool_ms,
            Phase::Body => &mut self.body_ms,
            Phase::Headers => &mut self.headers_ms,
            Phase::RetryWait => &mut self.retry_wait_ms,
            Phase::Pause => &mut self.pause_ms,
            Phase::Compact => &mut self.compact_ms,
            Phase::Queue => &mut self.queue_ms,
            Phase::Startup => &mut self.startup_ms,
            Phase::Merge => &mut self.merge_ms,
            Phase::Verify => &mut self.verify_ms,
            // Containers, `exec` and the job lane never reach the sweep.
            Phase::Turn | Phase::Request | Phase::Proc | Phase::Exec | Phase::Job => return,
        };
        *slot = slot.saturating_add(ms);
    }

    /// Sum of every allocated bucket, `local` included.
    pub fn total_ms(&self) -> u64 {
        self.tool_ms
            + self.body_ms
            + self.headers_ms
            + self.retry_wait_ms
            + self.pause_ms
            + self.compact_ms
            + self.queue_ms
            + self.local_ms
            + self.startup_ms
            + self.merge_ms
            + self.verify_ms
    }
}

/// One unknown bucket, largest first in [`TimelineSummary::unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownMs {
    pub reason: UnknownReason,
    pub ms: u64,
}

/// Counting summary of the dispatch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    #[serde(default)]
    pub procs: u32,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub continuations: u32,
    #[serde(default)]
    pub turns: u32,
    #[serde(default)]
    pub requests: u32,
    #[serde(default)]
    pub retries: u32,
    #[serde(default)]
    pub tools: u32,
    #[serde(default)]
    pub jobs: u32,
    #[serde(default)]
    pub failed_tries: u32,
    #[serde(default)]
    pub clock_jumps: u32,
    #[serde(default)]
    pub dropped: u64,
    #[serde(default)]
    pub lines: u64,
}

/// Request totals; failed tries are listed separately from successful ones
/// (design §5.1 step 6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestTotals {
    #[serde(default)]
    pub headers_ok_ms: u64,
    #[serde(default)]
    pub headers_failed_ms: u64,
    #[serde(default)]
    pub body_ms: u64,
    #[serde(default)]
    pub wait_ms: u64,
}

/// A physical attempt that did not succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedTry {
    pub req: u32,
    #[serde(default, rename = "try")]
    pub try_: u32,
    #[serde(default)]
    pub headers_ms: u64,
    #[serde(default)]
    pub body_ms: u64,
    #[serde(default)]
    pub wait_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
}

/// Per-tool totals. `union_ms` is the wall time that tool class actually
/// covered; `cumulative_ms` is the sum of its spans (parallel overlap added
/// twice, so it is labelled as cumulative in the UI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolGroup {
    pub tool: ToolKind,
    pub spans: u32,
    pub union_ms: u64,
    pub cumulative_ms: u64,
}

/// One parallel batch; wall time is attributed to the last tool that ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchSummary {
    pub batch: u32,
    pub spans: u32,
    pub wall_ms: u64,
    pub cumulative_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub critical_id: Option<u32>,
    #[serde(default)]
    pub critical_ms: u64,
}

/// Tool accounting for the dispatch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolTotals {
    #[serde(default)]
    pub wall_ms: u64,
    #[serde(default)]
    pub cumulative_ms: u64,
    #[serde(default)]
    pub overlap_ms: u64,
    #[serde(default)]
    pub groups: Vec<ToolGroup>,
    #[serde(default)]
    pub batches: Vec<BatchSummary>,
}

/// Background job lane: never part of the agent's wall clock (design §5.1
/// step 7). `job_wait` time already shows up as a `tool` span with the same
/// `corr`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobLane {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corr: Option<Id>,
    pub spans: u32,
    pub from_ms: u64,
    pub to_ms: u64,
    pub ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_bytes: Option<u64>,
    #[serde(default)]
    pub closed: bool,
}

/// One of the ten longest spans, with the identity needed for drill-down.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopSpan {
    pub id: u32,
    pub ph: Phase,
    pub proc: Id,
    pub ms: u64,
    pub from_ms: u64,
    pub to_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<ToolKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub req: Option<u32>,
    #[serde(default, rename = "try", skip_serializing_if = "Option::is_none")]
    pub try_: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_bytes: Option<u64>,
    /// False when the span had no `end` and was closed at a process boundary.
    #[serde(default)]
    pub closed: bool,
}

/// Legacy totals from `worker-timings.json` / `worktree-timings.json`; each
/// keeps its original meaning and no total is invented (design §1.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyTotals {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub premerge_verify_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub postbatch_verify_ms: Option<u64>,
}

/// Reconciled view of one dispatch (design §5.1).
///
/// Invariant: `wall.total_ms() + unknown_ms == elapsed_ms`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TimelineSummary {
    pub v: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<Id>,
    pub elapsed_ms: u64,
    /// Trustworthy cut: equals `elapsed_ms` unless the run never ended.
    pub coverage_ms: u64,
    pub data_quality: DataQuality,
    pub wall: WallMs,
    pub unknown_ms: u64,
    #[serde(default)]
    pub unknown: Vec<UnknownMs>,
    #[serde(default)]
    pub counts: Counts,
    #[serde(default)]
    pub requests: RequestTotals,
    #[serde(default)]
    pub failed_tries: Vec<FailedTry>,
    #[serde(default)]
    pub tools: ToolTotals,
    #[serde(default)]
    pub jobs: Vec<JobLane>,
    #[serde(default)]
    pub top: Vec<TopSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy: Option<LegacyTotals>,
}

impl Default for DataQuality {
    fn default() -> Self {
        Self::Partial
    }
}

impl TimelineSummary {
    /// Whether `wall + unknown == elapsed`.
    pub fn reconciled(&self) -> bool {
        self.wall.total_ms() + self.unknown_ms == self.elapsed_ms
    }

    /// Share of the elapsed time that could not be attributed, in percent.
    pub fn unknown_pct(&self) -> Option<f64> {
        if self.elapsed_ms == 0 {
            return None;
        }
        #[allow(clippy::cast_precision_loss)]
        let pct = (self.unknown_ms as f64) * 100.0 / (self.elapsed_ms as f64);
        Some(pct)
    }
}

// ---------------------------------------------------------------------------
// Projection: one monotone axis for all processes of a dispatch (design §1.3)
// ---------------------------------------------------------------------------

/// Per-process clock correction onto the supervisor's monotone axis.
#[derive(Default)]
struct Axes {
    shift: HashMap<Id, i64>,
    /// Processes whose shift comes from a real reference (an `anchor_mono`
    /// or the supervisor's `proc_start`); the others keep their own axis.
    placed: HashSet<Id>,
    /// Processes whose wall clock and monotone clock disagree by ≥1 s.
    conflicted: HashSet<Id>,
}

/// How far an `anchor_mono` placement may disagree with the wall-clock
/// estimate before it is distrusted (another boot, a reset clock).
const ANCHOR_TOLERANCE_MS: i64 = 60 * 60_000;

fn as_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn project(axes: &Axes, proc: Id, mono: u64) -> i64 {
    as_i64(mono) + axes.shift.get(&proc).copied().unwrap_or(0)
}

fn axes(lines: &[TimelineLine]) -> Axes {
    let mut references: HashMap<Id, (u64, u64)> = HashMap::new();
    for line in lines {
        if line.k == Kind::ProcStart {
            if let Some(target) = line.target_proc {
                references.entry(target).or_insert((line.mono, line.at));
            }
        }
    }
    let mut groups: HashMap<Id, Vec<&TimelineLine>> = HashMap::new();
    for line in lines {
        groups.entry(line.proc).or_default().push(line);
    }
    // The axis is the supervisor's own `mono` (callers compare with its
    // `mono_now()`), so a shared `anchor_mono` is used *relative* to the
    // supervisor's: `(anchor_p - mono_p) - (anchor_sup - mono_sup)`. The
    // supervisor itself keeps shift 0. Without an anchored supervisor (or
    // off Linux) the wall-clock fallback below applies.
    let anchor_offset = |group: &[&TimelineLine]| {
        group.iter().find_map(|l| l.anchor_mono.map(|a| (as_i64(a) - as_i64(l.mono), as_i64(l.at) - as_i64(l.mono))))
    };
    let sup_offset = lines
        .iter()
        .filter(|l| l.k == Kind::RunStart && l.anchor_mono.is_some())
        .last()
        .and_then(|l| groups.get(&l.proc).map(|g| (l.proc, g)))
        .and_then(|(proc, g)| {
            let mut g = g.clone();
            g.sort_by_key(|l| l.seq);
            anchor_offset(&g).map(|o| (proc, o))
        });
    let mut out = Axes::default();
    for (proc, mut group) in groups {
        group.sort_by_key(|l| l.seq);
        // Sanity check against the wall clock: a process from another boot
        // (the shared clock restarted) disagrees wildly and is not anchored.
        let anchored = sup_offset
            .filter(|(sup, _)| *sup != proc)
            .and_then(|(_, (sup, sup_wall))| {
                let (own, own_wall) = anchor_offset(&group)?;
                let shift = own - sup;
                ((shift - (own_wall - sup_wall)).abs() <= ANCHOR_TOLERANCE_MS).then_some(shift)
            });
        let shift = if let Some(shift) = anchored {
            out.placed.insert(proc);
            shift
        } else if let Some((start_mono, start_at)) = references.get(&proc) {
            out.placed.insert(proc);
            // A child's monotone zero sits at wall time `at - mono`; place it
            // between the supervisor's `proc_start` sample and that wall time.
            match group.iter().find(|l| l.k == Kind::Boot).or_else(|| group.first()) {
                Some(first) => {
                    let zero_wall = as_i64(first.at) - as_i64(first.mono);
                    as_i64(*start_mono) + zero_wall - as_i64(*start_at)
                }
                None => 0,
            }
        } else {
            0
        };
        out.shift.insert(proc, shift);
        for pair in group.windows(2) {
            let d_at = as_i64(pair[1].at) - as_i64(pair[0].at);
            let d_mono = as_i64(pair[1].mono) - as_i64(pair[0].mono);
            // Wall clock standing still or going backwards while the monotone
            // clock advances: this window cannot be placed on the axis.
            if d_mono > 0 && d_at + 1000 < d_mono {
                out.conflicted.insert(proc);
            }
            if d_at < -1000 {
                out.conflicted.insert(proc);
            }
        }
    }
    out
}

/// The reducer's projection onto the supervisor's monotone axis, for callers
/// outside this module that must compare a line (or a live snapshot) with
/// the supervisor's `mono_now()` (findings 3 and 4: never subtract across
/// clock axes).
pub struct Projection {
    axes: Axes,
    supervisors: HashSet<Id>,
}

impl Projection {
    pub fn new(lines: &[TimelineLine]) -> Self {
        let supervisors = lines.iter().filter(|l| l.k == Kind::RunStart).map(|l| l.proc).collect();
        Self { axes: axes(lines), supervisors }
    }

    /// `mono` of `proc` on the supervisor axis, or `None` when that process
    /// has no reference that places it there.
    pub fn mono(&self, proc: Id, mono: u64) -> Option<i64> {
        (self.supervisors.contains(&proc) || self.axes.placed.contains(&proc)).then(|| project(&self.axes, proc, mono))
    }

    /// Whether `proc`'s wall and monotone clocks disagree (a clock jump).
    pub fn clock_jump(&self, proc: Id) -> bool {
        self.axes.conflicted.contains(&proc)
    }
}

/// One line with its projected monotone timestamp.
struct Rec<'a> {
    line: &'a TimelineLine,
    mono: i64,
}

fn recs<'a>(lines: &'a [TimelineLine], axes: &Axes) -> Vec<Rec<'a>> {
    let mut out: Vec<Rec<'_>> = lines
        .iter()
        .map(|line| Rec { line, mono: project(axes, line.proc, line.mono) })
        .collect();
    out.sort_by(|a, b| a.mono.cmp(&b.mono).then(a.line.seq.cmp(&b.line.seq)));
    out
}

/// The newest dispatch and the `proc → dispatch` table derived from
/// `run_start` / `proc_start`. A journal without any dispatch marker (a
/// worker-only file) yields `None`, meaning "one anonymous dispatch".
fn dispatch_table(lines: &[TimelineLine], axes: &Axes) -> (Option<Id>, HashMap<Id, Option<Id>>) {
    let mut table: HashMap<Id, Option<Id>> = HashMap::new();
    let mut run: Option<(i64, Id)> = None;
    let mut proc: Option<(i64, Id)> = None;
    for line in lines {
        match line.k {
            Kind::RunStart => {
                if let Some(dispatch) = line.dispatch {
                    table.insert(line.proc, Some(dispatch));
                    let at = project(axes, line.proc, line.mono);
                    if run.is_none_or(|(seen, _)| at >= seen) {
                        run = Some((at, dispatch));
                    }
                }
            }
            Kind::ProcStart => {
                if let (Some(dispatch), Some(target)) = (line.dispatch, line.target_proc) {
                    table.insert(target, Some(dispatch));
                    let at = project(axes, line.proc, line.mono);
                    if proc.is_none_or(|(seen, _)| at >= seen) {
                        proc = Some((at, dispatch));
                    }
                }
            }
            _ => {}
        }
    }
    (run.map(|(_, d)| d).or(proc.map(|(_, d)| d)), table)
}

fn in_dispatch(rec: &Rec<'_>, primary: Option<Id>, table: &HashMap<Id, Option<Id>>) -> bool {
    match primary {
        None => true,
        Some(pid) => match rec.line.dispatch {
            Some(dispatch) => dispatch == pid,
            None => matches!(table.get(&rec.line.proc), Some(Some(dispatch)) if *dispatch == pid),
        },
    }
}

// ---------------------------------------------------------------------------
// Span rebuild
// ---------------------------------------------------------------------------

/// A rebuilt span. `end` is `None` while the span is still open.
struct Span {
    proc: Id,
    id: u32,
    ph: Phase,
    start: i64,
    end: Option<i64>,
    /// Had a real `end` (or is a self-sufficient `end` line).
    closed: bool,
    outcome: Option<Outcome>,
    tool: Option<ToolKind>,
    turn: Option<u32>,
    batch: Option<u32>,
    req: Option<u32>,
    try_: Option<u32>,
    call: Option<u32>,
    job: Option<Id>,
    corr: Option<Id>,
    out_bytes: Option<u64>,
    status: Option<u16>,
    cause: Option<Cause>,
    exit_code: Option<i32>,
    wait_ms: Option<u64>,
    /// Projected time of the last byte progress a `progress` sample reported
    /// (`mono - quiet_ms`), for the span's own `quiet_ms` (finding 17).
    quiet_from: Option<i64>,
}

impl Span {
    fn from_line(rec: &Rec<'_>, id: u32, ph: Phase, start: i64) -> Self {
        let line = rec.line;
        Self {
            proc: line.proc,
            id,
            ph,
            start,
            end: None,
            closed: false,
            outcome: None,
            tool: line.tool,
            turn: line.turn,
            batch: line.batch,
            req: line.req,
            try_: line.try_,
            call: line.call,
            job: line.job,
            corr: line.corr,
            out_bytes: line.out_bytes,
            status: line.status,
            cause: line.cause,
            exit_code: line.exit_code,
            wait_ms: line.wait_ms,
            quiet_from: None,
        }
    }

    fn absorb(&mut self, line: &TimelineLine) {
        self.outcome = line.outcome.or(self.outcome);
        self.tool = line.tool.or(self.tool);
        self.turn = line.turn.or(self.turn);
        self.batch = line.batch.or(self.batch);
        self.req = line.req.or(self.req);
        self.try_ = line.try_.or(self.try_);
        self.call = line.call.or(self.call);
        self.job = line.job.or(self.job);
        self.corr = line.corr.or(self.corr);
        self.out_bytes = line.out_bytes.or(self.out_bytes);
        self.status = line.status.or(self.status);
        self.cause = line.cause.or(self.cause);
        self.exit_code = line.exit_code.or(self.exit_code);
        self.wait_ms = line.wait_ms.or(self.wait_ms);
    }

    fn duration(&self, now_or_end: i64) -> i64 {
        self.end.unwrap_or(now_or_end).max(self.start) - self.start
    }
}

/// Pair `begin`/`end` by `(proc, id)`; a self-sufficient `end` (with
/// `from_mono`) becomes a span on its own. Unclosed spans keep `end: None`.
fn rebuild(recs: &[Rec<'_>]) -> Vec<Span> {
    let mut open: HashMap<(Id, u32), Span> = HashMap::new();
    let mut spans: Vec<Span> = Vec::new();
    let mut synthetic = 0u32;
    for rec in recs {
        let line = rec.line;
        match line.k {
            Kind::Begin => {
                if let (Some(id), Some(ph)) = (line.id, line.ph) {
                    let span = Span::from_line(rec, id, ph, rec.mono);
                    // A cancelled-then-restarted id never happens (ids are
                    // unique per process); keep the older start if it does.
                    open.entry((line.proc, id)).or_insert(span);
                }
            }
            Kind::Progress => {
                // Samples on an open span: output growth and the time of the
                // last byte, for the live per-span `quiet_ms`.
                if let Some(id) = line.id {
                    if let Some(span) = open.get_mut(&(line.proc, id)) {
                        span.out_bytes = line.out_bytes.or(span.out_bytes);
                        if let Some(q) = line.quiet_ms {
                            span.quiet_from = Some(rec.mono - as_i64(q));
                        } else if line.out_bytes.is_some() || line.bytes.is_some() {
                            span.quiet_from = Some(rec.mono);
                        }
                    }
                }
            }
            Kind::End => {
                if let (Some(id), Some(ph)) = (line.id, line.ph) {
                    if let Some(mut span) = open.remove(&(line.proc, id)) {
                        span.end = Some(rec.mono);
                        span.closed = true;
                        span.absorb(line);
                        spans.push(span);
                        continue;
                    }
                    // Self-sufficient record: `end + from_mono + ph`.
                    if let Some(from) = line.from_mono {
                        let mut span = Span::from_line(rec, id, ph, project_of(rec, from));
                        span.end = Some(rec.mono);
                        span.closed = true;
                        span.absorb(line);
                        spans.push(span);
                    }
                } else if let (Some(ph), Some(from)) = (line.ph, line.from_mono) {
                    // `complete()` writes no span id: give it a synthetic one.
                    synthetic += 1;
                    let mut span = Span::from_line(rec, u32::MAX - synthetic, ph, project_of(rec, from));
                    span.end = Some(rec.mono);
                    span.closed = true;
                    span.absorb(line);
                    spans.push(span);
                }
            }
            _ => {}
        }
    }
    spans.extend(open.into_values());
    spans
}

/// Project a `from_mono` value of the same process onto the shared axis.
fn project_of(rec: &Rec<'_>, from_mono: u64) -> i64 {
    // rec.mono is already projected: reuse the line's own offset.
    rec.mono - as_i64(rec.line.mono) + as_i64(from_mono)
}

/// Where an unclosed span must stop: the process's `proc_exit`, else the last
/// line that process wrote (design §5.1 step 1).
fn cuts(recs: &[Rec<'_>], limit: i64) -> HashMap<Id, (i64, bool)> {
    let mut exits: HashMap<Id, i64> = HashMap::new();
    let mut lasts: HashMap<Id, i64> = HashMap::new();
    for rec in recs {
        if rec.line.k == Kind::ProcExit {
            if let Some(target) = rec.line.target_proc {
                let slot = exits.entry(target).or_insert(rec.mono);
                if rec.mono > *slot {
                    *slot = rec.mono;
                }
            }
        }
        let last = lasts.entry(rec.line.proc).or_insert(rec.mono);
        if rec.mono > *last {
            *last = rec.mono;
        }
    }
    let mut out = HashMap::new();
    for (proc, last) in lasts {
        let (cut, exited) = match exits.get(&proc) {
            Some(at) => (*at, true),
            None => (last, false),
        };
        out.insert(proc, (cut.min(limit), exited));
    }
    for (proc, at) in exits {
        out.entry(proc).or_insert((at.min(limit), true));
    }
    out
}

// ---------------------------------------------------------------------------
// Reducer: aggregate (design §5.1)
// ---------------------------------------------------------------------------

/// Reconcile one dispatch from journal lines (pure, order-insensitive).
///
/// Returns the newest dispatch in `lines`; use [`aggregate_of`] for a
/// specific one and [`aggregate_all`] for every dispatch in the file.
pub fn aggregate(lines: &[TimelineLine]) -> TimelineSummary {
    let axes = axes(lines);
    let (primary, table) = dispatch_table(lines, &axes);
    aggregate_of(lines, primary, &table, &axes)
}

/// Every dispatch found in `lines`, oldest first (each reconciled separately:
/// two runs in one directory are never summed together).
pub fn aggregate_all(lines: &[TimelineLine]) -> Vec<TimelineSummary> {
    let axes = axes(lines);
    let (_, table) = dispatch_table(lines, &axes);
    let mut ids: Vec<Id> = table.values().flatten().copied().collect();
    ids.sort_by_key(|id| {
        lines
            .iter()
            .filter(|l| l.dispatch == Some(*id))
            .map(|l| project(&axes, l.proc, l.mono))
            .min()
            .unwrap_or(i64::MAX)
    });
    ids.dedup();
    if ids.is_empty() {
        return vec![aggregate_of(lines, None, &table, &axes)];
    }
    ids.into_iter().map(|id| aggregate_of(lines, Some(id), &table, &axes)).collect()
}

fn aggregate_of(
    lines: &[TimelineLine],
    dispatch: Option<Id>,
    table: &HashMap<Id, Option<Id>>,
    axes: &Axes,
) -> TimelineSummary {
    let mut all = recs(lines, axes);
    all.retain(|rec| in_dispatch(rec, dispatch, table));
    let mut summary = TimelineSummary { v: VERSION, dispatch, ..TimelineSummary::default() };
    summary.counts.lines = u64::try_from(all.len()).unwrap_or(u64::MAX);
    if all.is_empty() {
        summary.data_quality = DataQuality::Partial;
        summary.unknown.push(UnknownMs { reason: UnknownReason::NoData, ms: 0 });
        return summary;
    }
    let dropped = all.iter().filter_map(|r| r.line.dropped).max().unwrap_or(0);
    summary.counts.dropped = dropped;

    // 1. Bounds: the supervisor's run window, else the recorded extent.
    let run_start = all.iter().find(|r| r.line.k == Kind::RunStart).map(|r| r.mono);
    let run_end = all.iter().rev().find(|r| r.line.k == Kind::RunEnd).map(|r| r.mono);
    let first = all.first().map_or(0, |r| r.mono);
    let last = all.last().map_or(first, |r| r.mono);
    let t0 = run_start.unwrap_or(first);
    let t1 = run_end.unwrap_or(last).max(t0);
    summary.elapsed_ms = u64::try_from(t1 - t0).unwrap_or(0);
    // Trustworthy cut (design §1.3 "only an observed lower bound"): with a
    // `run_end` the whole window; without one, up to the last line of a
    // process whose clock can be trusted (finding 15).
    summary.coverage_ms = if run_end.is_some() {
        summary.elapsed_ms
    } else {
        let trusted = all
            .iter()
            .filter(|r| !axes.conflicted.contains(&r.line.proc))
            .map(|r| r.mono)
            .max()
            .unwrap_or(t0);
        u64::try_from(trusted.clamp(t0, t1) - t0).unwrap_or(0)
    };

    // 2. Span rebuild and closure of unclosed spans.
    let mut spans = rebuild(&all);
    let cut = cuts(&all, t1);
    let mut unclosed = 0u32;
    for span in &mut spans {
        if span.end.is_some() {
            continue;
        }
        unclosed += 1;
        let (at, _) = cut.get(&span.proc).copied().unwrap_or((t1, false));
        span.end = Some(at.max(span.start));
        span.outcome.get_or_insert(Outcome::Interrupted);
    }

    // 3. Sweep line over leaf spans, one category per elementary interval.
    let leaves: Vec<&Span> = spans
        .iter()
        .filter(|s| s.ph.is_leaf() && s.end.unwrap_or(s.start) > s.start)
        .collect();
    let mut endpoints: Vec<i64> = Vec::with_capacity(leaves.len() * 2 + 2);
    endpoints.push(t0);
    endpoints.push(t1);
    for leaf in &leaves {
        endpoints.push(leaf.start.clamp(t0, t1));
        endpoints.push(leaf.end.unwrap_or(t1).clamp(t0, t1));
    }
    endpoints.retain(|x| *x >= t0 && *x <= t1);
    endpoints.sort_unstable();
    endpoints.dedup();

    // Liveness per process and the windows that cannot be attributed. The
    // supervisor is the accounting reference, not a worker: its own time is
    // never "local".
    let supervisor = all.iter().find(|r| r.line.k == Kind::RunStart).map(|r| r.line.proc);
    let mut alive: Vec<(Id, i64, i64)> = Vec::new();
    for (proc, (at, _exited)) in &cut {
        if Some(*proc) == supervisor {
            continue;
        }
        let start = all.iter().find(|r| r.line.proc == *proc).map_or(t0, |r| r.mono);
        alive.push((*proc, start, (*at).max(start)));
    }
    alive.sort_by_key(|(_, start, _)| *start);
    let mut crashes: Vec<(i64, i64)> = Vec::new();
    for rec in &all {
        if rec.line.k != Kind::ProcExit {
            continue;
        }
        let abnormal = !matches!(rec.line.outcome, Some(Outcome::Ok | Outcome::Cancelled) | None);
        if !abnormal {
            continue;
        }
        // An errored child the supervisor restarts in this dispatch is an
        // auto-continue, not a crash: the hole is `between_procs` (design
        // §5.4, finding 27).
        let restarted = all
            .iter()
            .any(|r| r.line.k == Kind::ProcStart && r.mono >= rec.mono && r.line.target_proc != rec.line.target_proc);
        if restarted {
            continue;
        }
        let next = alive
            .iter()
            .filter(|(_, start, _)| *start > rec.mono)
            .map(|(_, start, _)| *start)
            .min()
            .unwrap_or(t1);
        if next > rec.mono {
            crashes.push((rec.mono, next));
        }
    }
    let mut jumps: Vec<(i64, i64)> = alive
        .iter()
        .filter(|(proc, _, _)| axes.conflicted.contains(proc))
        .map(|(_, start, end)| (*start, *end))
        .collect();
    // Conflicted processes also make their own windows unusable below.
    jumps.sort_unstable();

    // Liveness/window boundaries must split segments too, otherwise a
    // half-covered interval cannot be classified honestly.
    for (_, start, end) in &alive {
        endpoints.push((*start).clamp(t0, t1));
        endpoints.push((*end).clamp(t0, t1));
    }
    for (start, end) in crashes.iter().chain(jumps.iter()) {
        endpoints.push((*start).clamp(t0, t1));
        endpoints.push((*end).clamp(t0, t1));
    }
    endpoints.sort_unstable();
    endpoints.dedup();

    let mut wall = WallMs::default();
    let mut unknown: BTreeMap<UnknownReason, u64> = BTreeMap::new();
    for pair in endpoints.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if b <= a {
            continue;
        }
        let len = u64::try_from(b - a).unwrap_or(0);
        let best = leaves
            .iter()
            .filter(|s| s.start <= a && s.end.unwrap_or(t1) >= b)
            .min_by_key(|s| s.ph.priority());
        if let Some(span) = best {
            wall.add(span.ph, len);
            continue;
        }
        let mut reason = None;
        let mut local = false;
        if let Some((proc, _, _)) = alive.iter().find(|(_, start, end)| *start <= a && *end >= b) {
            if axes.conflicted.contains(proc) {
                reason = Some(UnknownReason::ClockJump);
            } else {
                local = true;
            }
        }
        if !local && reason.is_none() {
            let inside = |windows: &[(i64, i64)]| windows.iter().any(|(s, e)| *s <= a && *e >= b);
            if inside(&crashes) {
                reason = Some(UnknownReason::CrashGap);
            } else if inside(&jumps) {
                reason = Some(UnknownReason::ClockJump);
            } else if dropped > 0 {
                reason = Some(UnknownReason::Dropped);
            }
        }
        if local {
            wall.local_ms = wall.local_ms.saturating_add(len);
        } else {
            let slot = unknown.entry(reason.unwrap_or(UnknownReason::BetweenProcs)).or_insert(0);
            *slot = slot.saturating_add(len);
        }
    }
    summary.wall = wall;
    summary.unknown_ms = unknown.values().copied().sum();
    let mut unknown_list: Vec<UnknownMs> =
        unknown.into_iter().map(|(reason, ms)| UnknownMs { reason, ms }).collect();
    unknown_list.sort_by(|a, b| b.ms.cmp(&a.ms).then(a.reason.cmp(&b.reason)));
    summary.unknown = unknown_list;

    // 4. Counts, requests, tools, jobs and the longest spans.
    collect_counts(&mut summary, &all, &spans, axes);
    collect_requests(&mut summary, &spans);
    collect_tools(&mut summary, &spans, t0);
    collect_jobs(&mut summary, &spans, t0);
    collect_top(&mut summary, &spans, t0, t1);

    let complete = run_end.is_some() && unclosed == 0 && dropped == 0 && summary.counts.clock_jumps == 0;
    summary.data_quality = if complete { DataQuality::Complete } else { DataQuality::Partial };
    if !summary.reconciled() {
        // Rounding must never fake a reconciliation.
        summary.data_quality = DataQuality::Partial;
    }
    summary
}

fn collect_counts(summary: &mut TimelineSummary, all: &[Rec<'_>], spans: &[Span], axes: &Axes) {
    let mut procs: HashSet<Id> = HashSet::new();
    let mut attempts: HashSet<u32> = HashSet::new();
    let mut turns: HashSet<u32> = HashSet::new();
    let mut continuations: HashSet<Id> = HashSet::new();
    let mut conflicts: HashSet<Id> = HashSet::new();
    let supervisor = all.iter().find(|r| r.line.k == Kind::RunStart).map(|r| r.line.proc);
    for rec in all {
        let line = rec.line;
        let supervisor_line = Some(line.proc) == supervisor;
        if !supervisor_line {
            procs.insert(line.proc);
            if axes.conflicted.contains(&line.proc) {
                conflicts.insert(line.proc);
            }
        }
        if let Some(attempt) = line.attempt {
            attempts.insert(attempt);
        }
        if let Some(turn) = line.turn {
            turns.insert(turn);
        }
        if line.cont.is_some_and(|cont| cont > 0) {
            // A supervisor `proc_start` names the child it continues.
            match line.target_proc {
                Some(target) => {
                    continuations.insert(target);
                }
                None if !supervisor_line => {
                    continuations.insert(line.proc);
                }
                None => {}
            }
        }
    }
    let mut requests: HashSet<(Id, u32)> = HashSet::new();
    for span in spans {
        if let Some(req) = span.req {
            requests.insert((span.proc, req));
        }
    }
    summary.counts.procs = u32::try_from(procs.len()).unwrap_or(u32::MAX);
    summary.counts.attempts = u32::try_from(attempts.len()).unwrap_or(u32::MAX);
    summary.counts.turns = u32::try_from(turns.len()).unwrap_or(u32::MAX);
    summary.counts.continuations = u32::try_from(continuations.len()).unwrap_or(u32::MAX);
    summary.counts.requests = u32::try_from(requests.len()).unwrap_or(u32::MAX);
    summary.counts.retries =
        u32::try_from(spans.iter().filter(|s| s.ph == Phase::RetryWait).count()).unwrap_or(u32::MAX);
    summary.counts.tools =
        u32::try_from(spans.iter().filter(|s| s.ph == Phase::Tool).count()).unwrap_or(u32::MAX);
    summary.counts.jobs =
        u32::try_from(spans.iter().filter(|s| s.ph == Phase::Job).count()).unwrap_or(u32::MAX);
    summary.counts.clock_jumps = u32::try_from(conflicts.len()).unwrap_or(u32::MAX);
}

fn collect_requests(summary: &mut TimelineSummary, spans: &[Span]) {
    let mut totals = RequestTotals::default();
    let mut failed: BTreeMap<(u32, u32), FailedTry> = BTreeMap::new();
    for span in spans {
        let duration = u64::try_from(span.duration(span.end.unwrap_or(span.start))).unwrap_or(0);
        match span.ph {
            Phase::Headers => {
                let ok = span.outcome == Some(Outcome::Ok);
                if ok {
                    totals.headers_ok_ms = totals.headers_ok_ms.saturating_add(duration);
                } else {
                    totals.headers_failed_ms = totals.headers_failed_ms.saturating_add(duration);
                    if let (Some(req), Some(try_)) = (span.req, span.try_) {
                        let entry = failed.entry((req, try_)).or_insert(FailedTry {
                            req,
                            try_,
                            headers_ms: 0,
                            body_ms: 0,
                            wait_ms: 0,
                            status: span.status,
                            cause: span.cause,
                        });
                        entry.headers_ms = entry.headers_ms.saturating_add(duration);
                        entry.status = entry.status.or(span.status);
                        entry.cause = entry.cause.or(span.cause);
                    }
                }
            }
            Phase::Body => {
                totals.body_ms = totals.body_ms.saturating_add(duration);
                if span.outcome != Some(Outcome::Ok) {
                    if let (Some(req), Some(try_)) = (span.req, span.try_) {
                        let entry = failed.entry((req, try_)).or_insert(FailedTry {
                            req,
                            try_,
                            headers_ms: 0,
                            body_ms: 0,
                            wait_ms: 0,
                            status: span.status,
                            cause: span.cause,
                        });
                        entry.body_ms = entry.body_ms.saturating_add(duration);
                    }
                }
            }
            Phase::RetryWait => {
                totals.wait_ms = totals.wait_ms.saturating_add(duration);
                // A retry wait is tagged with the failing try it follows.
                if let (Some(req), Some(try_)) = (span.req, span.try_) {
                    let entry = failed.entry((req, try_)).or_insert(FailedTry {
                        req,
                        try_,
                        headers_ms: 0,
                        body_ms: 0,
                        wait_ms: 0,
                        status: span.status,
                        cause: span.cause,
                    });
                    entry.wait_ms = entry.wait_ms.saturating_add(duration);
                    entry.status = entry.status.or(span.status);
                    entry.cause = entry.cause.or(span.cause);
                }
            }
            _ => {}
        }
    }
    summary.counts.failed_tries = u32::try_from(failed.len()).unwrap_or(u32::MAX);
    summary.requests = totals;
    summary.failed_tries = failed.into_values().collect();
}

fn collect_tools(summary: &mut TimelineSummary, spans: &[Span], t0: i64) {
    let tools: Vec<&Span> = spans.iter().filter(|s| s.ph == Phase::Tool).collect();
    if tools.is_empty() {
        return;
    }
    let mut cumulative: u64 = 0;
    let mut groups: BTreeMap<&'static str, (ToolKind, u32, u64, Vec<(i64, i64)>)> = BTreeMap::new();
    let mut batches: BTreeMap<u32, (u32, u64, Vec<(i64, i64)>, Option<u32>, i64, i64)> = BTreeMap::new();
    for span in &tools {
        let start = span.start.clamp(t0, i64::MAX);
        let end = span.end.unwrap_or(start).max(start);
        let ms = u64::try_from(end - start).unwrap_or(0);
        cumulative = cumulative.saturating_add(ms);
        let tool = span.tool.unwrap_or(ToolKind::External);
        let entry = groups.entry(tool.label()).or_insert((tool, 0, 0, Vec::new()));
        entry.1 += 1;
        entry.2 = entry.2.saturating_add(ms);
        entry.3.push((start, end));
        if let Some(batch) = span.batch {
            let slot = batches.entry(batch).or_insert((0, 0, Vec::new(), None, i64::MIN, 0));
            slot.0 += 1;
            slot.1 = slot.1.saturating_add(ms);
            slot.2.push((start, end));
            if end >= slot.4 {
                slot.3 = Some(span.id);
                slot.4 = end;
                slot.5 = i64::try_from(ms).unwrap_or(i64::MAX);
            }
        }
    }
    let mut list: Vec<ToolGroup> = groups
        .into_values()
        .map(|(tool, spans, cumulative_ms, intervals)| ToolGroup {
            tool,
            spans,
            cumulative_ms,
            union_ms: union_ms(&intervals),
        })
        .collect();
    list.sort_by(|a, b| b.union_ms.cmp(&a.union_ms).then(b.cumulative_ms.cmp(&a.cumulative_ms)));
    let mut batch_list: Vec<BatchSummary> = batches
        .into_iter()
        .map(|(batch, (spans, cumulative_ms, intervals, critical, _, critical_ms))| BatchSummary {
            batch,
            spans,
            wall_ms: union_ms(&intervals),
            cumulative_ms,
            critical_id: critical,
            critical_ms: u64::try_from(critical_ms).unwrap_or(0),
        })
        .collect();
    batch_list.sort_by_key(|b| b.batch);
    let wall = summary.wall.tool_ms;
    summary.tools = ToolTotals {
        wall_ms: wall,
        cumulative_ms: cumulative,
        overlap_ms: cumulative.saturating_sub(wall),
        groups: list,
        batches: batch_list,
    };
}

fn collect_jobs(summary: &mut TimelineSummary, spans: &[Span], t0: i64) {
    let mut lanes: BTreeMap<Option<Id>, JobLane> = BTreeMap::new();
    for span in spans.iter().filter(|s| s.ph == Phase::Job) {
        let end = span.end.unwrap_or(span.start);
        let lane = lanes.entry(span.job).or_insert(JobLane {
            job: span.job,
            corr: span.corr,
            spans: 0,
            from_ms: u64::try_from((span.start - t0).max(0)).unwrap_or(0),
            to_ms: 0,
            ms: 0,
            outcome: None,
            exit_code: None,
            out_bytes: None,
            closed: true,
        });
        lane.spans += 1;
        lane.corr = lane.corr.or(span.corr);
        lane.ms = lane.ms.saturating_add(u64::try_from((end - span.start).max(0)).unwrap_or(0));
        lane.to_ms = u64::try_from((end - t0).max(0)).unwrap_or(0);
        lane.outcome = span.outcome.or(lane.outcome);
        lane.exit_code = span.exit_code.or(lane.exit_code);
        lane.out_bytes = span.out_bytes.or(lane.out_bytes);
        lane.closed &= span.closed;
    }
    let mut list: Vec<JobLane> = lanes.into_values().collect();
    list.sort_by(|a, b| b.ms.cmp(&a.ms));
    summary.jobs = list;
}

fn collect_top(summary: &mut TimelineSummary, spans: &[Span], t0: i64, t1: i64) {
    let mut candidates: Vec<&Span> = spans
        .iter()
        .filter(|s| s.ph.is_leaf() && s.ph != Phase::Exec)
        .filter(|s| s.end.unwrap_or(t1) > s.start)
        .collect();
    candidates.sort_by_key(|s| std::cmp::Reverse(s.duration(s.end.unwrap_or(t1))));
    summary.top = candidates
        .into_iter()
        .take(10)
        .map(|span| {
            let end = span.end.unwrap_or(t1);
            TopSpan {
                id: span.id,
                ph: span.ph,
                proc: span.proc,
                ms: u64::try_from((end - span.start).max(0)).unwrap_or(0),
                from_ms: u64::try_from((span.start - t0).max(0)).unwrap_or(0),
                to_ms: u64::try_from((end - t0).max(0)).unwrap_or(0),
                tool: span.tool,
                turn: span.turn,
                req: span.req,
                try_: span.try_,
                call: span.call,
                batch: span.batch,
                job: span.job,
                outcome: span.outcome,
                out_bytes: span.out_bytes,
                closed: span.closed,
            }
        })
        .collect();
}

/// Length of the union of `[start, end)` intervals.
fn union_ms(intervals: &[(i64, i64)]) -> u64 {
    let mut sorted: Vec<(i64, i64)> = intervals.iter().copied().filter(|(s, e)| e > s).collect();
    sorted.sort_unstable();
    let mut total = 0i64;
    let mut current: Option<(i64, i64)> = None;
    for (start, end) in sorted {
        match current {
            None => current = Some((start, end)),
            Some((cs, ce)) if start <= ce => current = Some((cs, ce.max(end))),
            Some((cs, ce)) => {
                total += ce - cs;
                current = Some((start, end));
            }
        }
    }
    if let Some((cs, ce)) = current {
        total += ce - cs;
    }
    u64::try_from(total.max(0)).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Live projection (design §1.3, §2.2)
// ---------------------------------------------------------------------------

/// Live state of one worker, in the precedence order of design §2.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveState {
    Queued,
    Starting,
    Paused,
    /// Waiting before retrying (provider backoff).
    RetryWait,
    /// Waiting before a same-route auto-continuation (supervisor cooldown).
    Continuing,
    Compacting,
    Tool,
    Receiving,
    Headers,
    /// Child alive, no leaf span: loop overhead, hooks, session writes.
    Local,
    NoData,
    Finished,
    Failed,
    Stopped,
    Interrupted,
}

impl LiveState {
    /// Terminal states never change again.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Finished | Self::Failed | Self::Stopped | Self::Interrupted)
    }

    /// Stable lowercase name.
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Starting => "starting",
            Self::Paused => "paused",
            Self::RetryWait => "retry_wait",
            Self::Continuing => "continuing",
            Self::Compacting => "compacting",
            Self::Tool => "tool",
            Self::Receiving => "receiving",
            Self::Headers => "headers",
            Self::Local => "local",
            Self::NoData => "no_data",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Interrupted => "interrupted",
        }
    }

    /// Whether the "provider unavailable" prefix may be shown (design §2.2
    /// rule 2). Only the retry wait and a header wait that already has a
    /// failed try qualify.
    pub fn may_show_provider_unavailable(self) -> bool {
        matches!(self, Self::RetryWait | Self::Headers)
    }
}

/// Whether the supervisor still holds a live handle to the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Liveness {
    Alive,
    Dead,
    /// No trustworthy sample (no snapshot, or a stale one from a dead writer).
    Unknown,
}

/// The retry marker of the request that is currently open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryInfo {
    pub req: u32,
    #[serde(default, rename = "try")]
    pub try_: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
    /// Planned backoff, when the adapter recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    /// Projected monotone start of the wait.
    pub since_ms: u64,
}

/// Live projection of one dispatch derived from the same journal the summary
/// uses (design §1.3). Memory only; never persisted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveView {
    pub v: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proc: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cont: Option<u32>,
    /// Physical attempt in flight.
    #[serde(default, rename = "try", skip_serializing_if = "Option::is_none")]
    pub try_: Option<u32>,
    pub state: LiveState,
    #[serde(default)]
    pub active: Vec<LiveSpan>,
    pub elapsed_ms: u64,
    /// Since the last record of any kind.
    pub quiet_ms: u64,
    /// Since the last content progress (boundaries, bytes, tool end).
    pub progress_age_ms: u64,
    /// Since the last record of the current process (15 s heartbeat).
    pub heartbeat_age_ms: u64,
    pub liveness: Liveness,
    pub data_quality: DataQuality,
    /// Present only for the live process and an open request; cleared by
    /// `recovered`, the request's end or `proc_exit` (design §2.2 rules 1-3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryInfo>,
    #[serde(default)]
    pub dropped: u64,
    /// The live process's wall and monotone clocks disagree (suspend/resume,
    /// NTP step): heartbeat ages are not trustworthy (design T25).
    #[serde(default)]
    pub clock_jump: bool,
    /// A worker process was started or booted in this dispatch. `false`
    /// while only the supervisor has written (`run_start`, queue wait): the
    /// agent is queued and heartbeat/progress rules do not apply.
    #[serde(default)]
    pub has_worker: bool,
    /// Age of the current process's `proc_exit`, when it has one. Lets the
    /// watchdog wait out a continuation before calling the process dead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exited_ms: Option<u64>,
    /// Distinct plan steps submitted in this archive (`step` records).
    #[serde(default)]
    pub steps_done: u64,
    /// Since the last `step` record, or since the run started.
    #[serde(default)]
    pub step_age_ms: u64,
    /// Since the last tool output or model content.
    #[serde(default)]
    pub output_age_ms: u64,
}

impl Default for LiveView {
    fn default() -> Self {
        Self {
            v: VERSION,
            dispatch: None,
            proc: None,
            attempt: None,
            cont: None,
            try_: None,
            state: LiveState::NoData,
            active: Vec::new(),
            elapsed_ms: 0,
            quiet_ms: 0,
            progress_age_ms: 0,
            heartbeat_age_ms: 0,
            liveness: Liveness::Unknown,
            data_quality: DataQuality::Partial,
            retry: None,
            dropped: 0,
            clock_jump: false,
            has_worker: false,
            exited_ms: None,
            steps_done: 0,
            step_age_ms: 0,
            output_age_ms: 0,
        }
    }
}

impl LiveView {
    /// Whether the strip may print the "provider unavailable" prefix.
    pub fn provider_unavailable(&self) -> bool {
        self.retry.is_some() && self.state.may_show_provider_unavailable()
    }

    /// Refresh the ages that only the writer's live snapshot can report
    /// (its heartbeat keeps ticking while nothing else changes).
    ///
    /// `snapshot.mono` is on the *writer's* clock, `now_mono` on the
    /// supervisor's: the heartbeat age is only taken when the snapshot comes
    /// from the live process and `projection` can place that process on the
    /// supervisor axis; otherwise the journal-derived value stays (finding 4).
    /// A snapshot can only make the heartbeat fresher, never older.
    pub fn apply_snapshot(&mut self, snapshot: &LiveSnapshot, projection: &Projection, now_mono: u64) {
        let same_proc = self.proc.is_none_or(|proc| proc == snapshot.proc);
        if same_proc {
            if let Some(at) = projection.mono(snapshot.proc, snapshot.mono) {
                let snap_age = age(as_i64(now_mono), at);
                self.heartbeat_age_ms = self.heartbeat_age_ms.min(snap_age);
            }
        }
        self.dropped = snapshot.counters.dropped.max(self.dropped);
        if self.dispatch.is_none() {
            self.dispatch = snapshot.dispatch;
        }
        if self.state == LiveState::NoData {
            self.liveness = Liveness::Alive;
        }
    }
}

fn terminal_state(outcome: Option<Outcome>) -> LiveState {
    match outcome {
        Some(Outcome::Ok) => LiveState::Finished,
        Some(Outcome::Cancelled) => LiveState::Stopped,
        Some(Outcome::Interrupted) => LiveState::Interrupted,
        _ => LiveState::Failed,
    }
}

/// Derive the live view from journal lines. `now_mono` is on the supervisor's
/// monotone axis (`mono_now()` in the process that writes `run_start`).
pub fn live_view(lines: &[TimelineLine], now_mono: u64) -> LiveView {
    let mut view = LiveView::default();
    if lines.is_empty() {
        return view;
    }
    let axes = axes(lines);
    let (primary, table) = dispatch_table(lines, &axes);
    let mut all = recs(lines, &axes);
    all.retain(|rec| in_dispatch(rec, primary, &table));
    if all.is_empty() {
        return view;
    }
    view.dispatch = primary;
    view.dropped = all.iter().filter_map(|r| r.line.dropped).max().unwrap_or(0);
    view.data_quality = DataQuality::Complete;

    let spans = rebuild(&all);
    let supervisor = all.iter().find(|r| r.line.k == Kind::RunStart).map(|r| r.line.proc);

    // Which process is live: a child that was started but has not booted yet
    // wins, then the youngest `boot`.
    let last_boot = all.iter().rev().find(|r| r.line.k == Kind::Boot).map(|r| (r.line.proc, r.mono));
    let last_start = all
        .iter()
        .rev()
        .find(|r| r.line.k == Kind::ProcStart)
        .and_then(|r| r.line.target_proc.map(|target| (target, r.mono)));
    let (current, pending_start) = match (last_boot, last_start) {
        (Some((proc, mono)), Some((target, started))) if started >= mono => (Some(target), Some(target) != Some(proc)),
        (Some((proc, _)), _) => (Some(proc), false),
        (None, Some((target, _))) => (Some(target), true),
        (None, None) => (all.last().map(|r| r.line.proc), false),
    };
    view.proc = current;
    // Attempt and continuation are the supervisor's knowledge: read them from
    // the last `proc_start`, never from a child line (finding 3).
    let last_proc_start = all.iter().rev().find(|r| r.line.k == Kind::ProcStart);
    view.attempt = last_proc_start.and_then(|r| r.line.attempt);
    // The continuation cooldown `begin` names the continuation it leads to,
    // so `continuing (continuation n)` is right before the next proc_start.
    view.cont = all
        .iter()
        .rev()
        .find(|r| {
            Some(r.line.proc) == supervisor
                && (r.line.k == Kind::ProcStart || (r.line.k == Kind::Begin && r.line.ph == Some(Phase::RetryWait)))
                && r.line.cont.is_some()
        })
        .or(last_proc_start)
        .and_then(|r| r.line.cont);
    view.clock_jump = current.is_some_and(|proc| axes.conflicted.contains(&proc));

    view.has_worker = all.iter().any(|r| r.line.k == Kind::Boot || (r.line.k == Kind::ProcStart && r.line.target_proc.is_some()));
    // Every process the supervisor has seen exit. Their unclosed spans are
    // history (cut at the exit by the reducer), never live: an
    // auto-continuation must not inherit the old child's open headers/body.
    let exited_procs: std::collections::HashSet<Id> =
        all.iter().filter(|r| r.line.k == Kind::ProcExit).filter_map(|r| r.line.target_proc).collect();
    let exit_at = current.and_then(|proc| {
        all.iter().filter(|r| r.line.k == Kind::ProcExit && r.line.target_proc == Some(proc)).map(|r| r.mono).max()
    });
    let exited = exit_at.is_some();
    let run_end = all.iter().rev().find(|r| r.line.k == Kind::RunEnd);
    view.liveness = if exited || run_end.is_some() {
        Liveness::Dead
    } else if current.is_some() {
        Liveness::Alive
    } else {
        Liveness::Unknown
    };
    let now = as_i64(now_mono);
    let heartbeat = all
        .iter()
        .filter(|r| current.is_none_or(|proc| r.line.proc == proc))
        .map(|r| r.mono)
        .max()
        .unwrap_or(now);
    view.heartbeat_age_ms = age(now, heartbeat);
    view.exited_ms = exit_at.map(|at| age(now, at));
    // A byte sample is dated at its last content byte: `quiet_ms` on the
    // sample is the time since then (samples are rate-limited, so the line
    // itself may be up to 30 s younger than the progress it reports).
    let progress = all
        .iter()
        .filter(|r| progress_evidence(r.line))
        .map(|r| match r.line.k {
            Kind::Progress => r.mono - as_i64(r.line.quiet_ms.unwrap_or(0)),
            _ => r.mono,
        })
        .max()
        .unwrap_or(heartbeat);
    view.progress_age_ms = age(now, progress);
    view.quiet_ms = age(now, heartbeat);

    // Active spans of the live process, in the strip's display order.
    for span in &spans {
        let live_proc = current.is_none_or(|proc| span.proc == proc) && !exited_procs.contains(&span.proc);
        if span.end.is_some() || !live_proc {
            continue;
        }
        let ms = age(now, span.start);
        view.active.push(LiveSpan {
            id: span.id,
            ph: span.ph,
            tool: span.tool,
            req: span.req,
            try_: span.try_,
            since_ms: u64::try_from(span.start.max(0)).unwrap_or(0),
            ms,
            out_bytes: span.out_bytes,
            // Since the last reported byte, or since the span began when no
            // sample has reported one yet (design §1.2 `quiet_ms`).
            quiet_ms: Some(age(now, span.quiet_from.unwrap_or(span.start).max(span.start))),
            wait_ms: span.wait_ms,
        });
        if !span.closed {
            view.data_quality = DataQuality::Partial;
        }
    }
    view.active.sort_by(|a, b| b.ms.cmp(&a.ms));

    let open = |phase: Phase, proc: Option<Id>| {
        spans.iter().any(|s| {
            s.end.is_none() && s.ph == phase && proc.is_none_or(|want| s.proc == want) && !exited_procs.contains(&s.proc)
        })
    };
    let supervisor_open = |phase: Phase| supervisor.is_some_and(|proc| open(phase, Some(proc)));

    view.state = if let Some(end) = run_end {
        terminal_state(end.line.outcome)
    } else if supervisor_open(Phase::Queue) {
        LiveState::Queued
    } else if pending_start || open(Phase::Startup, None) {
        LiveState::Starting
    } else if open(Phase::Pause, None) {
        LiveState::Paused
    } else if supervisor_open(Phase::RetryWait) {
        LiveState::Continuing
    } else if open(Phase::RetryWait, current) {
        LiveState::RetryWait
    } else if open(Phase::Compact, None) {
        LiveState::Compacting
    } else if open(Phase::Tool, None) || open(Phase::Job, None) {
        LiveState::Tool
    } else if open(Phase::Body, None) {
        LiveState::Receiving
    } else if open(Phase::Headers, None) {
        LiveState::Headers
    } else if view.liveness == Liveness::Alive {
        LiveState::Local
    } else {
        LiveState::NoData
    };

    // Retry marker: the live process, the open request, cleared by success,
    // request end or process exit (design §2.2 rules 1-3).
    if let Some(proc) = current {
        let latest = all
            .iter()
            .filter(|r| {
                // The `begin` line carries the status/cause/planned wait; the
                // `end` line only says the sleep is over.
                r.line.k == Kind::Begin
                    && r.line.ph == Some(Phase::RetryWait)
                    && r.line.proc == proc
                    && r.line.req.is_some()
            })
            .max_by_key(|r| r.mono);
        if let Some(wait) = latest {
            let req = wait.line.req.unwrap_or(0);
            let cleared = all.iter().any(|r| {
                r.mono > wait.mono
                    && match r.line.k {
                        Kind::Recovered => r.line.req == Some(req),
                        Kind::End => r.line.ph == Some(Phase::Request) && r.line.req == Some(req),
                        Kind::ProcExit => r.line.target_proc == Some(proc),
                        _ => false,
                    }
            });
            if !cleared {
                view.try_ = wait.line.try_;
                view.retry = Some(RetryInfo {
                    req,
                    try_: wait.line.try_.unwrap_or(0),
                    status: wait.line.status,
                    cause: wait.line.cause,
                    wait_ms: wait.line.wait_ms,
                    since_ms: u64::try_from(wait.mono.max(0)).unwrap_or(0),
                });
            }
        }
    }

    let start = all
        .iter()
        .find(|r| r.line.k == Kind::RunStart)
        .map_or_else(|| all.first().map_or(now, |r| r.mono), |r| r.mono);
    view.elapsed_ms = age(now, start);
    let steps: std::collections::BTreeSet<u8> =
        lines.iter().filter(|l| l.k == Kind::Step).filter_map(|l| l.step)
            .filter(|&n| (1..=super::brief::PLAN_MAX_STEPS as u8).contains(&n)).collect();
    view.steps_done = steps.len() as u64;
    let last_step = all.iter().filter(|r| r.line.k == Kind::Step).map(|r| r.mono).max();
    view.step_age_ms = age(now, last_step.unwrap_or(start));
    let output = all
        .iter()
        .filter_map(|r| match r.line.k {
            Kind::Progress if r.line.bytes.is_some() || r.line.out_bytes.is_some() => {
                Some(r.mono - as_i64(r.line.quiet_ms.unwrap_or(0)))
            }
            Kind::End if r.line.ph == Some(Phase::Body) => {
                r.line.quiet_ms.map(|quiet| r.mono - as_i64(quiet))
            }
            Kind::End if matches!(r.line.ph, Some(Phase::Tool | Phase::Exec | Phase::Job))
                && r.line.out_bytes.unwrap_or(0) > 0 => Some(r.mono),
            _ => None,
        })
        .max();
    view.output_age_ms = age(now, output.unwrap_or(start));
    view
}

/// Non-negative difference on the projected axis.
fn age(now: i64, then: i64) -> u64 {
    u64::try_from((now - then).max(0)).unwrap_or(0)
}

/// Lines that count as progress (design §1.3): known boundaries, body *content* bytes,
/// tool output growth. A body sample without `bytes` (heartbeats only,
/// finding 5) is liveness, not progress.
fn progress_evidence(line: &TimelineLine) -> bool {
    match line.k {
        Kind::Boot | Kind::RunStart | Kind::Recovered | Kind::Step => true,
        Kind::Begin | Kind::End => true,
        Kind::Progress => line.bytes.is_some() || line.out_bytes.is_some(),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Summary cache (design §1.4)
// ---------------------------------------------------------------------------

/// `timeline-summary.json` payload: the summary plus the journal stamp it was
/// computed from. Local only; never uploaded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SummaryCache {
    pub v: u8,
    pub stamp: SourceStamp,
    pub summary: TimelineSummary,
}

/// Journal stamp right now (file length plus the `seq` of the last line).
pub fn stamp_of(dir: &Path) -> SourceStamp {
    let path = dir.join(FILE);
    let meta = fs::metadata(&path);
    let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mut stamp = SourceStamp {
        ident: meta.as_ref().map_or(0, ident_of),
        file_len: len,
        last_seq: 0,
    };
    if len == 0 {
        return stamp;
    }
    let Ok(mut file) = File::open(&path) else { return stamp };
    let tail_start = len.saturating_sub(4096);
    if file.seek(SeekFrom::Start(tail_start)).is_err() {
        return stamp;
    }
    let mut buf = Vec::new();
    if file.take(4096).read_to_end(&mut buf).is_err() {
        return stamp;
    }
    for raw in buf.split(|b| *b == b'\n').rev() {
        if raw.is_empty() {
            continue;
        }
        if let Ok(line) = serde_json::from_slice::<TimelineLine>(raw) {
            stamp.last_seq = line.seq;
            break;
        }
    }
    stamp
}

/// Write the cache atomically, trimming detail until it fits 16 KiB.
pub fn save_summary(dir: &Path, cache: &SummaryCache) -> io::Result<()> {
    let mut cache = cache.clone();
    cache.v = VERSION;
    loop {
        let body = serde_json::to_string(&cache).map_err(io::Error::other)?;
        if body.len() <= SUMMARY_MAX {
            return crate::migration::publish(&dir.join(SUMMARY_FILE), &body, true);
        }
        let summary = &mut cache.summary;
        // Detail is dropped in this order; totals are never dropped.
        if summary.top.pop().is_some() {
            continue;
        }
        if summary.failed_tries.pop().is_some() {
            continue;
        }
        if !summary.jobs.is_empty() {
            summary.jobs.clear();
            continue;
        }
        if !summary.tools.batches.is_empty() {
            summary.tools.batches.clear();
            continue;
        }
        if summary.tools.groups.pop().is_some() {
            continue;
        }
        if summary.unknown.pop().is_some() {
            continue;
        }
        // Still too large: a summary this big is not written at all and the
        // reader recomputes from the journal.
        return Ok(());
    }
}

/// Read the cache; `None` when missing, unreadable or from another schema.
pub fn load_summary(dir: &Path) -> Option<SummaryCache> {
    let path = dir.join(SUMMARY_FILE);
    let meta = fs::metadata(&path).ok()?;
    if meta.len() > (SUMMARY_MAX as u64) * 2 {
        return None;
    }
    let body = fs::read(&path).ok()?;
    let cache = serde_json::from_slice::<SummaryCache>(&body).ok()?;
    (cache.v == VERSION).then_some(cache)
}

/// Summary for an archive directory: the cache when its stamp still matches
/// the journal, otherwise a recomputation from `timeline.jsonl` (which also
/// refreshes the cache). Falls back to [`legacy_summary`] for old archives.
pub fn summary(dir: &Path) -> Option<TimelineSummary> {
    let stamp = stamp_of(dir);
    if let Some(cache) = load_summary(dir) {
        if cache.stamp == stamp {
            return Some(cache.summary);
        }
    }
    let poll = TimelineReader::read_all(dir);
    if poll.lines.is_empty() {
        return legacy_summary(dir).or_else(|| {
            let mut empty = TimelineSummary { v: VERSION, data_quality: DataQuality::Partial, ..Default::default() };
            empty.unknown.push(UnknownMs { reason: UnknownReason::NoData, ms: 0 });
            Some(empty)
        });
    }
    let summary = aggregate(&poll.lines);
    let cache = SummaryCache { v: VERSION, stamp, summary: summary.clone() };
    let _ = save_summary(dir, &cache);
    Some(summary)
}

/// Old archive: only `worker-timings.json` / `worktree-timings.json` exist.
/// Each total keeps its original meaning and no total is invented.
pub fn legacy_summary(dir: &Path) -> Option<TimelineSummary> {
    let timings = crate::agent::brief::LifecycleTimings::load(dir);
    if timings.is_empty() {
        return None;
    }
    Some(TimelineSummary {
        v: VERSION,
        data_quality: DataQuality::Legacy,
        legacy: Some(LegacyTotals {
            queue_ms: timings.queue_ms,
            execution_ms: timings.execution_ms,
            merge_ms: timings.merge_ms,
            premerge_verify_ms: timings.premerge_verify_ms,
            postbatch_verify_ms: timings.postbatch_verify_ms,
        }),
        ..TimelineSummary::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic synthetic ids.
    fn id(n: u8) -> Id {
        let mut bytes = [0u8; 16];
        bytes[0] = n;
        bytes[15] = n;
        Id(bytes)
    }

    /// Wait (bounded) until the writer thread wrote everything it accepted.
    /// A single `flush` has a one-second ack budget, which a loaded test
    /// machine can miss even though the lines are written a moment later.
    fn drain_bounded(writer: &TimelineWriter) -> bool {
        for _ in 0..50 {
            if writer.flush() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    /// Wait until the writer thread has written everything it accepted.
    fn drain(writer: &TimelineWriter) {
        for _ in 0..500 {
            if writer.flush() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("writer did not drain");
    }

    fn write_journal(dir: &Path, lines: &[TimelineLine]) {
        let body: String = lines
            .iter()
            .map(|line| serde_json::to_string(line).expect("serialisable") + "\n")
            .collect();
        fs::write(dir.join(FILE), body).expect("journal written");
    }

    /// One `tool` span (begin + end) with a batch and call ordinal.
    fn tool_span(
        proc: Id,
        seq: &mut u64,
        span_id: u32,
        batch: Option<u32>,
        call: Option<u32>,
        start: u64,
        end: u64,
        out: &mut Vec<TimelineLine>,
    ) {
        let ids = Ids { batch, call, ..Ids::default() };
        out.push(
            TimelineLine::new(Kind::Begin, proc, *seq, start)
                .span(span_id, Phase::Tool)
                .tool(ToolKind::Bash)
                .ids(ids),
        );
        *seq += 1;
        out.push(
            TimelineLine::new(Kind::End, proc, *seq, end)
                .span(span_id, Phase::Tool)
                .tool(ToolKind::Bash)
                .ids(ids)
                .outcome(Outcome::Ok)
                .from_mono(start),
        );
        *seq += 1;
    }

    // ---- T1: parallel batches -------------------------------------------

    #[test]
    fn t1_parallel_batch_wall_cumulative_and_critical_path() {
        let proc = id(1);
        let mut seq = 0;
        let mut lines = Vec::new();
        for (span_id, start, end) in [(0u32, 0u64, 10_000u64), (1, 2_000, 30_000), (2, 5_000, 12_000)] {
            tool_span(proc, &mut seq, span_id, Some(1), Some(span_id + 1), start, end, &mut lines);
        }
        let summary = aggregate(&lines);
        assert_eq!(summary.elapsed_ms, 30_000);
        assert_eq!(summary.wall.tool_ms, 30_000, "wall counts the overlap once");
        assert_eq!(summary.tools.cumulative_ms, 45_000);
        assert_eq!(summary.tools.overlap_ms, 15_000);
        assert_eq!(summary.unknown_ms, 0);
        assert_eq!(summary.tools.batches.len(), 1);
        let batch = &summary.tools.batches[0];
        assert_eq!(batch.spans, 3);
        assert_eq!(batch.wall_ms, 30_000);
        assert_eq!(batch.cumulative_ms, 45_000);
        assert_eq!(batch.critical_id, Some(1), "the tool that ends last is the critical path");
        assert_eq!(batch.critical_ms, 28_000);
        assert!(summary.reconciled(), "{summary:?}");
    }

    // ---- T4: failed try, retry wait, then success -----------------------

    #[test]
    fn t4_failed_try_and_retry_wait_are_separate_from_the_successful_try() {
        let proc = id(1);
        let mut lines = Vec::new();
        let mut seq = 0u64;
        let request = Ids { req: Some(9), ..Ids::default() };
        let first = Ids { req: Some(9), try_: Some(0), ..Ids::default() };
        let second = Ids { req: Some(9), try_: Some(1), ..Ids::default() };
        lines.push(TimelineLine::new(Kind::Begin, proc, seq, 0).span(0, Phase::Request).ids(request));
        seq += 1;
        lines.push(TimelineLine::new(Kind::Begin, proc, seq, 0).span(1, Phase::Headers).ids(first));
        seq += 1;
        lines.push(
            TimelineLine::new(Kind::End, proc, seq, 60_000)
                .span(1, Phase::Headers)
                .ids(first)
                .outcome(Outcome::Timeout)
                .fields(Fields::failure(None, Some(Cause::NoHeaders)))
                .from_mono(0),
        );
        seq += 1;
        lines.push(
            TimelineLine::new(Kind::Begin, proc, seq, 60_000)
                .span(2, Phase::RetryWait)
                .ids(first)
                .fields(Fields::wait(30_000)),
        );
        seq += 1;
        lines.push(
            TimelineLine::new(Kind::End, proc, seq, 90_000)
                .span(2, Phase::RetryWait)
                .ids(first)
                .outcome(Outcome::Ok)
                .fields(Fields::wait(30_000))
                .from_mono(60_000),
        );
        seq += 1;
        lines.push(TimelineLine::new(Kind::Begin, proc, seq, 90_000).span(3, Phase::Headers).ids(second));
        seq += 1;
        lines.push(
            TimelineLine::new(Kind::End, proc, seq, 95_000)
                .span(3, Phase::Headers)
                .ids(second)
                .outcome(Outcome::Ok)
                .from_mono(90_000),
        );
        seq += 1;
        lines.push(TimelineLine::new(Kind::Begin, proc, seq, 95_000).span(4, Phase::Body).ids(second));
        seq += 1;
        lines.push(
            TimelineLine::new(Kind::End, proc, seq, 105_000)
                .span(4, Phase::Body)
                .ids(second)
                .outcome(Outcome::Ok)
                .fields(Fields { bytes: Some(48 * 1024), ..Fields::default() })
                .from_mono(95_000),
        );
        seq += 1;
        lines.push(TimelineLine::new(Kind::End, proc, seq, 105_000).span(0, Phase::Request).ids(request).outcome(Outcome::Ok));

        let summary = aggregate(&lines);
        assert_eq!(summary.elapsed_ms, 105_000);
        assert_eq!(summary.wall.headers_ms, 65_000, "both tries take header time");
        assert_eq!(summary.wall.retry_wait_ms, 30_000);
        assert_eq!(summary.wall.body_ms, 10_000);
        assert_eq!(summary.requests.headers_failed_ms, 60_000);
        assert_eq!(summary.requests.headers_ok_ms, 5_000);
        assert_eq!(summary.counts.retries, 1);
        assert_eq!(summary.failed_tries.len(), 1);
        let failed = &summary.failed_tries[0];
        assert_eq!((failed.req, failed.try_), (9, 0));
        assert_eq!(failed.headers_ms, 60_000);
        assert_eq!(failed.wait_ms, 30_000);
        assert_eq!(failed.cause, Some(Cause::NoHeaders));
        assert!(summary.reconciled(), "{summary:?}");
    }

    // ---- T5: unclosed retry wait in an old process ----------------------

    #[test]
    fn t5_unclosed_span_stops_at_proc_exit_and_the_next_process_is_accounted() {
        let supervisor = id(9);
        let a = id(1);
        let b = id(2);
        let dispatch = id(7);
        let mut lines = Vec::new();
        lines.push(TimelineLine::new(Kind::RunStart, supervisor, 0, 0).dispatch(dispatch));
        lines.push(TimelineLine::new(Kind::ProcStart, supervisor, 1, 100).dispatch(dispatch).target(a));
        lines.push(TimelineLine::new(Kind::Boot, a, 2, 100));
        lines.push(
            TimelineLine::new(Kind::Begin, a, 3, 1_000)
                .span(0, Phase::RetryWait)
                .ids(Ids { req: Some(4), try_: Some(0), ..Ids::default() })
                .fields(Fields::failure(Some(429), None)),
        );
        lines.push(
            TimelineLine::new(Kind::ProcExit, supervisor, 4, 2_000)
                .dispatch(dispatch)
                .target(a)
                .outcome(Outcome::Interrupted),
        );
        lines.push(TimelineLine::new(Kind::ProcStart, supervisor, 5, 2_000).dispatch(dispatch).target(b).ids(Ids { cont: Some(1), ..Ids::default() }));
        lines.push(TimelineLine::new(Kind::Boot, b, 6, 2_100));
        let mut child_seq = 7u64;
        tool_span(b, &mut child_seq, 0, None, None, 2_100, 5_100, &mut lines);
        lines.push(TimelineLine::new(Kind::ProcExit, supervisor, 9, 6_000).dispatch(dispatch).target(b).outcome(Outcome::Ok));
        lines.push(TimelineLine::new(Kind::RunEnd, supervisor, 10, 6_000).dispatch(dispatch).outcome(Outcome::Ok));

        let summary = aggregate(&lines);
        assert_eq!(summary.elapsed_ms, 6_000);
        assert_eq!(summary.wall.retry_wait_ms, 1_000, "cut at proc_exit");
        assert_eq!(summary.wall.tool_ms, 3_000);
        let retry = summary.top.iter().find(|t| t.ph == Phase::RetryWait).expect("retry span kept");
        assert!(!retry.closed, "unclosed spans are marked");
        assert_eq!(retry.outcome, Some(Outcome::Interrupted));
        assert_eq!(retry.ms, 1_000);
        assert_eq!(summary.counts.procs, 2);
        assert_eq!(summary.counts.continuations, 1);
        assert!(summary.reconciled(), "{summary:?}");
    }

    // ---- T6: crashed process, torn last line ---------------------------

    #[test]
    fn t6_crash_is_cut_at_proc_exit_and_the_rest_is_crash_gap() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = id(9);
        let a = id(1);
        let dispatch = id(7);
        let mut lines = Vec::new();
        lines.push(TimelineLine::new(Kind::RunStart, supervisor, 0, 0).dispatch(dispatch));
        lines.push(TimelineLine::new(Kind::ProcStart, supervisor, 1, 100).dispatch(dispatch).target(a));
        lines.push(TimelineLine::new(Kind::Boot, a, 2, 100));
        lines.push(TimelineLine::new(Kind::Begin, a, 3, 1_000).span(0, Phase::Tool).tool(ToolKind::Bash));
        lines.push(TimelineLine::new(Kind::ProcExit, supervisor, 4, 5_000).dispatch(dispatch).target(a).outcome(Outcome::Interrupted));
        lines.push(TimelineLine::new(Kind::RunEnd, supervisor, 5, 6_000).dispatch(dispatch).outcome(Outcome::Error));

        // A torn last line on disk must not upset the reader either.
        let mut body: String = lines
            .iter()
            .map(|line| serde_json::to_string(line).unwrap() + "\n")
            .collect();
        body.push_str("{\"v\":1,\"seq\":6,\"proc\":\"00");
        fs::write(dir.path().join(FILE), body).unwrap();

        let read = read_lines(dir.path());
        assert_eq!(read.len(), 6, "the half line is skipped");
        let summary = aggregate(&read);
        assert_eq!(summary.elapsed_ms, 6_000);
        assert_eq!(summary.wall.tool_ms, 4_000);
        let tool = summary.top.iter().find(|t| t.ph == Phase::Tool).expect("tool span");
        assert!(!tool.closed);
        let crash = summary
            .unknown
            .iter()
            .find(|u| u.reason == UnknownReason::CrashGap)
            .expect("run after the crash is unknown");
        assert_eq!(crash.ms, 1_000);
        assert!(summary.reconciled(), "{summary:?}");
    }

    // ---- T9: wall clock regression -------------------------------------

    #[test]
    fn t9_clock_jump_is_unknown_and_never_produces_negative_durations() {
        let supervisor = id(9);
        let a = id(1);
        let dispatch = id(7);
        let mut lines = Vec::new();
        const BASE: u64 = 10_000_000;
        lines.push(TimelineLine::new(Kind::RunStart, supervisor, 0, 0).at(BASE).dispatch(dispatch));
        lines.push(TimelineLine::new(Kind::ProcStart, supervisor, 1, 100).at(BASE).dispatch(dispatch).target(a));
        lines.push(TimelineLine::new(Kind::Boot, a, 2, 0).at(BASE));
        lines.push(TimelineLine::new(Kind::Begin, a, 3, 1_000).at(BASE + 1_000).span(0, Phase::Tool).tool(ToolKind::Bash));
        lines.push(TimelineLine::new(Kind::End, a, 4, 2_000).at(BASE + 2_000).span(0, Phase::Tool).tool(ToolKind::Bash).outcome(Outcome::Ok).from_mono(1_000));
        // The wall clock jumps back an hour while the monotone clock advances.
        lines.push(TimelineLine::new(Kind::Progress, a, 5, 3_000).at(BASE + 2_000 - 3_600_000).span(0, Phase::Tool));
        lines.push(TimelineLine::new(Kind::RunEnd, supervisor, 6, 5_000).at(BASE + 5_000).dispatch(dispatch).outcome(Outcome::Ok));

        let summary = aggregate(&lines);
        assert_eq!(summary.counts.clock_jumps, 1);
        assert_eq!(summary.wall.tool_ms, 1_000, "durations use the monotone clock");
        let jump = summary.unknown.iter().find(|u| u.reason == UnknownReason::ClockJump).expect("clock jump window");
        assert!(jump.ms > 0);
        for span in &summary.top {
            assert!(span.to_ms >= span.from_ms);
        }
        assert!(summary.reconciled(), "{summary:?}");
        assert_eq!(summary.data_quality, DataQuality::Partial);
    }

    // ---- T11: cap and a non-blocking producer --------------------------

    #[test]
    fn t11_cap_stops_detail_keeps_essential_spans_and_never_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let caps = Caps { soft: 4096, hard: 16 * 1024, reserve: 2048 };
        let writer = TimelineWriter::for_tests(dir.path(), caps);
        assert!(writer.active());
        let mut first = true;
        for turn in 0..400u32 {
            let ids = Ids { turn: Some(turn % 7), ..Ids::default() };
            let tool = writer.span(Phase::Tool, ids, Some(ToolKind::Bash));
            if first {
                writer.progress(&tool, Fields { out_bytes: Some(1024), ..Fields::default() });
                first = false;
            }
            let exec = writer.span(Phase::Exec, ids, Some(ToolKind::Bash));
            exec.end(Outcome::Ok, Fields { out_bytes: Some(512), ..Fields::default() });
            tool.end(Outcome::Ok, Fields { out_bytes: Some(2048), ..Fields::default() });
            // Keep the 1024-line queue from filling: only the cap may skip.
            if turn % 16 == 0 {
                drain(&writer);
            }
        }
        drain(&writer);

        let body = fs::read(dir.path().join(FILE)).unwrap();
        let text = String::from_utf8(body.clone()).unwrap();
        let lines: Vec<TimelineLine> = text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
        assert!(body.len() as u64 <= caps.hard + MAX_LINE as u64, "journal stays under the cap: {}", body.len());
        let marker = lines
            .iter()
            .position(|line| line.k == Kind::CapReached)
            .expect("cap_reached marker is written");
        assert!(
            lines[marker + 1..].iter().all(|line| line.k != Kind::Progress),
            "no progress samples after the cap"
        );
        assert!(
            lines[marker + 1..].iter().any(|line| line.k == Kind::Begin && line.ph == Some(Phase::Tool)),
            "important begin lines survive"
        );
        assert!(
            lines[marker + 1..].iter().any(|line| line.k == Kind::End && line.ph == Some(Phase::Tool)),
            "important end lines survive"
        );
        assert!(
            !lines[marker + 1..].iter().any(|line| line.k == Kind::Begin && line.ph == Some(Phase::Exec)),
            "low priority begin lines stop"
        );
        // Finding 9: cap skips are not losses.
        assert!(writer.cap_rejected() > 0, "the cap skipped detail lines");
        assert_eq!(writer.dropped(), 0, "a cap skip is not a queue/disk drop");
        assert_eq!(lines.iter().filter_map(|line| line.dropped).max().unwrap_or(0), 0);
        assert!(
            !aggregate(&lines).unknown.iter().any(|u| u.reason == UnknownReason::Dropped),
            "cap skips never become an `unknown: dropped` reason"
        );
        let mut seqs: Vec<u64> = lines.iter().map(|line| line.seq).collect();
        let written = seqs.len();
        seqs.sort_unstable();
        seqs.dedup();
        assert_eq!(seqs.len(), written, "written lines are never deleted or duplicated");
    }

    /// Finding 2: inside the reserve zone the terminal records the reserve
    /// exists for are admitted even though they carry no `ph`.
    #[test]
    fn t11_reserve_zone_admits_terminal_records_without_a_phase() {
        let caps = Caps { soft: 4096, hard: 16 * 1024, reserve: 2048 };
        let near = caps.hard - caps.reserve + 10;
        let p = id(1);
        for k in [Kind::RunEnd, Kind::ProcExit, Kind::Recovered] {
            let line = TimelineLine::new(k, p, 0, 0);
            assert!(line.ph.is_none());
            assert!(admit(near, true, true, &line, &caps), "{k:?} admitted in the reserve zone");
        }
        let cap = TimelineLine::new(Kind::CapReached, p, 0, 0);
        assert!(admit(near, true, false, &cap, &caps), "cap marker admitted once");
        assert!(!admit(near, true, true, &cap, &caps), "but only once");
        let important_end = TimelineLine::new(Kind::End, p, 0, 0).span(1, Phase::Tool);
        assert!(admit(near, true, true, &important_end, &caps));
        let minor_end = TimelineLine::new(Kind::End, p, 0, 0).span(1, Phase::Exec);
        assert!(!admit(near, true, true, &minor_end, &caps), "low priority end stays out");
        let begin = TimelineLine::new(Kind::Begin, p, 0, 0).span(1, Phase::Tool);
        assert!(!admit(near, true, true, &begin, &caps), "no new begin in the reserve");
        assert!(!admit(caps.hard, true, true, &TimelineLine::new(Kind::RunEnd, p, 0, 0), &caps), "hard cap is absolute");

        // End to end: a run whose journal is in the reserve still ends.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(FILE), vec![b'\n'; usize::try_from(near).unwrap()]).unwrap();
        let writer = TimelineWriter::for_tests(dir.path(), caps);
        let dispatch = writer.begin_run();
        let child = Id::random();
        writer.proc_exit(dispatch, child, Outcome::Ok, None);
        writer.end_run(dispatch, Outcome::Ok);
        drain(&writer);
        let lines = read_lines(dir.path());
        assert!(lines.iter().any(|l| l.k == Kind::ProcExit), "proc_exit survives the reserve: {lines:?}");
        assert!(lines.iter().any(|l| l.k == Kind::RunEnd), "run_end survives the reserve: {lines:?}");
        assert!(!lines.iter().any(|l| l.k == Kind::RunStart), "run_start is not terminal");
    }

    #[test]
    fn t11_full_queue_drops_instead_of_blocking_the_producer() {
        let dir = tempfile::tempdir().unwrap();
        let writer = TimelineWriter::for_tests(dir.path(), Caps::default());
        // Hold the sidecar lock: the writer thread cannot drain the queue.
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.path().join(LOCK))
            .unwrap();
        lock.lock().expect("lock file");
        let started = Instant::now();
        for bytes in 0..3000u64 {
            let span = writer.span(Phase::Tool, Ids::default(), Some(ToolKind::Bash));
            span.end(Outcome::Ok, Fields { out_bytes: Some(bytes), ..Fields::default() });
        }
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(5), "producer blocked for {elapsed:?}");
        assert!(writer.dropped() > 0, "a full queue drops instead of blocking");
        drop(lock);
        let path = dir.path().join(FILE);
        let mut lines = Vec::new();
        for _ in 0..300 {
            let _ = writer.flush();
            lines = read_lines(dir.path());
            if !lines.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!lines.is_empty(), "queued lines are still written");
        assert!(path.exists());
        assert!(
            lines.iter().filter_map(|line| line.dropped).max().unwrap_or(0) > 0,
            "the dropped count reaches the journal"
        );
    }

    // ---- T12: reader offsets -------------------------------------------

    #[test]
    fn t12_reader_reads_only_new_complete_lines() {
        let dir = tempfile::tempdir().unwrap();
        let proc = id(1);
        let path = dir.path().join(FILE);
        let boot = TimelineLine::new(Kind::Boot, proc, 1, 0);
        let begin = TimelineLine::new(Kind::Begin, proc, 2, 10).span(0, Phase::Tool);
        let end = TimelineLine::new(Kind::End, proc, 3, 20).span(0, Phase::Tool).outcome(Outcome::Ok);
        let end_text = serde_json::to_string(&end).unwrap();
        let head = format!(
            "{}\n{}\n{}",
            serde_json::to_string(&boot).unwrap(),
            serde_json::to_string(&begin).unwrap(),
            &end_text[..end_text.len() / 2]
        );
        fs::write(&path, head).unwrap();

        let mut reader = TimelineReader::new(dir.path());
        let first = reader.poll();
        assert_eq!(first.lines.len(), 2, "the half line waits");
        assert_eq!(reader.stamp().last_seq, 2);
        assert!(!first.reset);

        let mut more = end_text[end_text.len() / 2..].to_string();
        more.push('\n');
        more.push_str(&serde_json::to_string(&TimelineLine::new(Kind::Boot, proc, 4, 30)).unwrap());
        more.push('\n');
        OpenOptions::new().append(true).open(&path).unwrap().write_all(more.as_bytes()).unwrap();
        let second = reader.poll();
        assert_eq!(second.lines.len(), 2, "no duplicate, no loss");
        assert_eq!((second.lines[0].seq, second.lines[1].seq), (3, 4));
        assert_eq!(second.skipped, 0);

        // A bad line is skipped, not fatal.
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"not json\n")
            .unwrap();
        let third = reader.poll();
        assert_eq!(third.skipped, 1);
        assert!(third.lines.is_empty());

        // Truncation restarts the read from the beginning.
        fs::write(&path, format!("{}\n", serde_json::to_string(&boot).unwrap())).unwrap();
        let fourth = reader.poll();
        assert!(fourth.reset);
        assert_eq!(fourth.lines.len(), 1);
        assert_eq!(fourth.lines[0].seq, 1);
    }

    // ---- T13: summary cache --------------------------------------------

    #[test]
    fn t13_summary_cache_is_byte_identical_and_recomputed_on_a_stamp_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let proc = id(1);
        let mut seq = 0;
        let mut lines = Vec::new();
        tool_span(proc, &mut seq, 0, Some(1), Some(1), 0, 10_000, &mut lines);
        write_journal(dir.path(), &lines);

        let first = summary(dir.path()).expect("summary");
        let recomputed = aggregate(&read_lines(dir.path()));
        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&recomputed).unwrap(),
            "cache equals a fresh computation"
        );
        let cache = load_summary(dir.path()).expect("cache written");
        assert_eq!(cache.stamp, stamp_of(dir.path()));
        assert!(fs::metadata(dir.path().join(SUMMARY_FILE)).unwrap().len() <= SUMMARY_MAX as u64);

        // A new line invalidates the stamp, so the summary is recomputed.
        tool_span(proc, &mut seq, 1, Some(1), Some(2), 10_000, 25_000, &mut lines);
        write_journal(dir.path(), &lines);
        let second = summary(dir.path()).expect("summary");
        assert_ne!(second.elapsed_ms, first.elapsed_ms, "stale cache is not reused");
        assert_eq!(
            serde_json::to_string(&second).unwrap(),
            serde_json::to_string(&aggregate(&read_lines(dir.path()))).unwrap()
        );

        // A cache with a wrong stamp is ignored as well.
        let mut poisoned = load_summary(dir.path()).expect("cache");
        poisoned.stamp.file_len += 1;
        save_summary(dir.path(), &poisoned).expect("cache rewritten");
        let third = summary(dir.path()).expect("summary");
        assert_eq!(
            serde_json::to_string(&third).unwrap(),
            serde_json::to_string(&aggregate(&read_lines(dir.path()))).unwrap()
        );
    }

    #[test]
    fn t13_legacy_archive_keeps_its_own_semantics() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("worker-timings.json"), r#"{"queue_ms":4200,"execution_ms":58000}"#).unwrap();
        let legacy = legacy_summary(dir.path()).expect("legacy summary");
        assert_eq!(legacy.data_quality, DataQuality::Legacy);
        let totals = legacy.legacy.expect("totals");
        assert_eq!(totals.queue_ms, Some(4200));
        assert_eq!(totals.execution_ms, Some(58_000));
        assert_eq!(legacy.elapsed_ms, 0, "no total is invented");
        assert_eq!(legacy.wall.total_ms(), 0, "no phase is fabricated");
        let from_summary = summary(dir.path()).expect("summary falls back");
        assert_eq!(from_summary.data_quality, DataQuality::Legacy);
    }

    // ---- T15: property test --------------------------------------------

    /// xorshift64: deterministic, no dependency.
    struct Rng(u64);

    impl Rng {
        fn new() -> Self {
            Self(0x9E37_79B9_7F4A_7C15)
        }

        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn upto(&mut self, n: u64) -> u64 {
            if n == 0 {
                0
            } else {
                self.next() % n
            }
        }
    }

    #[test]
    fn t15_wall_plus_unknown_always_equals_elapsed() {
        const PHASES: [Phase; 10] = [
            Phase::Tool,
            Phase::Headers,
            Phase::Body,
            Phase::RetryWait,
            Phase::Pause,
            Phase::Compact,
            Phase::Startup,
            Phase::Queue,
            Phase::Merge,
            Phase::Verify,
        ];
        let mut rng = Rng::new();
        for round in 0..60 {
            let supervisor = id(9);
            let dispatch = id(7);
            let mut seq = 0u64;
            let mut lines = Vec::new();
            lines.push(TimelineLine::new(Kind::RunStart, supervisor, seq, 0).dispatch(dispatch));
            seq += 1;
            let window = 60_000 + rng.upto(60_000);
            let mut cursor = 1_000 + rng.upto(2_000);
            let children = 1 + rng.upto(3);
            for child_index in 0..children {
                let child = id(2 + u8::try_from(child_index).unwrap_or(0));
                lines.push(
                    TimelineLine::new(Kind::ProcStart, supervisor, seq, cursor)
                        .dispatch(dispatch)
                        .target(child)
                        .ids(Ids { cont: Some(u32::try_from(child_index).unwrap_or(0)), ..Ids::default() }),
                );
                seq += 1;
                lines.push(TimelineLine::new(Kind::Boot, child, seq, cursor));
                seq += 1;
                let spans = 1 + rng.upto(6);
                for span_id in 0..spans {
                    let start = cursor + rng.upto(window);
                    let length = 100 + rng.upto(15_000);
                    let phase = PHASES[usize::try_from(rng.upto(PHASES.len() as u64)).unwrap_or(0)];
                    let span_id = u32::try_from(span_id).unwrap_or(0);
                    lines.push(
                        TimelineLine::new(Kind::Begin, child, seq, start)
                            .span(span_id, phase)
                            .ids(Ids { turn: Some(u32::try_from(round).unwrap_or(0)), ..Ids::default() }),
                    );
                    seq += 1;
                    if rng.upto(10) > 0 {
                        lines.push(
                            TimelineLine::new(Kind::End, child, seq, start + length)
                                .span(span_id, phase)
                                .outcome(Outcome::Ok)
                                .from_mono(start),
                        );
                        seq += 1;
                    }
                }
                cursor += window / 2 + rng.upto(window / 2).max(1);
                if rng.upto(3) > 0 {
                    let outcome = if rng.upto(4) == 0 { Outcome::Interrupted } else { Outcome::Ok };
                    lines.push(
                        TimelineLine::new(Kind::ProcExit, supervisor, seq, cursor)
                            .dispatch(dispatch)
                            .target(child)
                            .outcome(outcome),
                    );
                    seq += 1;
                }
            }
            let end = cursor + 1_000 + rng.upto(5_000);
            lines.push(TimelineLine::new(Kind::RunEnd, supervisor, seq, end).dispatch(dispatch).outcome(Outcome::Ok));
            // Order must not matter: shuffle deterministically.
            for i in (1..lines.len()).rev() {
                let j = usize::try_from(rng.upto(u64::try_from(i).unwrap_or(0) + 1)).unwrap_or(0);
                lines.swap(i, j);
            }
            let summary = aggregate(&lines);
            assert!(summary.reconciled(), "round {round}: {summary:?}");
            assert_eq!(summary.wall.total_ms() + summary.unknown_ms, summary.elapsed_ms);
            assert_eq!(summary.elapsed_ms, end, "run_start..run_end is the elapsed span");
            assert!(summary.unknown_ms <= summary.elapsed_ms);
        }
    }

    // ---- T16 / T18: live view ------------------------------------------

    fn live_fixture_with_tool_after_success() -> Vec<TimelineLine> {
        let proc = id(1);
        let mut lines = Vec::new();
        lines.push(TimelineLine::new(Kind::Boot, proc, 0, 0));
        lines.push(TimelineLine::new(Kind::Begin, proc, 1, 100).span(0, Phase::Request).ids(Ids { req: Some(9), ..Ids::default() }));
        lines.push(TimelineLine::new(Kind::Begin, proc, 2, 100).span(1, Phase::Headers).ids(Ids { req: Some(9), try_: Some(0), ..Ids::default() }));
        lines.push(
            TimelineLine::new(Kind::End, proc, 3, 5_000)
                .span(1, Phase::Headers)
                .ids(Ids { req: Some(9), try_: Some(0), ..Ids::default() })
                .outcome(Outcome::Error)
                .fields(Fields::failure(Some(429), None))
                .from_mono(100),
        );
        lines.push(
            TimelineLine::new(Kind::Begin, proc, 4, 5_000)
                .span(2, Phase::RetryWait)
                .ids(Ids { req: Some(9), try_: Some(0), ..Ids::default() })
                .fields(Fields { wait_ms: Some(20_000), status: Some(429), ..Fields::default() }),
        );
        lines.push(
            TimelineLine::new(Kind::End, proc, 5, 25_000)
                .span(2, Phase::RetryWait)
                .ids(Ids { req: Some(9), try_: Some(0), ..Ids::default() })
                .outcome(Outcome::Ok)
                .from_mono(5_000),
        );
        lines.push(TimelineLine::new(Kind::Recovered, proc, 6, 26_000).ids(Ids { req: Some(9), try_: Some(1), ..Ids::default() }));
        lines.push(
            TimelineLine::new(Kind::End, proc, 7, 30_000)
                .span(0, Phase::Request)
                .ids(Ids { req: Some(9), ..Ids::default() })
                .outcome(Outcome::Ok)
                .from_mono(100),
        );
        lines.push(TimelineLine::new(Kind::Begin, proc, 8, 30_000).span(3, Phase::Tool).tool(ToolKind::Bash));
        lines
    }

    #[test]
    fn t16_a_successful_try_clears_the_retry_marker_immediately() {
        let lines = live_fixture_with_tool_after_success();
        // 9.5 minutes later the tool is still running.
        let view = live_view(&lines, 570_000);
        assert_eq!(view.state, LiveState::Tool);
        assert!(view.retry.is_none(), "the retry marker is gone after success");
        assert!(!view.provider_unavailable());
        assert_eq!(view.active.len(), 1);
        assert_eq!(view.active[0].ph, Phase::Tool);
        assert!(view.quiet_ms >= 540_000);
        assert_eq!(view.liveness, Liveness::Alive);
        assert_eq!(view.data_quality, DataQuality::Partial, "the tool span is still open");

        // Without the success record (and without the request ending) the same
        // journal does show the marker.
        let mut stale = lines.clone();
        stale.retain(|line| {
            line.k != Kind::Recovered && !(line.k == Kind::End && line.ph == Some(Phase::Request))
        });
        let stale_view = live_view(&stale, 30_500);
        let retry = stale_view.retry.expect("stale retry marker is visible");
        assert_eq!(retry.status, Some(429));
        assert_eq!(retry.req, 9);
    }

    #[test]
    fn t18_a_retry_from_an_exited_process_is_not_shown() {
        let supervisor = id(9);
        let a = id(1);
        let b = id(2);
        let dispatch = id(7);
        let mut lines = Vec::new();
        lines.push(TimelineLine::new(Kind::RunStart, supervisor, 0, 0).dispatch(dispatch));
        lines.push(TimelineLine::new(Kind::ProcStart, supervisor, 1, 100).dispatch(dispatch).target(a));
        lines.push(TimelineLine::new(Kind::Boot, a, 2, 100));
        lines.push(
            TimelineLine::new(Kind::Begin, a, 3, 1_000)
                .span(0, Phase::RetryWait)
                .ids(Ids { req: Some(3), try_: Some(0), ..Ids::default() })
                .fields(Fields::failure(Some(429), None)),
        );
        lines.push(TimelineLine::new(Kind::ProcExit, supervisor, 4, 5_000).dispatch(dispatch).target(a).outcome(Outcome::Interrupted));
        lines.push(TimelineLine::new(Kind::ProcStart, supervisor, 5, 5_000).dispatch(dispatch).target(b).ids(Ids { cont: Some(1), ..Ids::default() }));
        lines.push(TimelineLine::new(Kind::Boot, b, 6, 5_100));
        lines.push(TimelineLine::new(Kind::Begin, b, 7, 5_100).span(0, Phase::Tool).tool(ToolKind::Bash));

        let view = live_view(&lines, 60_000);
        assert_eq!(view.proc, Some(b));
        assert_eq!(view.state, LiveState::Tool);
        assert!(view.retry.is_none(), "an exited process cannot keep the strip retrying");
        assert!(!view.provider_unavailable());
    }

    #[test]
    fn live_view_reports_no_data_without_lines() {
        let view = live_view(&[], 0);
        assert_eq!(view.state, LiveState::NoData);
        assert_eq!(view.liveness, Liveness::Unknown);
        assert!(view.retry.is_none());
    }

    // ---- privacy --------------------------------------------------------

    /// Every key a serialised line may ever contain: all of them are enums,
    /// numbers or random ids, so no free text can be carried by this API.
    const ALLOWED_KEYS: &[&str] = &[
        "v", "seq", "proc", "at", "mono", "k", "dispatch", "target_proc", "attempt", "cont", "id",
        "parent", "turn", "batch", "req", "try", "call", "job", "corr", "ph", "tool", "outcome",
        "status", "cause", "exit_code", "bytes", "out_bytes", "ttfb_ms", "quiet_ms", "wait_ms",
        "from_mono", "dropped", "anchor_mono",
    ];

    #[test]
    fn privacy_lines_carry_no_free_text() {
        let dir = tempfile::tempdir().unwrap();
        let writer = TimelineWriter::for_tests(dir.path(), Caps::default());
        let secret = ToolKind::from_tool_name("sk-SECRET https://u:p@h /home/x/secret.txt toolu_SECRET");
        assert_eq!(secret, ToolKind::External);
        assert_eq!(ToolKind::from_tool_name("mcp__hidden__tool"), ToolKind::Mcp);
        assert_eq!(ToolKind::from_tool_name("session_recall"), ToolKind::SessionRecall);
        assert_eq!(ToolKind::from_tool_name("bash"), ToolKind::Bash);
        assert_eq!(ToolKind::from_tool_name("job_wait"), ToolKind::JobWait);
        let span = writer.span(Phase::Tool, Ids { req: Some(1), try_: Some(0), ..Ids::default() }, Some(secret));
        span.end(
            Outcome::Error,
            Fields::failure(Some(429), Some(Cause::ConnectionReset)),
        );
        writer.recovered(1, 1);
        writer.boot();
        assert!(writer.flush());

        let raw = fs::read_to_string(dir.path().join(FILE)).unwrap();
        for needle in ["SECRET", "u:p@h", "/home/x", "toolu_", "https://"] {
            assert!(!raw.contains(needle), "{needle} reached the journal: {raw}");
        }
        for line in raw.lines() {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            for key in value.as_object().unwrap().keys() {
                assert!(ALLOWED_KEYS.contains(&key.as_str()), "unexpected field {key}");
            }
        }
    }

    // ---- writer integration --------------------------------------------

    #[test]
    fn writer_records_lifecycle_and_live_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let child = id(3);
        let writer = TimelineWriter::for_dir(dir.path());
        assert!(writer.active());
        let dispatch = writer.begin_run();
        writer.proc_start(dispatch, child, 1, 0);
        let queue = writer.span(Phase::Queue, Ids::default().with_dispatch(dispatch), None);
        queue.end(Outcome::Ok, Fields::default());
        let child_writer = TimelineWriter::for_dir(dir.path());
        child_writer.boot();
        let span = child_writer.span(Phase::Tool, Ids::default().with_tool_call(1, 1), Some(ToolKind::Bash));
        assert!(span.active());
        span.end(Outcome::Ok, Fields { out_bytes: Some(4096), ..Fields::default() });
        writer.proc_exit(dispatch, child, Outcome::Ok, Some(0));
        writer.end_run(dispatch, Outcome::Ok);
        writer.flush();
        child_writer.flush();

        let lines = read_lines(dir.path());
        assert!(lines.iter().any(|line| line.k == Kind::RunStart && line.dispatch == Some(dispatch)));
        assert!(lines.iter().any(|line| line.k == Kind::ProcStart && line.target_proc == Some(child)));
        assert!(lines.iter().any(|line| line.k == Kind::Boot));
        assert!(lines.iter().any(|line| line.k == Kind::Begin && line.ph == Some(Phase::Tool)));
        assert!(lines.iter().any(|line| line.k == Kind::End && line.ph == Some(Phase::Tool)));
        let mut seqs: Vec<u64> = lines.iter().filter(|l| l.proc == child).map(|l| l.seq).collect();
        let count = seqs.len();
        seqs.sort_unstable();
        seqs.dedup();
        assert_eq!(seqs.len(), count, "seq is unique per writer");

        let summary = aggregate(&lines);
        assert_eq!(summary.dispatch, Some(dispatch));
        assert_eq!(summary.counts.tools, 1);
        assert!(summary.elapsed_ms > 0 || summary.reconciled());
    }

    /// Finding 4: a child's snapshot is on the child's clock. Its heartbeat
    /// age is projected through the reducer's axes, a snapshot from another
    /// process (or an unplaceable one) never overwrites the projected value,
    /// and the supervisor's writer never publishes `timeline.live`.
    #[test]
    fn live_snapshot_heartbeat_is_not_computed_across_clock_axes() {
        const UPTIME: u64 = 3_600_000;
        const WALL: u64 = 1_700_000_000_000;
        let sup = id(9);
        let child = id(1);
        let d = id(7);
        let lines = vec![
            TimelineLine::new(Kind::RunStart, sup, 0, UPTIME).at(WALL).dispatch(d),
            TimelineLine::new(Kind::ProcStart, sup, 1, UPTIME + 100).at(WALL + 100).dispatch(d).target(child),
            TimelineLine::new(Kind::Boot, child, 0, 0).at(WALL + 100),
            TimelineLine::new(Kind::Begin, child, 1, 1_000).at(WALL + 1_100).span(0, Phase::Tool).tool(ToolKind::Bash),
        ];
        let now = UPTIME + 100 + 40_000;
        let mut view = live_view(&lines, now);
        assert_eq!(view.heartbeat_age_ms, 39_000, "{view:?}");
        let snapshot = |proc: Id, mono: u64| LiveSnapshot {
            v: VERSION, proc, seq: 9, at: WALL + 100 + mono, mono, dispatch: Some(d),
            attempt: None, cont: None, active: Vec::new(), counters: LiveCounters::default(),
        };
        let projection = Projection::new(&lines);
        // The child's 15 s heartbeat at its mono 30 000 = supervisor 3 630 100.
        view.apply_snapshot(&snapshot(child, 30_000), &projection, now);
        assert_eq!(view.heartbeat_age_ms, 10_000, "projected onto the supervisor axis");
        // A snapshot written by another process never inflates or replaces it.
        view.apply_snapshot(&snapshot(sup, 5), &projection, now);
        assert_eq!(view.heartbeat_age_ms, 10_000);
        let stranger = id(3);
        view.apply_snapshot(&snapshot(stranger, 5), &projection, now);
        assert_eq!(view.heartbeat_age_ms, 10_000);
        // An older child snapshot cannot make the heartbeat look older.
        view.apply_snapshot(&snapshot(child, 2_000), &projection, now);
        assert_eq!(view.heartbeat_age_ms, 10_000);

        // Only the worker's own writer owns the live file.
        let dir = tempfile::tempdir().unwrap();
        let supervisor = TimelineWriter::start(dir.path().to_path_buf());
        let dispatch = supervisor.begin_run();
        supervisor.proc_start(dispatch, child, 1, 0);
        drain(&supervisor);
        std::thread::sleep(Duration::from_millis(50));
        assert!(!dir.path().join(LIVE_FILE).exists(), "the supervisor never publishes timeline.live");
        let worker = TimelineWriter::start_seeded(dir.path().to_path_buf(), Caps::default(), Some((Some(child), Some(dispatch))), true);
        worker.boot();
        drain(&worker);
        // Generous: the publish happens on the writer thread, which a
        // loaded test machine can delay well past a second.
        for _ in 0..500 {
            if dir.path().join(LIVE_FILE).exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let text = fs::read_to_string(dir.path().join(LIVE_FILE)).expect("the worker publishes the snapshot");
        let snap: LiveSnapshot = serde_json::from_str(&text).unwrap();
        assert_eq!(snap.proc, child, "the snapshot is the child's");
    }

    /// Finding 17: `anchor_mono` places a child exactly on the supervisor's
    /// axis (relative to the supervisor's own anchor, so the axis stays the
    /// supervisor's `mono`), and an anchor from another boot is ignored in
    /// favour of the wall-clock fallback.
    #[test]
    fn anchor_mono_places_a_child_relative_to_the_supervisor() {
        let sup = id(9);
        let child = id(1);
        let d = id(7);
        // Supervisor: mono 3 600 000 ↔ shared 10 000 000. Child booted
        // 100 ms after proc_start: its mono 0 ↔ shared 10 000 100. The wall
        // clock is deliberately 2 s off for the child (NTP step) — the
        // anchor wins.
        let mut sup_start = TimelineLine::new(Kind::RunStart, sup, 0, 3_600_000).at(1_000_000).dispatch(d);
        sup_start.anchor_mono = Some(10_000_000);
        let mut boot = TimelineLine::new(Kind::Boot, child, 0, 0).at(1_000_000 + 100 + 2_000);
        boot.anchor_mono = Some(10_000_100);
        let lines = vec![
            sup_start.clone(),
            TimelineLine::new(Kind::ProcStart, sup, 1, 3_600_000).at(1_000_000).dispatch(d).target(child),
            boot.clone(),
        ];
        let p = Projection::new(&lines);
        assert_eq!(p.mono(sup, 3_600_000), Some(3_600_000), "the supervisor axis is unchanged");
        assert_eq!(p.mono(child, 0), Some(3_600_100), "exact placement from the shared clock");

        // Another boot: the shared clock restarted, so the anchor is far
        // from the wall estimate and the wall fallback is used instead.
        let mut stale = boot;
        stale.anchor_mono = Some(5);
        let lines = vec![
            sup_start,
            TimelineLine::new(Kind::ProcStart, sup, 1, 3_600_000).at(1_000_000).dispatch(d).target(child),
            stale,
        ];
        let p = Projection::new(&lines);
        assert_eq!(p.mono(child, 0), Some(3_600_000 + 2_100), "wall-clock fallback");
    }

    /// Finding 13: a steady trickle of lines republishes `timeline.live` at
    /// most once per LIVE_INTERVAL, not once per burst.
    #[test]
    fn live_snapshot_is_throttled_to_the_live_interval() {
        let dir = tempfile::tempdir().unwrap();
        let worker = TimelineWriter::start_seeded(dir.path().to_path_buf(), Caps::default(), None, true);
        worker.boot();
        let started = Instant::now();
        // ~1.2 s of one span every 20 ms: ~60 separate bursts.
        while started.elapsed() < Duration::from_millis(1200) {
            let span = worker.span(Phase::Tool, Ids::default(), Some(ToolKind::Read));
            span.end(Outcome::Ok, Fields::default());
            std::thread::sleep(Duration::from_millis(20));
        }
        drain(&worker);
        let writes = worker.inner.as_ref().unwrap().live_writes.load(Ordering::Relaxed);
        assert!(writes >= 1, "the snapshot is still published");
        assert!(writes <= 3, "at most one replace per second of trickle, got {writes}");
    }

    /// Findings 11 and 28: sealing a torn tail takes the sidecar lock and
    /// appends, so a concurrent writer holding the lock is never clobbered;
    /// every record goes out with its newline.
    #[test]
    fn seal_torn_tail_waits_for_the_lock_and_appends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        fs::write(&path, b"{\"half\":").unwrap();
        let lock = OpenOptions::new().create(true).write(true).truncate(false).open(dir.path().join(LOCK)).unwrap();
        lock.lock().unwrap();
        let sealer = {
            let path = path.clone();
            std::thread::spawn(move || seal_torn_tail(&path))
        };
        std::thread::sleep(Duration::from_millis(100));
        // While we hold the lock the other "process" completes its line.
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"1}\n").unwrap();
        drop(f);
        assert!(!sealer.is_finished(), "the seal waits for the lock");
        drop(lock);
        sealer.join().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{\"half\":1}\n", "nothing was clobbered or added");

        // A torn tail with nobody writing gets exactly one newline at the end.
        fs::write(&path, b"{\"a\":1}\n{\"torn").unwrap();
        seal_torn_tail(&path);
        assert_eq!(fs::read(&path).unwrap(), b"{\"a\":1}\n{\"torn\n");

        // Records written by the writer always end in a newline.
        let writer = TimelineWriter::start(dir.path().to_path_buf());
        writer.boot();
        drain(&writer);
        let body = fs::read(&path).unwrap();
        assert_eq!(body.last(), Some(&b'\n'));
    }

    /// Finding 14: a cached `for_dir` writer whose run ended and that no
    /// caller still holds evicts itself (its thread exits), and a later
    /// lookup starts afresh. A writer someone still holds is never evicted.
    #[test]
    fn idle_for_dir_writer_evicts_itself_after_run_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let writer = TimelineWriter::for_dir(&path);
        let weak = Arc::downgrade(writer.inner.as_ref().unwrap());
        let d = writer.begin_run();
        writer.end_run(d, Outcome::Ok);
        drain(&writer);
        // Held by a caller well past the quiet period: still cached.
        std::thread::sleep(EVICT_AFTER_END * 4);
        assert!(dir_writers().contains_key(&path), "a live handle pins the writer");
        drop(writer);
        let mut gone = false;
        for _ in 0..300 {
            if weak.upgrade().is_none() {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(gone, "the unused writer's thread exited and released it");
        assert!(!dir_writers().contains_key(&path));
        let again = TimelineWriter::for_dir(&path);
        assert!(again.active());
        // Same process identity, seq continues: a late merge span stays on the
        // axis the first `run_start` placed.
        again.span(Phase::Merge, Ids::default().with_dispatch(d), None).end(Outcome::Ok, Fields::default());
        drain(&again);
        let lines = read_lines(dir.path());
        assert!(lines.iter().any(|l| l.k == Kind::RunEnd), "the tail was written");
        let procs: HashSet<Id> = lines.iter().map(|l| l.proc).collect();
        assert_eq!(procs.len(), 1, "one supervisor identity across the eviction");
        let mut seqs: Vec<u64> = lines.iter().map(|l| l.seq).collect();
        let n = seqs.len();
        seqs.sort_unstable();
        seqs.dedup();
        assert_eq!(seqs.len(), n, "(proc, seq) stays unique");
    }

    /// Finding 22: `request_drain` never blocks, even with the lock held
    /// by another process; `flush_async` waits on the blocking pool.
    #[test]
    fn request_drain_does_not_wait_for_a_locked_writer() {
        let dir = tempfile::tempdir().unwrap();
        let writer = TimelineWriter::start(dir.path().to_path_buf());
        let lock = OpenOptions::new().create(true).write(true).truncate(false).open(dir.path().join(LOCK)).unwrap();
        lock.lock().unwrap();
        writer.begin_run();
        let t = Instant::now();
        writer.request_drain();
        assert!(t.elapsed() < Duration::from_millis(100));
        drop(lock);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        assert!(rt.block_on(writer.flush_async()));
        assert!(read_lines(dir.path()).iter().any(|l| l.k == Kind::RunStart));
    }

    /// Finding 15: without `run_end`, coverage is the last trusted timestamp
    /// minus t0 — an observed lower bound, not the whole window.
    #[test]
    fn coverage_is_the_last_trusted_time_without_run_end() {
        let sup = id(9);
        let a = id(1);
        let d = id(7);
        let mut lines = vec![
            TimelineLine::new(Kind::RunStart, sup, 0, 0).dispatch(d),
            TimelineLine::new(Kind::ProcStart, sup, 1, 100).dispatch(d).target(a),
            TimelineLine::new(Kind::Boot, a, 2, 100),
        ];
        let mut seq = 3;
        tool_span(a, &mut seq, 0, None, None, 1_000, 4_000, &mut lines);
        lines.push(TimelineLine::new(Kind::Progress, sup, seq, 9_000));
        let summary = aggregate(&lines);
        assert_eq!(summary.elapsed_ms, 9_000);
        assert_eq!(summary.coverage_ms, 9_000, "the supervisor's last line is trusted");
        assert!(summary.reconciled());

        // Drop the supervisor tail. `a`'s wall clock then steps back while its
        // monotone clock advances: a conflicted child's lines do not count.
        lines.pop();
        lines.push(TimelineLine::new(Kind::Progress, a, seq, 8_000).at(0));
        let summary = aggregate(&lines);
        assert_eq!(summary.elapsed_ms, 8_000);
        assert!(summary.coverage_ms < summary.elapsed_ms, "{summary:?}");
        assert_eq!(summary.coverage_ms, 100, "only the supervisor's lines remain trusted");

        // With run_end the cut is the whole window.
        lines.push(TimelineLine::new(Kind::RunEnd, sup, seq + 1, 10_000).dispatch(d).outcome(Outcome::Ok));
        let summary = aggregate(&lines);
        assert_eq!(summary.coverage_ms, summary.elapsed_ms);
    }

    /// Finding 27: an errored child the supervisor restarts in the same
    /// dispatch (auto-continue) leaves a `between_procs` gap, not a crash.
    #[test]
    fn auto_continue_gap_is_between_procs_not_crash_gap() {
        let sup = id(9);
        let a = id(1);
        let b = id(2);
        let d = id(7);
        let lines = vec![
            TimelineLine::new(Kind::RunStart, sup, 0, 0).dispatch(d),
            TimelineLine::new(Kind::ProcStart, sup, 1, 0).dispatch(d).target(a),
            TimelineLine::new(Kind::Boot, a, 0, 0),
            TimelineLine::new(Kind::ProcExit, sup, 2, 2_000).dispatch(d).target(a).outcome(Outcome::Error),
            TimelineLine::new(Kind::ProcStart, sup, 3, 5_000).dispatch(d).target(b).ids(Ids { cont: Some(1), ..Ids::default() }),
            TimelineLine::new(Kind::Boot, b, 0, 5_000),
            TimelineLine::new(Kind::ProcExit, sup, 4, 7_000).dispatch(d).target(b).outcome(Outcome::Ok),
            TimelineLine::new(Kind::RunEnd, sup, 5, 7_000).dispatch(d).outcome(Outcome::Ok),
        ];
        let summary = aggregate(&lines);
        assert!(summary.reconciled(), "{summary:?}");
        assert!(!summary.unknown.iter().any(|u| u.reason == UnknownReason::CrashGap), "{summary:?}");
        let between = summary.unknown.iter().find(|u| u.reason == UnknownReason::BetweenProcs).expect("between_procs gap");
        assert_eq!(between.ms, 3_000);

        // Without a restart, an errored exit still leaves a crash gap.
        let mut crashed = lines[..4].to_vec();
        crashed.push(TimelineLine::new(Kind::RunEnd, sup, 5, 7_000).dispatch(d).outcome(Outcome::Error));
        let summary = aggregate(&crashed);
        assert!(summary.unknown.iter().any(|u| u.reason == UnknownReason::CrashGap && u.ms == 5_000), "{summary:?}");
    }

    #[test]
    fn inactive_writer_is_a_cheap_no_op() {
        let writer = TimelineWriter::default();
        assert!(!writer.active());
        assert_eq!(writer.next_req(), 0);
        assert_eq!(writer.next_turn(), 0);
        let span = writer.span(Phase::Tool, Ids::default(), None);
        assert!(!span.active());
        span.end(Outcome::Ok, Fields::default());
        assert!(writer.flush(), "an inactive writer is trivially drained");
        assert_eq!(writer.dropped(), 0);
    }

    #[test]
    fn tool_name_mapping_covers_the_fixed_enum() {
        for (name, expected) in [
            ("bash", ToolKind::Bash),
            ("read", ToolKind::Read),
            ("write", ToolKind::Write),
            ("edit", ToolKind::Edit),
            ("find", ToolKind::Find),
            ("grep", ToolKind::Grep),
            ("ls", ToolKind::Ls),
            ("agent", ToolKind::Agent),
            ("job_start", ToolKind::JobStart),
            ("job_output", ToolKind::JobOutput),
            ("job_wait", ToolKind::JobWait),
            ("job_cancel", ToolKind::JobCancel),
            ("job_list", ToolKind::JobList),
            ("mcp__server__tool", ToolKind::Mcp),
            ("plugin.thing", ToolKind::External),
        ] {
            assert_eq!(ToolKind::from_tool_name(name), expected, "{name}");
        }
        assert_eq!(ToolKind::Bash.label(), "bash");
    }

    /// The completed-request marker is cleared on read and ignores `req 0`
    /// (outside a worker), so the loop can only name a request that
    /// completed during the round it observed.
    #[test]
    fn completed_request_marker_is_take_once() {
        let _ = take_completed_request();
        request_completed(0);
        assert_eq!(take_completed_request(), None);
        request_completed(4);
        request_completed(5);
        assert_eq!(take_completed_request(), Some(5));
        assert_eq!(take_completed_request(), None);
    }

    #[test]
    fn request_ids_allocate_req_once_and_try_per_attempt() {
        let request = RequestIds { req: 9, try_: 0 };
        assert_eq!(request.ids().req, Some(9));
        assert_eq!(request.ids().try_, Some(0));
        let mut request = request;
        let second = request.retry();
        assert_eq!((second.req, second.try_), (Some(9), Some(1)));
        assert_eq!(request.try_, 1);
        let scoped = request.with(Ids::new().with_turn(3));
        assert_eq!((scoped.req, scoped.try_, scoped.turn), (Some(9), Some(1), Some(3)));
    }

    // ---- end-to-end through the hook API (child process + supervisor) ----

    /// Set in the re-executed child only, so one `#[test]` can play both the
    /// worker (hooks through `global()`, which adopts `PROC_ENV` /
    /// `DISPATCH_ENV`) and the supervisor (`for_dir`).
    const CHILD_SIDE: &str = "NANOPI_TIMELINE_TEST_CHILD";

    /// A synthetic worker turn written exactly as the hook points write it:
    /// `boot` → `turn` → one request with a failed try, a retry wait and a
    /// successful retry → one `bash` tool (with an `exec` child and output
    /// progress) → one `read` tool that fails.
    fn hook_sequence() {
        let millis = |n: u64| std::thread::sleep(Duration::from_millis(n));
        boot();
        let turn = next_turn();
        let turn_ids = Ids::new().with_turn(turn);
        let turn_span = span(Phase::Turn, turn_ids);

        // ── provider: one request, two tries ─────────────────────────
        let mut request = RequestIds::next();
        let request_span = span(Phase::Request, request.with(turn_ids));
        // try 0: headers arrived, but the response was a 429.
        let failed_headers = span(Phase::Headers, request.with(turn_ids));
        millis(5);
        failed_headers.end(Outcome::Ok, Fields { status: Some(429), ..Fields::default() });
        // The retry wait carries the failing try's diagnostic (exactly what
        // `provider::timeline::retry_wait` writes).
        let wait = span(Phase::RetryWait, request.with(turn_ids));
        millis(10);
        wait.end(
            Outcome::Ok,
            Fields { wait_ms: Some(10), status: Some(429), ..Fields::default() },
        );
        request.retry();
        // try 1: headers, body with progress, and the request recovered.
        let headers = span(Phase::Headers, request.with(turn_ids));
        millis(5);
        headers.end(Outcome::Ok, Fields { status: Some(200), ..Fields::default() });
        let body = span(Phase::Body, request.with(turn_ids));
        millis(15);
        progress(&body, Fields { bytes: Some(48 * 1024), ..Fields::default() });
        body.end(Outcome::Ok, Fields { bytes: Some(48 * 1024), ..Fields::default() });
        recovered(request.req, request.try_);
        request_span.ok();

        // ── agent loop: one batch, two tools ─────────────────────────
        let batch = next_batch();
        let bash_ids = Ids::new().with_turn(turn).with_tool_call(next_call(), batch);
        let bash = span_tool(Phase::Tool, bash_ids, ToolKind::Bash);
        let exec = span_tool(Phase::Exec, bash_ids, ToolKind::Bash);
        millis(20);
        progress(&bash, Fields { out_bytes: Some(1024), ..Fields::default() });
        exec.ok();
        bash.end(Outcome::Ok, Fields { out_bytes: Some(1024), ..Fields::default() });

        let read_ids = Ids::new().with_turn(turn).with_tool_call(next_call(), batch);
        let read = span_tool(Phase::Tool, read_ids, ToolKind::Read);
        millis(5);
        read.failed(Fields::default());
        millis(5);
        turn_span.ok();
        assert!(drain_bounded(&TimelineWriter::global()), "child writer drained");
    }

    /// Two processes, one journal: the supervisor's `run_start` / `queue` /
    /// `startup` / `proc_start` / `proc_exit` / `run_end` around a child that
    /// writes through the hook API. The reducer must reconcile the result.
    #[test]
    fn hooks_provider_and_tool_sequence_aggregates_and_reconciles() {
        if std::env::var_os(CHILD_SIDE).is_some() {
            hook_sequence();
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let supervisor = TimelineWriter::for_dir(dir.path());
        let dispatch = supervisor.begin_run();

        // Queue: the permit wait before the child exists.
        let queue_from = mono_now();
        std::thread::sleep(Duration::from_millis(5));
        let ids = Ids::new().with_dispatch(dispatch);
        supervisor.complete_span(Phase::Queue, ids, queue_from, mono_now(), Outcome::Ok, Fields::default());

        let child = Id::random();
        // The supervisor writes the process boundary before spawning, exactly
        // as `run_body` does.
        supervisor.proc_start(dispatch, child, 1, 0);
        let startup_from = mono_now();
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "agent::worker_timeline::tests::hooks_provider_and_tool_sequence_aggregates_and_reconciles", "--nocapture"])
            .env(DIR_ENV, dir.path())
            .env(CHILD_SIDE, "1")
            .env(PROC_ENV, child.to_hex())
            .env(DISPATCH_ENV, dispatch.to_hex())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output()
            .expect("child runs");
        assert!(
            status.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        // The child adopted the identity the supervisor handed over, so the
        // `proc_start`/`proc_exit` pair is the child's own key.
        supervisor.complete_span(Phase::Startup, ids, startup_from, mono_now(), Outcome::Ok, Fields::default());
        let merge_from = mono_now();
        std::thread::sleep(Duration::from_millis(5));
        supervisor.complete_span(Phase::Merge, ids, merge_from, mono_now(), Outcome::Ok, Fields::default());
        supervisor.proc_exit(dispatch, child, Outcome::Ok, Some(0));
        supervisor.end_run(dispatch, Outcome::Ok);
        assert!(drain_bounded(&supervisor), "supervisor writer drained");

        let lines = read_lines(dir.path());
        let summary = aggregate(&lines);

        // Reconciled: every millisecond of the dispatch is a bucket or unknown.
        assert!(summary.reconciled(), "{summary:?}");
        assert_eq!(summary.wall.total_ms() + summary.unknown_ms, summary.elapsed_ms);
        assert_eq!(summary.elapsed_ms, summary.coverage_ms);
        assert_eq!(summary.data_quality, DataQuality::Complete, "{summary:?}");
        assert_eq!(summary.counts.dropped, 0);

        // Both sides of one execution landed in the same dispatch.
        assert_eq!(summary.dispatch, Some(dispatch));
        assert_eq!(summary.counts.procs, 1, "one child process");
        assert!(lines.iter().any(|l| l.proc == child && l.k == Kind::Boot), "child adopted PROC_ENV");
        let strays: Vec<&TimelineLine> = lines
            .iter()
            .filter(|l| l.k != Kind::RunStart && l.k != Kind::RunEnd && l.dispatch != Some(dispatch))
            .collect();
        assert!(strays.is_empty(), "every line belongs to the dispatch: {strays:#?}");

        // The provider sequence is split exactly as the design's buckets are.
        assert!(summary.wall.headers_ms > 0, "{summary:?}");
        assert!(summary.wall.body_ms > 0, "{summary:?}");
        assert!(summary.wall.retry_wait_ms >= 10, "{summary:?}");
        assert_eq!(summary.counts.requests, 1);
        assert_eq!(summary.counts.retries, 1);
        assert_eq!(summary.failed_tries.len(), 1);
        assert_eq!(summary.failed_tries[0].status, Some(429));
        assert!(summary.failed_tries[0].wait_ms >= 10);

        // ... and the tools.
        assert_eq!(summary.counts.tools, 2);
        assert_eq!(summary.counts.turns, 1);
        assert!(summary.wall.tool_ms >= 25, "{summary:?}");
        assert!(summary.tools.cumulative_ms >= summary.wall.tool_ms);
        assert_eq!(summary.tools.groups.len(), 2);
        assert!(summary.tools.groups.iter().any(|g| g.tool == ToolKind::Bash && g.spans == 1));
        assert!(summary.tools.groups.iter().any(|g| g.tool == ToolKind::Read));
        assert_eq!(summary.tools.batches.len(), 1, "one batch number for the batch");
        let bash = summary
            .top
            .iter()
            .find(|t| t.tool == Some(ToolKind::Bash))
            .expect("the bash tool is among the longest spans");
        assert_eq!(bash.call, Some(1));
        assert_eq!(bash.batch, Some(1));
        assert_eq!(bash.out_bytes, Some(1024));

        // Supervisor stages are accounted, not unknown.
        assert!(summary.wall.queue_ms > 0, "{summary:?}");
        assert!(summary.wall.merge_ms > 0, "{summary:?}");

        // The summary cache round-trips and matches the recomputation.
        let cached = crate::agent::worker_timeline::summary(dir.path()).expect("summary written");
        assert_eq!(cached.elapsed_ms, summary.elapsed_ms);
        assert_eq!(cached.wall, summary.wall);
    }

    #[test]
    fn ids_round_trip_as_hex() {
        let id = Id::random();
        let hex = id.to_hex();
        assert_eq!(hex.len(), 32);
        assert_eq!(Id::from_hex(&hex), Some(id));
        assert_eq!(Id::from_hex("zz"), None);
        assert_ne!(id, Id::random());
        assert_eq!(id.short().len(), 4);
    }
}
