//! Identity, event model (`TimelineLine`) and the monotonic clock (design §1.2).

use super::*;

// Identity
// ---------------------------------------------------------------------------

/// Random 128-bit identifier (`proc`, `dispatch`, `job`, `corr`).
///
/// Serialised as 32 lowercase hex chars. Random, never a PID, a file maximum
/// or a `--continue` counter (design §1.2).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id(pub(super) [u8; 16]);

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
        !matches!(
            self,
            Self::Turn | Self::Request | Self::Proc | Self::Exec | Self::Job
        )
    }

    /// Priority for the sweep line: lower wins (design §5.1).
    pub(super) fn priority(self) -> u8 {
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
    pub(super) fn important(self) -> bool {
        matches!(
            self,
            Self::Pause | Self::RetryWait | Self::Tool | Self::Headers | Self::Body | Self::Compact
        )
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
    /// Input tokens of a completed request (`request` end only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_tok: Option<u64>,
    /// Output tokens of a completed request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_tok: Option<u64>,
    /// Cache-read input tokens of a completed request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tok: Option<u64>,
    /// Cache-write input tokens of a completed request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tok: Option<u64>,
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
            in_tok: None,
            out_tok: None,
            cache_read_tok: None,
            cache_write_tok: None,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_tok: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_tok: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tok: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tok: Option<u64>,
}

impl Fields {
    /// Token counts of a completed request; a zero count is treated as
    /// unreported and left unset.
    pub fn usage(usage: &crate::event::Usage) -> Self {
        let n = |v: u32| (v > 0).then_some(u64::from(v));
        Self {
            in_tok: n(usage.input_tokens),
            out_tok: n(usage.output_tokens),
            cache_read_tok: n(usage.cache_read_tokens),
            cache_write_tok: n(usage.cache_write_tokens),
            ..Self::default()
        }
    }

    /// A `wait_ms` for a retry/cooldown span.
    pub fn wait(wait_ms: u64) -> Self {
        Self {
            wait_ms: Some(wait_ms),
            ..Self::default()
        }
    }

    /// A failure described by an HTTP status and/or a closed cause.
    pub fn failure(status: Option<u16>, cause: Option<Cause>) -> Self {
        Self {
            status,
            cause,
            ..Self::default()
        }
    }

    pub(super) fn apply(self, line: &mut TimelineLine) {
        line.bytes = self.bytes;
        line.out_bytes = self.out_bytes;
        line.ttfb_ms = self.ttfb_ms;
        line.quiet_ms = self.quiet_ms;
        line.wait_ms = self.wait_ms;
        line.exit_code = self.exit_code;
        line.status = self.status;
        line.cause = self.cause;
        line.in_tok = self.in_tok;
        line.out_tok = self.out_tok;
        line.cache_read_tok = self.cache_read_tok;
        line.cache_write_tok = self.cache_write_tok;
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

    pub(super) fn apply(self, line: &mut TimelineLine) {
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
pub(super) fn adopted_identity() -> Option<(Option<Id>, Option<Id>)> {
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

pub(super) fn clock_base() -> Instant {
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
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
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
