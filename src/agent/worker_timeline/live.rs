//! Live projection of a running worker (design §1.3, §2.2).

use super::*;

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
        matches!(
            self,
            Self::Finished | Self::Failed | Self::Stopped | Self::Interrupted
        )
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
    #[cfg(test)]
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
    pub fn apply_snapshot(
        &mut self,
        snapshot: &LiveSnapshot,
        projection: &Projection,
        now_mono: u64,
    ) {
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

pub(super) fn terminal_state(outcome: Option<Outcome>) -> LiveState {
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
    let supervisor = all
        .iter()
        .find(|r| r.line.k == Kind::RunStart)
        .map(|r| r.line.proc);

    // Which process is live: a child that was started but has not booted yet
    // wins, then the youngest `boot`.
    let last_boot = all
        .iter()
        .rev()
        .find(|r| r.line.k == Kind::Boot)
        .map(|r| (r.line.proc, r.mono));
    let last_start = all
        .iter()
        .rev()
        .find(|r| r.line.k == Kind::ProcStart)
        .and_then(|r| r.line.target_proc.map(|target| (target, r.mono)));
    let (current, pending_start) = match (last_boot, last_start) {
        (Some((proc, mono)), Some((target, started))) if started >= mono => {
            (Some(target), Some(target) != Some(proc))
        }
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
                && (r.line.k == Kind::ProcStart
                    || (r.line.k == Kind::Begin && r.line.ph == Some(Phase::RetryWait)))
                && r.line.cont.is_some()
        })
        .or(last_proc_start)
        .and_then(|r| r.line.cont);
    view.clock_jump = current.is_some_and(|proc| axes.conflicted.contains(&proc));

    view.has_worker = all.iter().any(|r| {
        r.line.k == Kind::Boot || (r.line.k == Kind::ProcStart && r.line.target_proc.is_some())
    });
    // Every process the supervisor has seen exit. Their unclosed spans are
    // history (cut at the exit by the reducer), never live: an
    // auto-continuation must not inherit the old child's open headers/body.
    let exited_procs: std::collections::HashSet<Id> = all
        .iter()
        .filter(|r| r.line.k == Kind::ProcExit)
        .filter_map(|r| r.line.target_proc)
        .collect();
    let exit_at = current.and_then(|proc| {
        all.iter()
            .filter(|r| r.line.k == Kind::ProcExit && r.line.target_proc == Some(proc))
            .map(|r| r.mono)
            .max()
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
        let live_proc =
            current.is_none_or(|proc| span.proc == proc) && !exited_procs.contains(&span.proc);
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
            quiet_ms: Some(age(
                now,
                span.quiet_from.unwrap_or(span.start).max(span.start),
            )),
            wait_ms: span.wait_ms,
        });
        if !span.closed {
            view.data_quality = DataQuality::Partial;
        }
    }
    view.active.sort_by(|a, b| b.ms.cmp(&a.ms));

    let open = |phase: Phase, proc: Option<Id>| {
        spans.iter().any(|s| {
            s.end.is_none()
                && s.ph == phase
                && proc.is_none_or(|want| s.proc == want)
                && !exited_procs.contains(&s.proc)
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
    let steps: std::collections::BTreeSet<u8> = lines
        .iter()
        .filter(|l| l.k == Kind::Step)
        .filter_map(|l| l.step)
        .filter(|&n| (1..=crate::agent::brief::PLAN_MAX_STEPS as u8).contains(&n))
        .collect();
    view.steps_done = steps.len() as u64;
    let last_step = all
        .iter()
        .filter(|r| r.line.k == Kind::Step)
        .map(|r| r.mono)
        .max();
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
            Kind::End
                if matches!(r.line.ph, Some(Phase::Tool | Phase::Exec | Phase::Job))
                    && r.line.out_bytes.unwrap_or(0) > 0 =>
            {
                Some(r.mono)
            }
            _ => None,
        })
        .max();
    view.output_age_ms = age(now, output.unwrap_or(start));
    view
}

/// Non-negative difference on the projected axis.
pub(super) fn age(now: i64, then: i64) -> u64 {
    u64::try_from((now - then).max(0)).unwrap_or(0)
}

/// Lines that count as progress (design §1.3): known boundaries, body *content* bytes,
/// tool output growth. A body sample without `bytes` (heartbeats only,
/// finding 5) is liveness, not progress.
pub(super) fn progress_evidence(line: &TimelineLine) -> bool {
    match line.k {
        Kind::Boot | Kind::RunStart | Kind::Recovered | Kind::Step => true,
        Kind::Begin | Kind::End => true,
        Kind::Progress => line.bytes.is_some() || line.out_bytes.is_some(),
        _ => false,
    }
}
