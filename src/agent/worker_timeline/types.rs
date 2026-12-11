//! Reducer output types (design §1.3, §5.1).

use super::*;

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
    pub(super) fn add(&mut self, phase: Phase, ms: u64) {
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
