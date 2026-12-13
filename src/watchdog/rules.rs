//! Deterministic watchdog rules (design §3.2): the rule catalog, its
//! thresholds and the pure `evaluate` over one agent's evidence.

use super::baseline::BASELINE_MIN_CALLS;

/// Stable rule names (design §3.2). Messages are built from these, numbers
/// and fixed enums only, and never say stuck, hung or deadlock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rule {
    StreamSilence,
    HeadersSlow,
    ToolOverrun,
    ToolSilent,
    SameFailingCall,
    EditFailures,
    RetryStorm,
    HeartbeatLostAlive,
    ProcessDead,
    NoProgress,
    StepStalled,
    StepOverdue,
    StepsUnreported,
    UnknownHigh,
}

impl Rule {
    pub fn label(self) -> &'static str {
        match self {
            Self::StreamSilence => "stream_silence",
            Self::HeadersSlow => "headers_slow",
            Self::ToolOverrun => "tool_overrun",
            Self::ToolSilent => "tool_silent",
            Self::SameFailingCall => "same_failing_call",
            Self::EditFailures => "edit_failures",
            Self::RetryStorm => "retry_storm",
            Self::HeartbeatLostAlive => "heartbeat_lost_alive",
            Self::ProcessDead => "process_dead",
            Self::NoProgress => "no_progress",
            Self::StepStalled => "step_stalled",
            Self::StepOverdue => "step_overdue",
            Self::StepsUnreported => "steps_unreported",
            Self::UnknownHigh => "unknown_high",
        }
    }
}

/// Severity (design §3.2). Warnings are yellow in the scrollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warn,
}

/// One watchdog finding. Memory only: the message is rendered from the rule,
/// the numbers, fixed enums and tool class; never the full command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub rule: Rule,
    pub severity: Severity,
    /// Agent id the finding is about (used in messages).
    pub agent: String,
    /// Dispatch the finding belongs to (hex id of the live view's dispatch).
    /// Empty when unknown; the notifier then uses its scan group.
    pub dispatch: String,
    /// Dedup scope within the dispatch (design §3.1): the span, request or
    /// job lane the finding is about, else the agent id.
    pub scope: String,
    /// Observed value and threshold, with their unit: `ms`, `count` or `pct`.
    pub observed: u64,
    pub threshold: u64,
    pub unit: Unit,
    /// Rendered message: `a3: …`, from fixed templates only.
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Ms,
    Count,
    Pct,
}

/// Thresholds (design §3.2). Every field can be overridden in `[watchdog]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thresholds {
    /// Stream silence floor. The design's threshold is
    /// `max(60 s, 0.5 × NANOPI_STREAM_IDLE_TIMEOUT_SECS)`; the idle-timeout term
    /// is applied by [`stream_silence_threshold`], not stored here.
    pub stream_silence_ms: u64,
    pub headers_slow_ms: u64,
    /// Cold-start overrun thresholds (no baseline yet): 30 min bash/job, 5 min others.
    pub tool_overrun_cold_bash_ms: u64,
    pub tool_overrun_cold_other_ms: u64,
    pub tool_overrun_min_ms: u64,
    pub tool_silent_ms: u64,
    pub same_failing_calls: u64,
    pub edit_failures: u64,
    pub retry_storm_count: u64,
    pub retry_storm_wait_ms: u64,
    pub retry_storm_cont: u64,
    pub heartbeat_lost_ms: u64,
    pub no_progress_ms: u64,
    /// `step_overdue`: hard limit for one plan step (default 30 min).
    pub step_max_ms: u64,
    pub unknown_pct: u64,
    pub unknown_min_ms: u64,
}

impl Default for Thresholds {
    /// The design defaults, read from the one source of truth in `config`.
    fn default() -> Self {
        Self::from_config(&crate::config::WatchdogConfig::default())
    }
}

impl Thresholds {
    /// Thresholds from the resolved `[watchdog]` policy.
    pub fn from_config(c: &crate::config::WatchdogConfig) -> Self {
        Self {
            stream_silence_ms: c.stream_silence_ms,
            headers_slow_ms: c.headers_slow_ms,
            tool_overrun_cold_bash_ms: c.tool_overrun_cold_bash_ms,
            tool_overrun_cold_other_ms: c.tool_overrun_cold_other_ms,
            tool_overrun_min_ms: c.tool_overrun_min_ms,
            tool_silent_ms: c.tool_silent_ms,
            same_failing_calls: c.same_failing_calls,
            edit_failures: c.edit_failures,
            retry_storm_count: c.retry_storm_count,
            retry_storm_wait_ms: c.retry_storm_wait_ms,
            retry_storm_cont: c.retry_storm_continuations,
            heartbeat_lost_ms: c.heartbeat_lost_ms,
            no_progress_ms: c.no_progress_ms,
            step_max_ms: c.step_max_ms,
            unknown_pct: c.unknown_pct,
            unknown_min_ms: c.unknown_min_ms,
        }
    }
}

/// Input to the rules for one agent. Built from `LiveView` plus journal-derived
/// counters; every field is a number, an enum or an id (design §1.3).
#[derive(Debug, Clone, Default)]
pub struct Evidence {
    pub agent: String,
    pub view: Option<crate::agent::worker_timeline::LiveView>,
    /// Consecutive `error` outcomes of the same argument fingerprint (in memory).
    pub same_call_failures: u64,
    /// Consecutive `edit`/`write` errors with no success between.
    pub edit_failures: u64,
    /// `retry_wait` records in the last 10 min of the current process.
    pub retries_10m: u64,
    /// Summed planned retry waits in the same window.
    pub retry_wait_ms: u64,
    /// Continuation count of the current dispatch.
    pub continuations: u64,
    /// Unknown share from the reconciled summary, when one exists.
    pub unknown_pct: Option<f64>,
    pub unknown_ms: u64,
    pub coverage_ms: u64,
    /// What the local baseline knows about the active tool's class (calls
    /// and moving average). `None` or under [`BASELINE_MIN_CALLS`] calls:
    /// cold start.
    pub tool_expect: Option<super::baseline::ToolExpect>,
    /// Whether the active tool produced output since its last `begin`.
    pub tool_has_output: bool,
    /// Heartbeat during a clock jump: suppresses heartbeat rules.
    pub clock_jump: bool,
    /// The agent's archived `report.md` front matter already names a terminal
    /// state (`done`, `failed`, …): the run ended normally even if the
    /// registry has not caught up yet, so `process_dead` must not fire.
    pub report_terminal: bool,
    /// The worker's event log (`events.jsonl`) says an auto-continuation was
    /// scheduled and its wait (plus a grace) has not elapsed: the dead child
    /// is about to be replaced, not lost.
    pub auto_continuing: bool,
    /// Step count of the archived `plan.json`; `None` without a valid plan.
    pub planned_steps: Option<u64>,
}

/// Expected time for the first step, before any step gives a pace.
pub const STEP_FIRST_EXPECT_MS: u64 = 15 * 60_000;
/// `step_stalled` never fires before this long without a step.
pub const STEP_STALLED_FLOOR_MS: u64 = 20 * 60_000;

/// `step_stalled` threshold: `max(expected step × 3, 20 min)`, where the
/// expected step is elapsed ÷ completed steps (15 min before the first).
pub fn step_stalled_threshold(elapsed_ms: u64, steps_done: u64) -> u64 {
    let expected = if steps_done == 0 { STEP_FIRST_EXPECT_MS } else { elapsed_ms / steps_done };
    expected.saturating_mul(3).max(STEP_STALLED_FLOOR_MS)
}

/// `steps_unreported` for an agent that has ended: fewer submitted steps
/// than planned is info. Pure; the caller decides the agent is terminal.
pub fn steps_unreported(agent: &str, view: Option<&crate::agent::worker_timeline::LiveView>, done: u64, total: u64) -> Option<Finding> {
    (done < total).then(|| Finding {
        rule: Rule::StepsUnreported,
        severity: Severity::Info,
        agent: agent.to_string(),
        dispatch: view.and_then(|v| v.dispatch).map(|d| d.to_hex()).unwrap_or_default(),
        scope: agent.to_string(),
        observed: done,
        threshold: total,
        unit: Unit::Count,
        message: render(agent, crate::agent::brief::steps_unreported(done, total)),
    })
}

/// How long the worker must stay dead, with no continuation pending and no
/// final report, before `process_dead` fires. Covers the supervisor's
/// wind-down and the gap before an auto-continuation writes its `proc_start`.
pub const PROCESS_DEAD_GRACE_MS: u64 = 30_000;

/// Overrun thresholds for a class with a baseline (design §3.2): info
/// past `max(avg × 3, avg + 2 min)`, warn past `max(avg × 6, avg + 10 min)`.
pub fn overrun_limits(avg_ms: u64) -> (u64, u64) {
    let info = avg_ms.saturating_mul(3).max(avg_ms.saturating_add(120_000));
    let warn = avg_ms.saturating_mul(6).max(avg_ms.saturating_add(600_000));
    (info, warn)
}

/// `tool_overrun` for an active tool of `ms` (already past the minimum).
/// Cold start (fewer than [`BASELINE_MIN_CALLS`] recorded calls): 30 min
/// for bash/jobs, 5 min for other tools, warn unless output is growing.
/// With a baseline: info past the info limit; warn past the warn limit
/// only while the tool prints nothing. `(severity, limit, message)`.
fn overrun(e: &Evidence, t: &Thresholds, kind: &str, ms: u64) -> Option<(Severity, u64, String)> {
    // Waiting tools (`job_wait`, `job_output`) take as long as the job they
    // wait on: a baseline of their own call durations says nothing, so they
    // always use the same cold-start limit as bash.
    let expect = e.tool_expect.as_ref().filter(|_| !matches!(kind, "job_wait" | "job_output"));
    let label = expect.map_or_else(|| kind.to_string(), |x| crate::mode::agents_strip::display_safe(&x.class));
    match expect.filter(|x| x.calls >= BASELINE_MIN_CALLS) {
        Some(x) => {
            let (info, warn) = overrun_limits(x.avg_ms);
            if ms <= info {
                return None;
            }
            let (severity, limit) = if ms > warn && !e.tool_has_output { (Severity::Warn, warn) } else { (Severity::Info, info) };
            Some((severity, limit, format!("{label} running {}, usually ~{}", format_hms(ms), format_hms(x.avg_ms))))
        }
        None => {
            let limit = if is_command_class(kind) { t.tool_overrun_cold_bash_ms } else { t.tool_overrun_cold_other_ms };
            if ms <= limit {
                return None;
            }
            // Output progress lowers the severity one step, as §3.2 says.
            let severity = if e.tool_has_output { Severity::Info } else { Severity::Warn };
            Some((severity, limit, if let Some(x) = expect.filter(|x| x.known()) {
                format!("{label} running {}, usually ~{} (cold-start limit {})", format_hms(ms), format_hms(x.avg_ms), format_hms(limit))
            } else {
                format!("{label} running {}, no baseline yet (limit {})", format_hms(ms), format_hms(limit))
            }))
        }
    }
}

/// Tool classes that run or wait on a shell command: `bash`, background
/// `job_start`, and the waiting tools `job_wait` / `job_output` (which may
/// block for as long as the job runs). They share the cold-start bash limit.
fn is_command_class(kind: &str) -> bool {
    matches!(kind, "bash" | "job_start" | "job_wait" | "job_output")
}

/// A rendered line with its numbers. Templates are fixed; nothing else is in them.
fn render(agent: &str, body: String) -> String {
    format!("{agent}: {body}")
}

/// The `stream_silence` threshold (design §3.2): half the adapter's idle
/// timeout, never under the configured floor. `idle_secs` is the value of
/// `NANOPI_STREAM_IDLE_TIMEOUT_SECS` when it is set.
pub fn stream_silence_threshold(floor_ms: u64, idle_secs: Option<u64>) -> u64 {
    idle_secs.map_or(floor_ms, |s| floor_ms.max(s.saturating_mul(500)))
}

/// Evaluate every rule against `e`. Pure: no clock, no I/O. Thresholds come
/// from `t`. Returns the findings that are over threshold, in rule order.
pub fn evaluate(e: &Evidence, t: &Thresholds) -> Vec<Finding> {
    use crate::agent::worker_timeline::{LiveState, Liveness, Phase};
    let mut out = Vec::new();
    let Some(v) = e.view.as_ref() else { return out };
    let agent = e.agent.as_str();
    // Dedup key parts (finding 21): the real dispatch id, and a scope per
    // span / request / job lane so two overruns in one agent stay apart.
    let dispatch = v.dispatch.map(|d| d.to_hex()).unwrap_or_default();
    let proc = v.proc.map(|p| p.short()).unwrap_or_default();
    let span_scope = |s: &crate::agent::worker_timeline::LiveSpan| format!("{agent}/{proc}/{}:{}", s.ph.label(), s.id);
    let mut push = |rule, severity, observed, threshold, unit, scope: String, message: String| {
        out.push(Finding { rule, severity, agent: agent.to_string(), dispatch: dispatch.clone(), scope, observed, threshold, unit, message });
    };

    // A queued agent (only the supervisor has written; no worker process
    // started or booted yet) has nothing to judge: no findings.
    // Nothing is reported for it at all: no worker means no counters either.
    if !v.has_worker {
        return out;
    }

    // stream_silence: an open body whose content progress is old.
    if let Some(body) = v.active.iter().find(|s| s.ph == Phase::Body) {
        if v.progress_age_ms >= t.stream_silence_ms {
            let severity = if v.progress_age_ms >= 2 * t.stream_silence_ms { Severity::Warn } else { Severity::Info };
            push(Rule::StreamSilence, severity, v.progress_age_ms, t.stream_silence_ms, Unit::Ms, span_scope(body),
                render(agent, format!("response stream quiet {}", format_hms(v.progress_age_ms))));
        }
    }

    // headers_slow: an open headers wait over the threshold.
    if let Some(h) = v.active.iter().find(|s| s.ph == Phase::Headers) {
        if h.ms >= t.headers_slow_ms {
            let try_no = h.try_.unwrap_or(0);
            // Deduplicated per agent, not per request span: a slow provider
            // makes every request slow and is one condition. Always info.
            push(Rule::HeadersSlow, Severity::Info, h.ms, t.headers_slow_ms, Unit::Ms, agent.to_string(),
                render(agent, format!("waiting {} for response headers (try {try_no})", format_hms(h.ms))));
        }
    }

    // tool_overrun / tool_silent / no_progress use the active tool or job.
    let tool = super::baseline::active_tool(v);
    if let Some(tool) = tool {
        let class = if tool.ph == Phase::Job { "bash" } else { tool.tool.map_or("tool", |k| k.label()) };
        if tool.ms >= t.tool_overrun_min_ms.max(120_000) {
            if let Some((severity, limit, message)) = overrun(e, t, class, tool.ms) {
                push(Rule::ToolOverrun, severity, tool.ms, limit, Unit::Ms, span_scope(tool), render(agent, message));
            }
        }
        // tool_silent: bash/job only, process alive, long quiet.
        if matches!(class, "bash" | "job_start") && v.liveness == Liveness::Alive && v.quiet_ms >= t.tool_silent_ms {
            let severity = if v.quiet_ms >= 2 * t.tool_silent_ms { Severity::Warn } else { Severity::Info };
            push(Rule::ToolSilent, severity, v.quiet_ms, t.tool_silent_ms, Unit::Ms, span_scope(tool),
                render(agent, format!("{class} has printed nothing for {} (process alive)", format_hms(v.quiet_ms))));
        }
    }

    // no_progress: long silence on content with healthy heartbeats, outside
    // waits that have their own rules. A long tool already reports itself.
    let waiting = matches!(v.state, LiveState::Paused | LiveState::RetryWait | LiveState::Continuing)
        || v.active.iter().any(|s| s.ph == Phase::Pause);
    let heartbeat_ok = v.heartbeat_age_ms < t.heartbeat_lost_ms;
    if !waiting && tool.is_none() && heartbeat_ok && v.progress_age_ms >= t.no_progress_ms {
        let severity = if v.progress_age_ms >= 2 * t.no_progress_ms { Severity::Warn } else { Severity::Info };
        push(Rule::NoProgress, severity, v.progress_age_ms, t.no_progress_ms, Unit::Ms, format!("{agent}/{proc}"),
            render(agent, format!("no progress for {} (heartbeats normal, phase: {})", format_hms(v.progress_age_ms), v.state.label())));
    }

    // step_stalled: no plan step submitted for much longer than this
    // agent's own pace. Always info: the hard limit is step_overdue.
    // step_overdue: the current step has run past `step_max_ms`. Warn, so
    // the orchestrator stops, re-plans and redispatches; scoped per step so
    // the notifier announces each step once.
    if let Some(total) = e.planned_steps.filter(|&n| v.steps_done < n) {
        let in_gap = e.auto_continuing || matches!(v.state, LiveState::Queued | LiveState::Starting);
        let running = v.liveness == Liveness::Alive && !waiting && !in_gap;
        let limit = step_stalled_threshold(v.elapsed_ms, v.steps_done);
        if running && v.step_age_ms > limit {
            push(Rule::StepStalled, Severity::Info, v.step_age_ms, limit, Unit::Ms, agent.to_string(),
                render(agent, format!("no plan step submitted for {} ({}/{total} done, limit {})",
                    format_hms(v.step_age_ms), v.steps_done, format_hms(limit))));
        }
        if running && t.step_max_ms > 0 && v.step_age_ms > t.step_max_ms {
            let step = v.steps_done + 1;
            push(Rule::StepOverdue, Severity::Warn, v.step_age_ms, t.step_max_ms, Unit::Ms, format!("{agent}/step{step}"),
                render(agent, format!("step {step}/{total} running {}m (limit {}m) — stop it, review the brief, \
                    split the remaining work into smaller steps and redispatch",
                    v.step_age_ms / 60_000, t.step_max_ms / 60_000)));
        }
    }

    // heartbeat_lost_alive: the supervisor's handle says alive but the
    // heartbeat is old. A clock jump suppresses it (design §3.2).
    let clock_jump = e.clock_jump || v.clock_jump;
    if v.liveness == Liveness::Alive && v.heartbeat_age_ms > t.heartbeat_lost_ms && !clock_jump {
        push(Rule::HeartbeatLostAlive, Severity::Warn, v.heartbeat_age_ms, t.heartbeat_lost_ms, Unit::Ms, format!("{agent}/{proc}"),
            render(agent, format!("no heartbeat for {} but the process is alive", format_hms(v.heartbeat_age_ms))));
    }

    // process_dead: the handle is dead while the registry still says live.
    // Not while a continuation is pending (supervisor cooldown or retry
    // wait), not once report.md names a terminal state, and only after the
    // exit is PROCESS_DEAD_GRACE_MS old — which also covers the short gap
    // before an auto-continuation writes the next `proc_start` (that makes
    // the new child current, and the view alive again).
    // A dead child that already had a worker and is now back in the queue
    // (`Queued`, waiting for a permit) is the same continuation, and so is
    // an auto-continue the worker's event log announced that is still due.
    let continuing = matches!(v.state, LiveState::Continuing | LiveState::RetryWait | LiveState::Queued | LiveState::Starting)
        || e.auto_continuing;
    let dead_ms = v.exited_ms.unwrap_or(0);
    if v.liveness == Liveness::Dead && !v.state.is_terminal() && !continuing && !e.report_terminal && dead_ms >= PROCESS_DEAD_GRACE_MS {
        push(Rule::ProcessDead, Severity::Warn, 0, 0, Unit::Count, format!("{agent}/{proc}"),
            render(agent, "worker process exited without a final state".into()));
    }
    drop(push);
    push_counters(e, t, agent, &dispatch, &mut out);
    out
}

/// The counter rules (failing calls, edit failures, retry storm, unknown
/// share): they need no heartbeat, so they also run for a queued agent.
fn push_counters(e: &Evidence, t: &Thresholds, agent: &str, dispatch: &str, out: &mut Vec<Finding>) {
    let Some(v) = e.view.as_ref() else { return };
    let mut push = |rule, severity, observed, threshold, unit, scope: String, message: String| {
        out.push(Finding { rule, severity, agent: agent.to_string(), dispatch: dispatch.to_string(), scope, observed, threshold, unit, message });
    };

    // same_failing_call: a fingerprint failed `same_failing_calls` times in a row.
    if e.same_call_failures >= t.same_failing_calls {
        push(Rule::SameFailingCall, Severity::Warn, e.same_call_failures, t.same_failing_calls, Unit::Count, agent.to_string(),
            render(agent, format!("the same tool call failed {} times in a row", e.same_call_failures)));
    }

    // edit_failures: consecutive edit/write errors.
    if e.edit_failures >= t.edit_failures {
        push(Rule::EditFailures, Severity::Warn, e.edit_failures, t.edit_failures, Unit::Count, agent.to_string(),
            render(agent, format!("{} edit/write failures in a row", e.edit_failures)));
    }

    // retry_storm: many retries, long cumulative wait, or repeated
    // continuations. The message carries the measured numbers and says which
    // limit was crossed, so a reader can tell why it fired.
    let by_count = e.retries_10m >= t.retry_storm_count;
    let by_wait = e.retry_wait_ms >= t.retry_storm_wait_ms;
    let by_cont = e.continuations >= t.retry_storm_cont;
    if (by_count || by_wait || by_cont) && v.retry.is_some() {
        let mut why = Vec::new();
        if by_count {
            why.push(format!("retries {} >= {}", e.retries_10m, t.retry_storm_count));
        }
        if by_wait {
            why.push(format!("waiting {} >= {}", format_hms(e.retry_wait_ms), format_hms(t.retry_storm_wait_ms)));
        }
        if by_cont {
            why.push(format!("continuations {} >= {}", e.continuations, t.retry_storm_cont));
        }
        // The dedup value follows the first limit crossed, in the unit of
        // that limit, so a doubling means the same thing the message says.
        let (observed, threshold, unit) = if by_count {
            (e.retries_10m, t.retry_storm_count, Unit::Count)
        } else if by_wait {
            (e.retry_wait_ms, t.retry_storm_wait_ms, Unit::Ms)
        } else {
            (e.continuations, t.retry_storm_cont, Unit::Count)
        };
        push(Rule::RetryStorm, Severity::Warn, observed, threshold, unit, agent.to_string(),
            render(agent, format!(
                "retry_storm ({}): {} provider retries in 10m, {} waiting in total, {} auto-continuations",
                why.join(", "), e.retries_10m, format_hms(e.retry_wait_ms), e.continuations)));
    }

    // unknown_high: too much of the elapsed time is unaccounted for.
    if let Some(pct) = e.unknown_pct {
        if pct > t.unknown_pct as f64 && e.unknown_ms >= t.unknown_min_ms && e.coverage_ms >= 600_000 {
            push(Rule::UnknownHigh, Severity::Info, pct.round() as u64, t.unknown_pct, Unit::Pct, agent.to_string(),
                render(agent, format!("{}% of elapsed time is unaccounted", pct.round() as u64)));
        }
    }
}

/// `1h02m`, `3m05s`, `42s` for finding messages (same shape as the strip).
pub fn format_hms(ms: u64) -> String {
    crate::util::duration::hms(ms / 1000)
}

#[cfg(test)]
pub(super) mod tests {
    //! Design §3 (M3): T21 each rule trigger and just-below fixture, T25
    //! heartbeat alive/dead.
    use super::*;
    use crate::agent::worker_timeline::{
        live_view, Fields, Id, Ids, Kind, Liveness, Outcome, Phase, TimelineLine, ToolKind,
    };
    use crate::watchdog::evidence::retry_counters;

    pub(crate) fn id(n: u8) -> Id {
        let mut bytes = [0u8; 16];
        bytes[0] = n;
        bytes[15] = n;
        Id::from_hex(&bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()).unwrap()
    }

    pub(crate) fn ev(view: crate::agent::worker_timeline::LiveView) -> Evidence {
        Evidence { agent: "a3".into(), view: Some(view), ..Evidence::default() }
    }

    fn run(e: &Evidence) -> Vec<Rule> {
        evaluate(e, &Thresholds::default()).into_iter().map(|f| f.rule).collect()
    }

    /// A live process with one open span, nothing else.
    pub(crate) fn open_span(ph: Phase, tool: Option<ToolKind>, started: u64) -> Vec<TimelineLine> {
        let p = id(1);
        let mut begin = TimelineLine::new(Kind::Begin, p, 2, started).span(0, ph);
        if let Some(t) = tool {
            begin = begin.tool(t);
        }
        vec![TimelineLine::new(Kind::Boot, p, 1, 0), begin]
    }

    // ---- T21 rules ----

    /// Design §3.2: stream_silence is max(60 s, 0.5 × the idle timeout).
    #[test]
    fn stream_silence_threshold_takes_half_the_idle_timeout_above_the_floor() {
        assert_eq!(stream_silence_threshold(60_000, None), 60_000, "no env: the floor");
        assert_eq!(stream_silence_threshold(60_000, Some(60)), 60_000, "30 s is under the floor");
        assert_eq!(stream_silence_threshold(60_000, Some(240)), 120_000, "half of 240 s");
    }

    /// Design §3.2: output progress lowers tool_overrun from warn to info.
    #[test]
    fn tool_overrun_is_info_when_output_is_growing_and_warn_when_silent() {
        let bash = open_span(Phase::Tool, Some(ToolKind::Bash), 0);
        let view = live_view(&bash, 31 * 60_000);
        let silent = Evidence { agent: "a3".into(), view: Some(view.clone()), ..Evidence::default() };
        let f = evaluate(&silent, &Thresholds::default());
        let over = f.iter().find(|x| x.rule == Rule::ToolOverrun).expect("over the cold-start limit");
        assert_eq!(over.severity, Severity::Warn);
        let growing = Evidence { tool_has_output: true, ..silent };
        let f = evaluate(&growing, &Thresholds::default());
        let over = f.iter().find(|x| x.rule == Rule::ToolOverrun).expect("still over the limit");
        assert_eq!(over.severity, Severity::Info, "growing output lowers the severity");
    }

    #[test]
    fn stream_silence_fires_at_threshold_and_not_just_below() {
        let p = id(1);
        let body = vec![
            TimelineLine::new(Kind::Boot, p, 1, 0),
            TimelineLine::new(Kind::Begin, p, 2, 0).span(0, Phase::Body),
            TimelineLine::new(Kind::Progress, p, 3, 1_000).span(0, Phase::Body).fields(Fields { bytes: Some(1), ..Fields::default() }),
        ];
        // progress_age = now - 1000 ms. Threshold 60 s.
        let below = live_view(&body, 1_000 + 59_999);
        assert!(!run(&ev(below)).contains(&Rule::StreamSilence));
        let at = live_view(&body, 1_000 + 60_000);
        assert!(run(&ev(at)).contains(&Rule::StreamSilence));
    }

    /// Finding 5: heartbeat-only samples (no `bytes`, only `quiet_ms`) keep
    /// the process looking alive but do not reset content progress, so a
    /// server that pings every few seconds still trips `stream_silence`. A
    /// byte sample is dated at its last content byte (`mono - quiet_ms`).
    #[test]
    fn stream_silence_fires_through_sse_heartbeats() {
        let p = id(1);
        let mut body = vec![
            TimelineLine::new(Kind::Boot, p, 1, 0),
            TimelineLine::new(Kind::Begin, p, 2, 0).span(0, Phase::Body),
            TimelineLine::new(Kind::Progress, p, 3, 1_000).span(0, Phase::Body).fields(Fields { bytes: Some(10), quiet_ms: Some(0), ..Fields::default() }),
        ];
        // Pings every 30 s for 90 s: liveness samples, no content.
        for (i, at) in [31_000u64, 61_000, 91_000].into_iter().enumerate() {
            body.push(TimelineLine::new(Kind::Progress, p, 4 + i as u64, at).span(0, Phase::Body)
                .fields(Fields { quiet_ms: Some(at - 1_000), ..Fields::default() }));
        }
        let view = live_view(&body, 91_000);
        assert_eq!(view.heartbeat_age_ms, 0, "pings keep the heartbeat fresh");
        assert_eq!(view.progress_age_ms, 90_000, "but not content progress");
        assert!(run(&ev(view.clone())).contains(&Rule::StreamSilence));
        assert_eq!(view.active[0].quiet_ms, Some(90_000), "per-span quiet since the last content byte");
        // A rate-limited byte sample written late is dated at its last byte.
        body.push(TimelineLine::new(Kind::Progress, p, 9, 95_000).span(0, Phase::Body)
            .fields(Fields { bytes: Some(20), quiet_ms: Some(4_000), ..Fields::default() }));
        let view = live_view(&body, 95_000);
        assert_eq!(view.progress_age_ms, 4_000);
        assert!(!run(&ev(view)).contains(&Rule::StreamSilence));
    }

    #[test]
    fn headers_slow_fires_at_threshold_and_not_just_below() {
        let lines = open_span(Phase::Headers, None, 0);
        assert!(!run(&ev(live_view(&lines, 44_999))).contains(&Rule::HeadersSlow));
        assert!(run(&ev(live_view(&lines, 45_000))).contains(&Rule::HeadersSlow));
    }

    /// Finding 7: with the shipped defaults the rule is reachable — it fires
    /// while a `headers` span is still inside the adapters' header timeout.
    #[test]
    fn headers_slow_default_fires_before_the_header_timeout() {
        let cap = crate::provider::HEADER_TIMEOUT.as_millis() as u64;
        let lines = open_span(Phase::Headers, None, 0);
        assert!(run(&ev(live_view(&lines, cap - 1))).contains(&Rule::HeadersSlow));
    }

    /// Rule 2: headers_slow is keyed per agent, not per request span, and
    /// is always info.
    #[test]
    fn headers_slow_scope_is_the_agent_for_every_request() {
        let p = id(1);
        let mut lines = vec![
            TimelineLine::new(Kind::Boot, p, 1, 0),
            TimelineLine::new(Kind::Begin, p, 2, 0).span(0, Phase::Headers).ids(Ids { req: Some(1), ..Ids::default() }),
        ];
        let first = evaluate(&ev(live_view(&lines, 50_000)), &Thresholds::default());
        let a = first.iter().find(|f| f.rule == Rule::HeadersSlow).expect("slow").clone();
        lines.push(TimelineLine::new(Kind::End, p, 3, 55_000).span(0, Phase::Headers).outcome(Outcome::Ok));
        lines.push(TimelineLine::new(Kind::Begin, p, 4, 60_000).span(1, Phase::Headers).ids(Ids { req: Some(2), ..Ids::default() }));
        let second = evaluate(&ev(live_view(&lines, 60_000 + 50_000 * 10)), &Thresholds::default());
        let b = second.iter().find(|f| f.rule == Rule::HeadersSlow).expect("slow again").clone();
        assert_eq!(a.scope, "a3");
        assert_eq!(a.scope, b.scope, "one key per agent");
        assert_eq!(a.severity, Severity::Info);
        assert_eq!(b.severity, Severity::Info, "never escalates, however long");
    }

    /// Rule 5: after an auto-continuation the exited child's unclosed
    /// headers/body spans are not active, so neither headers_slow nor
    /// stream_silence reports them — during the cooldown or after the new boot.
    #[test]
    fn spans_of_an_exited_process_are_not_active_after_a_continuation() {
        let sup = id(9);
        let old = id(1);
        let new = id(2);
        let d = id(7);
        let mut lines = vec![
            TimelineLine::new(Kind::RunStart, sup, 0, 0).dispatch(d),
            TimelineLine::new(Kind::ProcStart, sup, 1, 0).dispatch(d).target(old),
            TimelineLine::new(Kind::Boot, old, 0, 0),
            TimelineLine::new(Kind::Begin, old, 1, 1_000).span(3, Phase::Headers).ids(Ids { req: Some(1), ..Ids::default() }),
            TimelineLine::new(Kind::Begin, old, 2, 1_000).span(4, Phase::Body).ids(Ids { req: Some(2), ..Ids::default() }),
            TimelineLine::new(Kind::ProcExit, sup, 2, 2_000).dispatch(d).target(old).outcome(Outcome::Interrupted),
            TimelineLine::new(Kind::Begin, sup, 3, 2_000).span(8, Phase::RetryWait).dispatch(d)
                .ids(Ids { cont: Some(1), ..Ids::default() }).fields(Fields { wait_ms: Some(30_000), ..Fields::default() }),
        ];
        let cooling = live_view(&lines, 25_000);
        assert!(cooling.active.is_empty(), "the old child's spans are history: {:?}", cooling.active);
        lines.push(TimelineLine::new(Kind::End, sup, 4, 32_000).span(8, Phase::RetryWait).dispatch(d).outcome(Outcome::Ok));
        lines.push(TimelineLine::new(Kind::ProcStart, sup, 5, 32_000).dispatch(d).target(new));
        lines.push(TimelineLine::new(Kind::Boot, new, 0, 32_000));
        lines.push(TimelineLine::new(Kind::Progress, new, 1, 32_000 + 170_000));
        let view = live_view(&lines, 32_000 + 170_000);
        assert!(view.active.iter().all(|s| !matches!(s.ph, Phase::Headers | Phase::Body)), "{:?}", view.active);
        assert_eq!(view.proc, Some(new));
        let rules = run(&ev(view));
        assert!(!rules.contains(&Rule::HeadersSlow), "{rules:?}");
        assert!(!rules.contains(&Rule::StreamSilence), "{rules:?}");
    }

    #[test]
    fn tool_overrun_uses_the_cold_start_threshold_and_needs_two_minutes() {
        // bash: 30 min cold start.
        let bash = open_span(Phase::Tool, Some(ToolKind::Bash), 0);
        assert!(!run(&ev(live_view(&bash, 30 * 60_000))).contains(&Rule::ToolOverrun));
        assert!(run(&ev(live_view(&bash, 30 * 60_000 + 1))).contains(&Rule::ToolOverrun));
        // read: 5 min cold start.
        let read = open_span(Phase::Tool, Some(ToolKind::Read), 0);
        assert!(!run(&ev(live_view(&read, 5 * 60_000))).contains(&Rule::ToolOverrun));
        assert!(run(&ev(live_view(&read, 5 * 60_000 + 1))).contains(&Rule::ToolOverrun));
        let mut t = Thresholds { tool_overrun_min_ms: 0, tool_overrun_cold_other_ms: 0, ..Thresholds::default() };
        fn overrun_at(read: &[TimelineLine], ms: u64, t: &Thresholds) -> bool {
            evaluate(&ev(live_view(read, ms)), t).iter().any(|f| f.rule == Rule::ToolOverrun)
        }
        assert!(!overrun_at(&read, 119_999, &t));
        assert!(overrun_at(&read, 120_000, &t));
        t.tool_overrun_min_ms = 180_000;
        assert!(!overrun_at(&read, 120_000, &t));
    }

    fn expect(class: &str, calls: u64, avg_ms: u64) -> Option<crate::watchdog::baseline::ToolExpect> {
        Some(crate::watchdog::baseline::ToolExpect { class: class.into(), calls, avg_ms })
    }

    fn overrun_of(e: &Evidence) -> Option<Finding> {
        evaluate(e, &Thresholds::default()).into_iter().find(|f| f.rule == Rule::ToolOverrun)
    }

    /// Fewer than five recorded calls is still cold start (30 min for bash).
    #[test]
    fn tool_overrun_stays_cold_start_under_five_calls() {
        let bash = open_span(Phase::Tool, Some(ToolKind::Bash), 0);
        let mut e = ev(live_view(&bash, 20 * 60_000));
        e.tool_expect = expect("cargo test", 4, 60_000);
        assert!(overrun_of(&e).is_none(), "4 calls: cold start, 20 min is under 30 min");
        let mut e = ev(live_view(&bash, 30 * 60_000 + 1));
        e.tool_expect = expect("cargo test", 4, 60_000);
        let f = overrun_of(&e).expect("over the cold-start limit");
        assert_eq!(f.severity, Severity::Warn);
        assert!(f.message.contains("cargo test running 30m00s, usually ~1m00s"), "{}", f.message);
    }

    /// With a baseline: info past max(avg×3, avg+2min); warn past
    /// max(avg×6, avg+10min) only while the tool prints nothing; nothing
    /// under the 2-minute minimum.
    #[test]
    fn tool_overrun_grades_info_and_warn_from_the_average() {
        assert_eq!(overrun_limits(72_000), (216_000, 672_000));
        assert_eq!(overrun_limits(10 * 60_000), (30 * 60_000, 60 * 60_000));
        let bash = open_span(Phase::Tool, Some(ToolKind::Bash), 0);
        let at = |ms: u64, output: bool| {
            let mut e = ev(live_view(&bash, ms));
            e.tool_expect = expect("cargo test", 5, 72_000);
            e.tool_has_output = output;
            overrun_of(&e)
        };
        assert!(at(216_000, false).is_none(), "at the info limit: nothing");
        let info = at(216_001, false).expect("past the info limit");
        assert_eq!(info.severity, Severity::Info);
        assert_eq!(info.threshold, 216_000);
        let six = at(370_000, false).unwrap();
        assert_eq!(six.message, "a3: cargo test running 6m10s, usually ~1m12s");
        assert_eq!(six.severity, Severity::Info);
        let warn = at(672_001, false).expect("past the warn limit");
        assert_eq!(warn.severity, Severity::Warn);
        assert_eq!(warn.threshold, 672_000);
        assert_eq!(at(672_001, true).unwrap().severity, Severity::Info, "output keeps it at info");

        // A fast class: the info limit would be 2m03s, but nothing under
        // the 2-minute minimum is judged and the limit itself is avg + 2 min.
        let fast = |ms: u64| {
            let mut e = ev(live_view(&bash, ms));
            e.tool_expect = expect("cargo check", 9, 1_000);
            overrun_of(&e)
        };
        assert!(fast(119_999).is_none());
        assert!(fast(121_000).is_none(), "avg + 2 min = 2m01s");
        assert_eq!(fast(121_001).unwrap().severity, Severity::Info);
    }

    /// Non-bash tools keep their 5-minute cold start; a read baseline
    /// grades the same way.
    #[test]
    fn tool_overrun_for_other_tools_uses_their_own_baseline() {
        let read = open_span(Phase::Tool, Some(ToolKind::Read), 0);
        let mut e = ev(live_view(&read, 4 * 60_000));
        e.tool_expect = expect("read", 50, 200);
        let f = overrun_of(&e).expect("past avg + 2 min");
        assert_eq!(f.severity, Severity::Info);
        assert!(f.message.starts_with("a3: read running 4m00s, usually ~0s"), "{}", f.message);
    }

    #[test]
    fn tool_silent_needs_a_live_process_and_ten_quiet_minutes() {
        let bash = open_span(Phase::Tool, Some(ToolKind::Bash), 0);
        // `open_span(.., 0)` records its last line at mono 0, so quiet == now.
        let below = live_view(&bash, 600_000 - 1);
        assert!(!run(&ev(below)).contains(&Rule::ToolSilent));
        let at = live_view(&bash, 600_000);
        let view = at.clone();
        assert_eq!(view.liveness, Liveness::Alive);
        assert!(run(&ev(view)).contains(&Rule::ToolSilent));
    }

    #[test]
    fn same_failing_call_fires_at_three_and_not_at_two() {
        let mut e = Evidence { agent: "a3".into(), same_call_failures: 2, ..Evidence::default() };
        assert!(!run(&e).contains(&Rule::SameFailingCall) || e.view.is_none(), "needs a live view to be evaluated");
        let lines = open_span(Phase::Tool, Some(ToolKind::Bash), 0);
        e.view = Some(live_view(&lines, 1_000));
        assert!(!run(&e).contains(&Rule::SameFailingCall));
        e.same_call_failures = 3;
        assert!(run(&e).contains(&Rule::SameFailingCall));
    }

    #[test]
    fn edit_failures_fires_at_four_and_not_at_three() {
        let lines = open_span(Phase::Tool, Some(ToolKind::Edit), 0);
        let mut e = Evidence { agent: "a3".into(), edit_failures: 3, view: Some(live_view(&lines, 1_000)), ..Evidence::default() };
        assert!(!run(&e).contains(&Rule::EditFailures));
        e.edit_failures = 4;
        assert!(run(&e).contains(&Rule::EditFailures));
    }

    #[test]
    fn retry_storm_fires_on_count_wait_or_continuations_only_while_retrying() {
        let p = id(1);
        let retrying = vec![
            TimelineLine::new(Kind::Boot, p, 1, 0),
            TimelineLine::new(Kind::Begin, p, 2, 0).span(0, Phase::RetryWait)
                .ids(Ids { req: Some(3), try_: Some(0), ..Ids::default() })
                .fields(Fields::failure(Some(429), None)),
        ];
        let base = |retries: u64, wait_ms: u64, cont: u64| {
            let mut e = Evidence { agent: "a3".into(), view: Some(live_view(&retrying, 1_000)), ..Evidence::default() };
            e.retries_10m = retries;
            e.retry_wait_ms = wait_ms;
            e.continuations = cont;
            e
        };
        assert!(!run(&base(4, 299_999, 1)).contains(&Rule::RetryStorm), "just below on all three");
        assert!(run(&base(5, 0, 0)).contains(&Rule::RetryStorm), "count");
        assert!(run(&base(0, 300_000, 0)).contains(&Rule::RetryStorm), "cumulative wait");
        assert!(run(&base(0, 0, 2)).contains(&Rule::RetryStorm), "continuations");
        // Recovered: no open retry, so no storm, even with the old counts.
        let recovered = vec![
            TimelineLine::new(Kind::Boot, p, 1, 0),
            TimelineLine::new(Kind::Recovered, p, 2, 500).ids(Ids { req: Some(3), try_: Some(1), ..Ids::default() }),
        ];
        let mut e = base(9, 999_999, 5);
        e.view = Some(live_view(&recovered, 1_000));
        assert!(!run(&e).contains(&Rule::RetryStorm), "a recovered request does not storm");
    }

    /// Rule 3: the heartbeat threshold is 180 s — 179 s is quiet, 181 s reports.
    #[test]
    fn heartbeat_lost_alive_fires_past_180_seconds_and_not_before() {
        let p = id(1);
        let lines = vec![TimelineLine::new(Kind::Boot, p, 1, 0)];
        assert_eq!(Thresholds::default().heartbeat_lost_ms, 180_000);
        let mut e = Evidence { agent: "a3".into(), view: Some(live_view(&lines, 179_000)), ..Evidence::default() };
        assert!(!run(&e).contains(&Rule::HeartbeatLostAlive), "179 s is under the threshold");
        e.view = Some(live_view(&lines, 180_000));
        assert!(!run(&e).contains(&Rule::HeartbeatLostAlive), "exactly 180 s is not over");
        e.view = Some(live_view(&lines, 181_000));
        assert!(run(&e).contains(&Rule::HeartbeatLostAlive), "181 s reports");
        e.clock_jump = true;
        assert!(!run(&e).contains(&Rule::HeartbeatLostAlive), "a clock jump suppresses it");
    }

    /// Rule 3: a queued agent — only the supervisor's `run_start` and queue
    /// wait, no worker process started or booted — gets no heartbeat,
    /// progress or liveness finding however long it waits.
    #[test]
    fn queued_agent_without_a_worker_process_is_not_judged() {
        let sup = id(9);
        let d = id(7);
        let lines = vec![
            TimelineLine::new(Kind::RunStart, sup, 0, 0).dispatch(d),
            TimelineLine::new(Kind::Begin, sup, 1, 0).span(0, Phase::Queue).dispatch(d),
        ];
        let view = live_view(&lines, 60 * 60_000);
        assert!(!view.has_worker, "{view:?}");
        let e = ev(view);
        let rules = run(&e);
        for rule in [Rule::HeartbeatLostAlive, Rule::NoProgress, Rule::ProcessDead, Rule::StreamSilence, Rule::HeadersSlow] {
            assert!(!rules.contains(&rule), "{rule:?} on a queued agent: {rules:?}");
        }
        assert!(rules.is_empty(), "{rules:?}");
        // The same journal once the worker boots is judged as usual.
        let mut started = lines.clone();
        started.push(TimelineLine::new(Kind::End, sup, 2, 1_000).span(0, Phase::Queue).dispatch(d).outcome(Outcome::Ok));
        started.push(TimelineLine::new(Kind::ProcStart, sup, 3, 1_000).dispatch(d).target(id(1)));
        started.push(TimelineLine::new(Kind::Boot, id(1), 4, 1_000));
        let view = live_view(&started, 1_000 + 181_000);
        assert!(view.has_worker);
        assert!(run(&ev(view)).contains(&Rule::HeartbeatLostAlive));
    }

    /// A worker that exited without a final state, `exit_ms` after `now - exit`.
    fn dead_worker(exit_at: u64) -> Vec<TimelineLine> {
        let sup = id(9);
        let child = id(1);
        vec![
            TimelineLine::new(Kind::RunStart, sup, 0, 0).dispatch(id(7)),
            TimelineLine::new(Kind::ProcStart, sup, 1, 100).dispatch(id(7)).target(child),
            TimelineLine::new(Kind::Boot, child, 2, 100),
            TimelineLine::new(Kind::ProcExit, sup, 3, exit_at).dispatch(id(7)).target(child).outcome(Outcome::Error),
        ]
    }

    /// Rule 4: process_dead needs the exit to hold for 30 s.
    #[test]
    fn process_dead_fires_only_after_thirty_seconds() {
        let lines = dead_worker(500);
        let below = ev(live_view(&lines, 500 + PROCESS_DEAD_GRACE_MS - 1));
        assert!(!run(&below).contains(&Rule::ProcessDead), "inside the 30 s grace");
        let at = ev(live_view(&lines, 500 + PROCESS_DEAD_GRACE_MS));
        assert!(run(&at).contains(&Rule::ProcessDead));
        assert_eq!(PROCESS_DEAD_GRACE_MS, 30_000);
    }

    /// Rule 4: a `report.md` whose front matter is already terminal means
    /// the run ended normally: no process_dead, however long ago.
    #[test]
    fn process_dead_is_quiet_when_the_report_is_already_done() {
        let lines = dead_worker(500);
        let mut e = ev(live_view(&lines, 10 * 60_000));
        assert!(run(&e).contains(&Rule::ProcessDead));
        e.report_terminal = true;
        assert!(!run(&e).contains(&Rule::ProcessDead), "report.md says done");
    }

    /// Rule 4: during the continuation cooldown the old child is dead but a
    /// new one is on its way: no process_dead.
    #[test]
    fn process_dead_is_quiet_while_a_continuation_waits() {
        let sup = id(9);
        let mut lines = dead_worker(5_000);
        lines.push(
            TimelineLine::new(Kind::Begin, sup, 4, 5_000).span(7, Phase::RetryWait).dispatch(id(7))
                .ids(Ids { cont: Some(1), ..Ids::default() })
                .fields(Fields { wait_ms: Some(120_000), ..Fields::default() }),
        );
        let view = live_view(&lines, 5_000 + 90_000);
        assert_eq!(view.state, crate::agent::worker_timeline::LiveState::Continuing);
        assert_eq!(view.liveness, Liveness::Dead);
        assert!(!run(&ev(view)).contains(&Rule::ProcessDead), "a continuation is pending");
    }

    #[test]
    fn no_progress_fires_at_fifteen_minutes_outside_waits_and_defers_to_tools() {
        let p = id(1);
        // The writer heartbeats every 15 s; a Progress record is the last
        // content evidence. Keep the heartbeat fresh by recording a
        // heartbeat-only Progress just before `now`.
        let heartbeat = |mono: u64| TimelineLine::new(Kind::Progress, p, 3, mono);
        let lines = vec![
            TimelineLine::new(Kind::Boot, p, 1, 0),
            TimelineLine::new(Kind::Progress, p, 2, 0).fields(Fields { bytes: Some(1), ..Fields::default() }),
        ];
        let fresh = |now: u64| {
            let mut l = lines.clone();
            l.push(heartbeat(now - 1_000));
            l
        };
        let mut e = Evidence { agent: "a3".into(), view: Some(live_view(&fresh(900_000 - 1), 900_000 - 1)), ..Evidence::default() };
        assert!(!run(&e).contains(&Rule::NoProgress));
        e.view = Some(live_view(&fresh(900_000), 900_000));
        assert!(run(&e).contains(&Rule::NoProgress));
        // A running tool is covered by tool_overrun / tool_silent instead.
        let tool = open_span(Phase::Tool, Some(ToolKind::Read), 0);
        let mut e = Evidence { agent: "a3".into(), view: Some(live_view(&tool, 900_000)), ..Evidence::default() };
        assert!(!run(&e).contains(&Rule::NoProgress));
        // Paused is a wait: no progress finding.
        let paused = open_span(Phase::Pause, None, 0);
        e.view = Some(live_view(&paused, 900_000));
        assert!(!run(&e).contains(&Rule::NoProgress));
    }

    fn step_line(seq: u64, mono: u64, n: u8) -> TimelineLine {
        let mut l = TimelineLine::new(Kind::Step, id(1), seq, mono);
        l.step = Some(n);
        l
    }

    /// A worker that booted at 0, submitted `steps` one a minute, and whose
    /// last content output was at `output_at`; heartbeats stay fresh.
    fn stepping(steps: u8, output_at: u64, now: u64) -> Evidence {
        let p = id(1);
        let mut lines = vec![TimelineLine::new(Kind::Boot, p, 1, 0)];
        for n in 1..=steps {
            lines.push(step_line(u64::from(n) + 1, u64::from(n) * 60_000, n));
        }
        lines.push(TimelineLine::new(Kind::Progress, p, 50, output_at).fields(Fields { bytes: Some(1), ..Fields::default() }));
        lines.push(TimelineLine::new(Kind::Progress, p, 51, now - 1_000));
        Evidence { agent: "a3".into(), view: Some(live_view(&lines, now)), planned_steps: Some(8), ..Evidence::default() }
    }

    fn stalled(e: &Evidence) -> Option<Finding> {
        evaluate(e, &Thresholds::default()).into_iter().find(|f| f.rule == Rule::StepStalled)
    }

    #[test]
    fn step_stalled_threshold_uses_pace_first_step_default_and_floor() {
        assert_eq!(step_stalled_threshold(5 * 60_000, 0), 45 * 60_000, "15 min first step × 3");
        assert_eq!(step_stalled_threshold(60 * 60_000, 2), 90 * 60_000, "30 min/step × 3");
        assert_eq!(step_stalled_threshold(26 * 60_000, 6), 20 * 60_000, "never under 20 min");
    }

    #[test]
    fn step_stalled_is_info_warn_or_silent_at_its_boundaries() {
        // Six steps by minute 6: pace 26 min ÷ 6 → floor of 20 min applies.
        let now = 26 * 60_000;
        assert!(stalled(&stepping(6, now - 1_000, now)).is_none(), "exactly 20 min is not over");
        let f = stalled(&stepping(6, now, now + 1)).expect("past 20 min");
        assert_eq!((f.severity, f.threshold, f.scope.as_str()), (Severity::Info, 20 * 60_000, "a3"));
        assert!(f.message.contains("6/8 done"), "{}", f.message);
        // Quiet output no longer raises it: step_stalled stays info.
        let later = now + 60_000;
        assert_eq!(stalled(&stepping(6, later - 10 * 60_000, later)).unwrap().severity, Severity::Info);
        assert_eq!(stalled(&stepping(6, later - 10 * 60_000 + 1, later)).unwrap().severity, Severity::Info);
        // Before the first step the expected step is 15 min: 45 min limit.
        assert!(stalled(&stepping(0, 45 * 60_000, 45 * 60_000)).is_none());
        assert_eq!(stalled(&stepping(0, 0, 45 * 60_000 + 1)).unwrap().severity, Severity::Info);
        // All planned steps in, or no plan: nothing to stall on.
        let mut done = stepping(6, 0, 2 * 60 * 60_000);
        done.planned_steps = Some(6);
        assert!(stalled(&done).is_none());
        done.planned_steps = None;
        assert!(stalled(&done).is_none());
    }

    fn overdue_with(e: &Evidence, t: &Thresholds) -> Option<Finding> {
        evaluate(e, t).into_iter().find(|f| f.rule == Rule::StepOverdue)
    }

    fn overdue(e: &Evidence) -> Option<Finding> {
        overdue_with(e, &Thresholds::default())
    }

    #[test]
    fn step_overdue_warns_past_thirty_minutes_even_with_active_output() {
        // One step at minute 1, output fresh: 30 min after it is not over.
        let at = 60_000 + 30 * 60_000;
        assert!(overdue(&stepping(1, at - 1_000, at)).is_none(), "exactly 30 min is not over");
        let now = 60_000 + 31 * 60_000;
        let f = overdue(&stepping(1, now - 1_000, now)).expect("31 min into step 2");
        assert_eq!((f.severity, f.observed, f.threshold), (Severity::Warn, 31 * 60_000, 30 * 60_000));
        assert_eq!(f.scope, "a3/step2");
        assert_eq!(
            f.message,
            "a3: step 2/8 running 31m (limit 30m) — stop it, review the brief, split the remaining work into smaller steps and redispatch"
        );
        // The first step of an hour with active output: warn (was info-only before).
        let hour = 60 * 60_000;
        let first = overdue(&stepping(0, hour - 1_000, hour)).expect("first step past 30 min");
        assert_eq!((first.severity, first.scope.as_str()), (Severity::Warn, "a3/step1"));
        // step_stalled is still under its 45 min pace limit here.
        assert!(stalled(&stepping(0, 40 * 60_000 - 1_000, 40 * 60_000)).is_none());
        // No plan, or every step submitted: nothing is overdue.
        let mut e = stepping(1, now - 1_000, now);
        e.planned_steps = None;
        assert!(overdue(&e).is_none());
        e.planned_steps = Some(1);
        assert!(overdue(&e).is_none());
    }

    #[test]
    fn step_overdue_is_quiet_in_waits_and_continuation_gaps() {
        let now = 40 * 60_000;
        // Auto-continue gap announced by the worker.
        let mut e = stepping(0, now - 1_000, now);
        e.auto_continuing = true;
        assert!(overdue(&e).is_none(), "auto-continue gap");
        // Paused, retry wait, continuing, queued and starting.
        for state in [crate::agent::worker_timeline::LiveState::Paused, crate::agent::worker_timeline::LiveState::RetryWait, crate::agent::worker_timeline::LiveState::Continuing,
                      crate::agent::worker_timeline::LiveState::Queued, crate::agent::worker_timeline::LiveState::Starting] {
            let mut e = stepping(0, now - 1_000, now);
            e.view.as_mut().unwrap().state = state;
            assert!(overdue(&e).is_none(), "{state:?}");
        }
        // A dead process is not running a step.
        let mut dead = stepping(0, now - 1_000, now);
        dead.view.as_mut().unwrap().liveness = Liveness::Dead;
        assert!(overdue(&dead).is_none());
    }

    #[test]
    fn step_overdue_threshold_is_configurable() {
        let cfg: crate::config::Config = toml::from_str("[watchdog]\nstep_max_minutes = 45\n").unwrap();
        let t = Thresholds::from_config(&cfg.watchdog_config());
        assert_eq!(t.step_max_ms, 45 * 60_000);
        let now = 40 * 60_000;
        assert!(overdue(&stepping(0, now - 1_000, now)).is_some(), "default 30 min");
        assert!(overdue_with(&stepping(0, now - 1_000, now), &t).is_none(), "under 45 min");
        let f = overdue_with(&stepping(0, 46 * 60_000 - 1_000, 46 * 60_000), &t).unwrap();
        assert!(f.message.contains("running 46m (limit 45m)"), "{}", f.message);
        let off = Thresholds { step_max_ms: 0, ..Thresholds::default() };
        assert!(overdue_with(&stepping(0, now - 1_000, now), &off).is_none(), "0 disables");
    }

    #[test]
    fn step_overdue_notifies_once_per_step() {
        use crate::watchdog::notifier::{Notice, WatchdogNotifier};
        let mut n = WatchdogNotifier::default();
        let t0 = std::time::Instant::now();
        let reports = |ns: &[Notice]| ns.iter().filter(|x| matches!(x, Notice::Report { key, first: true, .. } if key.rule == Rule::StepOverdue)).count();
        let scan = |n: &mut WatchdogNotifier, steps: u8, now: u64, secs: u64| {
            let f = evaluate(&stepping(steps, now - 1_000, now), &Thresholds::default());
            n.observe("g", &f, t0 + std::time::Duration::from_secs(secs))
        };
        // Step 1 overdue: one first report; later scans of the same step add none.
        assert_eq!(reports(&scan(&mut n, 0, 31 * 60_000, 0)), 1);
        assert_eq!(reports(&scan(&mut n, 0, 32 * 60_000, 60)), 0);
        assert_eq!(reports(&scan(&mut n, 0, 50 * 60_000, 1_200)), 0);
        // Step 1 submitted at minute 1 elsewhere; step 2 overdue is a new step: one report.
        assert_eq!(reports(&scan(&mut n, 1, 60_000 + 31 * 60_000, 1_300)), 1);
        assert_eq!(reports(&scan(&mut n, 1, 60_000 + 33 * 60_000, 1_420)), 0);
    }

    #[test]
    fn steps_unreported_is_info_only_when_steps_are_missing() {
        let f = steps_unreported("a3", None, 2, 8).unwrap();
        assert_eq!((f.rule, f.severity, f.observed, f.threshold), (Rule::StepsUnreported, Severity::Info, 2, 8));
        assert_eq!(f.message, "a3: steps_unreported: 2/8 planned steps submitted");
        assert!(steps_unreported("a3", None, 2, 2).is_none());
        // A repeated submission of one step counts once.
        let mut lines = vec![TimelineLine::new(Kind::Boot, id(1), 1, 0), step_line(2, 10, 1), step_line(3, 20, 1)];
        lines.push(step_line(4, 30, 2));
        assert_eq!(live_view(&lines, 100).steps_done, 2);
    }

    #[test]
    fn a_step_submission_resets_no_progress() {
        let p = id(1);
        let now = 16 * 60_000;
        let mut lines = vec![TimelineLine::new(Kind::Boot, p, 1, 0), TimelineLine::new(Kind::Progress, p, 9, now - 1_000)];
        let e = Evidence { agent: "a3".into(), view: Some(live_view(&lines, now)), ..Evidence::default() };
        assert!(run(&e).contains(&Rule::NoProgress));
        lines.push(step_line(2, 14 * 60_000, 1));
        let e = Evidence { agent: "a3".into(), view: Some(live_view(&lines, now)), ..Evidence::default() };
        assert!(!run(&e).contains(&Rule::NoProgress), "a step is progress");
    }

    #[test]
    fn unknown_high_needs_over_ten_percent_a_minute_and_ten_minutes_of_coverage() {
        let lines = open_span(Phase::Tool, Some(ToolKind::Read), 0);
        let view = live_view(&lines, 1_000);
        let mut e = Evidence { agent: "a3".into(), view: Some(view), ..Evidence::default() };
        e.unknown_pct = Some(10.0);
        e.unknown_ms = 90_000;
        e.coverage_ms = 600_000;
        assert!(!run(&e).contains(&Rule::UnknownHigh), "exactly 10% is not over");
        e.unknown_pct = Some(14.0);
        assert!(run(&e).contains(&Rule::UnknownHigh));
        e.coverage_ms = 599_999;
        assert!(!run(&e).contains(&Rule::UnknownHigh), "under 10 min of coverage is not enough");
        e.coverage_ms = 600_000;
        e.unknown_ms = 59_999;
        assert!(!run(&e).contains(&Rule::UnknownHigh), "under a minute of unknown is not enough");
    }

    #[test]
    fn messages_are_templated_and_never_use_alarm_words() {
        let lines = open_span(Phase::Tool, Some(ToolKind::Bash), 0);
        let mut e = ev(live_view(&lines, 41 * 60_000));
        e.tool_expect = expect("cargo build", 9, 60_000);
        for f in evaluate(&e, &Thresholds::default()) {
            let lower = f.message.to_ascii_lowercase();
            for word in ["stuck", "hung", "deadlock", "thinking", "stalled"] {
                assert!(!lower.contains(word), "{}", f.message);
            }
            assert!(f.message.starts_with("a3: "), "{}", f.message);
        }
    }

    /// T25: a live process with a stale heartbeat is `heartbeat_lost_alive`;
    /// the same journal with the process dead is `process_dead`, not a heartbeat finding.
    #[test]
    fn t25_heartbeat_alive_and_dead_are_distinct() {
        let sup = id(9);
        let child = id(1);
        let base = vec![
            TimelineLine::new(Kind::RunStart, sup, 0, 0).dispatch(id(7)),
            TimelineLine::new(Kind::ProcStart, sup, 1, 100).dispatch(id(7)).target(child),
            TimelineLine::new(Kind::Boot, child, 2, 100),
        ];
        let alive = Evidence { agent: "a3".into(), view: Some(live_view(&base, 200_000)), ..Evidence::default() };
        let rules = run(&alive);
        assert!(rules.contains(&Rule::HeartbeatLostAlive));
        assert!(!rules.contains(&Rule::ProcessDead));

        let mut dead_lines = base.clone();
        dead_lines.push(TimelineLine::new(Kind::ProcExit, sup, 3, 150).dispatch(id(7)).target(child).outcome(Outcome::Error));
        let dead = Evidence { agent: "a3".into(), view: Some(live_view(&dead_lines, 200_000)), ..Evidence::default() };
        let rules = run(&dead);
        assert!(rules.contains(&Rule::ProcessDead));
        assert!(!rules.contains(&Rule::HeartbeatLostAlive));
        // Sanity: the view itself reports the handle dead.
        assert_eq!(live_view(&dead_lines, 200_000).liveness, Liveness::Dead);
    }

    /// A supervisor that has been up an hour, a child on its own clock: the
    /// supervisor's `proc_start` places the child, then 5 retries.
    fn long_uptime_retries(cont: u32) -> (Vec<TimelineLine>, u64) {
        const UPTIME: u64 = 3_600_000;
        const WALL: u64 = 1_700_000_000_000;
        let sup = id(9);
        let child = id(1);
        let d = id(7);
        let mut lines = vec![
            TimelineLine::new(Kind::RunStart, sup, 0, UPTIME).at(WALL).dispatch(d),
            TimelineLine::new(Kind::ProcStart, sup, 1, UPTIME + 100).at(WALL + 100).dispatch(d).target(child)
                .ids(Ids { attempt: Some(1), cont: Some(cont), ..Ids::default() }),
            TimelineLine::new(Kind::Boot, child, 0, 50).at(WALL + 150),
        ];
        for n in 0..5u64 {
            let mono = 1_000 + n * 60_000;
            lines.push(
                TimelineLine::new(Kind::Begin, child, 1 + n, mono).at(WALL + 100 + mono).span(u32::try_from(n).unwrap(), Phase::RetryWait)
                    .ids(Ids { req: Some(1), try_: Some(u32::try_from(n).unwrap()), ..Ids::default() })
                    .fields(Fields { wait_ms: Some(10_000), ..Fields::failure(Some(429), None) }),
            );
        }
        // "now" on the supervisor axis: one minute after the last retry.
        (lines, UPTIME + 100 + 1_000 + 5 * 60_000)
    }

    /// Finding 3: the 10-minute window compares projected times, so a TUI up
    /// for an hour still counts the child's retries; `cont` is the
    /// supervisor's real count, not the child's `boot` hardcode.
    #[test]
    fn retry_storm_fires_for_five_retries_when_the_tui_has_been_up_long() {
        let (lines, now) = long_uptime_retries(0);
        let (count, wait, cont) = retry_counters(&lines, now);
        assert_eq!((count, wait, cont), (5, 50_000, 0));
        let view = live_view(&lines, now);
        assert!(view.retry.is_some(), "{view:?}");
        let e = Evidence { agent: "a3".into(), view: Some(view), retries_10m: count, retry_wait_ms: wait, continuations: cont, ..Evidence::default() };
        assert!(run(&e).contains(&Rule::RetryStorm));
        // Ten minutes later only the newest retries are in the window.
        let (count, _, _) = retry_counters(&lines, now + 10 * 60_000 - 60_000 * 2 + 1);
        assert!(count < 5, "old retries age out: {count}");

        let (lines, now) = long_uptime_retries(2);
        let (_, _, cont) = retry_counters(&lines, now);
        assert_eq!(cont, 2, "continuation counter from proc_start");
        let view = live_view(&lines, now);
        assert_eq!(view.cont, Some(2), "the view's continuation comes from proc_start");
        assert_eq!(view.attempt, Some(1));
    }

    /// Finding 6: a clock jump in the live process reaches the evidence, and
    /// heartbeat_lost_alive stays quiet across that window.
    #[test]
    fn heartbeat_lost_alive_is_suppressed_in_a_clock_jump_window() {
        let sup = id(9);
        let child = id(1);
        let d = id(7);
        const WALL: u64 = 1_700_000_000_000;
        let lines = vec![
            TimelineLine::new(Kind::RunStart, sup, 0, 0).at(WALL).dispatch(d),
            TimelineLine::new(Kind::ProcStart, sup, 1, 100).at(WALL + 100).dispatch(d).target(child),
            TimelineLine::new(Kind::Boot, child, 0, 0).at(WALL + 100),
            // Wall clock steps back an hour while the monotone clock advances.
            TimelineLine::new(Kind::Progress, child, 1, 5_000).at(WALL + 5_000 - 3_600_000),
        ];
        let view = live_view(&lines, 200_000);
        assert!(view.clock_jump, "{view:?}");
        assert_eq!(view.liveness, Liveness::Alive);
        assert!(view.heartbeat_age_ms > Thresholds::default().heartbeat_lost_ms);
        // Built the way the TUI builds it.
        let e = Evidence { agent: "a3".into(), clock_jump: view.clock_jump, view: Some(view.clone()), ..Evidence::default() };
        assert!(!run(&e).contains(&Rule::HeartbeatLostAlive), "suppressed in a clock-jump window");
        // Even a caller that forgets the flag cannot lose the suppression.
        assert!(!run(&ev(view)).contains(&Rule::HeartbeatLostAlive));
    }

    // ---- watchdog false-positive fixes ----

    /// `job_wait` / `job_output` wait as long as their job: they share the
    /// 30 min cold-start bash limit, not the 5 min one for other tools, and
    /// never report "tool running 5m00s, no baseline yet".
    #[test]
    fn waiting_tools_use_the_bash_cold_start_limit() {
        for kind in [ToolKind::JobWait, ToolKind::JobOutput, ToolKind::JobStart, ToolKind::Bash] {
            let lines = open_span(Phase::Tool, Some(kind), 0);
            let at = |ms| evaluate(&ev(live_view(&lines, ms)), &Thresholds::default());
            let over = |f: &[Finding]| f.iter().any(|x| x.rule == Rule::ToolOverrun);
            assert!(!over(&at(5 * 60_000 + 1_000)), "{kind:?} at 5m01s");
            assert!(!over(&at(30 * 60_000)), "{kind:?} exactly at the limit");
            let f = at(30 * 60_000 + 1_000);
            let found = f.iter().find(|x| x.rule == Rule::ToolOverrun).unwrap_or_else(|| panic!("{kind:?} over 30m"));
            assert_eq!(found.threshold, Thresholds::default().tool_overrun_cold_bash_ms);
        }
        // Other tools keep the 5 min limit.
        let lines = open_span(Phase::Tool, Some(ToolKind::Read), 0);
        assert!(evaluate(&ev(live_view(&lines, 5 * 60_000 + 1_000)), &Thresholds::default()).iter().any(|x| x.rule == Rule::ToolOverrun));
        // A waiting tool ignores a baseline of its own (short) calls.
        let lines = open_span(Phase::Tool, Some(ToolKind::JobWait), 0);
        let mut e = ev(live_view(&lines, 10 * 60_000));
        e.tool_expect = Some(crate::watchdog::baseline::ToolExpect { class: "job_wait".into(), calls: 9, avg_ms: 1_000 });
        assert!(!evaluate(&e, &Thresholds::default()).iter().any(|x| x.rule == Rule::ToolOverrun), "no baseline-driven overrun for a wait");
    }

    /// A queued agent yields no finding of any kind, counters included.
    #[test]
    fn queued_agent_yields_no_findings_even_with_counters() {
        let sup = id(9);
        let d = id(7);
        let lines = vec![
            TimelineLine::new(Kind::RunStart, sup, 0, 0).dispatch(d),
            TimelineLine::new(Kind::Begin, sup, 1, 0).span(0, Phase::Queue).dispatch(d),
        ];
        let mut e = ev(live_view(&lines, 60 * 60_000));
        e.same_call_failures = 9;
        e.edit_failures = 9;
        e.retries_10m = 9;
        e.retry_wait_ms = 999_999;
        e.continuations = 9;
        assert!(evaluate(&e, &Thresholds::default()).is_empty());
    }

    /// retry_storm names the measured numbers and why it fired.
    #[test]
    fn retry_storm_message_has_measured_numbers_and_the_trigger() {
        let p = id(1);
        let retrying = vec![
            TimelineLine::new(Kind::Boot, p, 1, 0),
            TimelineLine::new(Kind::Begin, p, 2, 0).span(0, Phase::RetryWait)
                .ids(Ids { req: Some(3), try_: Some(0), ..Ids::default() })
                .fields(Fields::failure(Some(429), None)),
        ];
        let msg = |retries: u64, wait_ms: u64, cont: u64| {
            let mut e = Evidence { agent: "a3".into(), view: Some(live_view(&retrying, 1_000)), ..Evidence::default() };
            e.retries_10m = retries;
            e.retry_wait_ms = wait_ms;
            e.continuations = cont;
            evaluate(&e, &Thresholds::default()).into_iter().find(|f| f.rule == Rule::RetryStorm)
        };
        let f = msg(2, 300_000, 0).expect("wait");
        assert_eq!(
            f.message,
            "a3: retry_storm (waiting 5m00s >= 5m00s): 2 provider retries in 10m, 5m00s waiting in total, 0 auto-continuations"
        );
        assert_eq!((f.observed, f.unit), (300_000, Unit::Ms), "dedup value follows the crossed limit");
        let f = msg(5, 0, 0).expect("count");
        assert!(f.message.contains("(retries 5 >= 5)") && f.message.contains("5 provider retries in 10m, 0s waiting in total, 0 auto-continuations"), "{}", f.message);
        let f = msg(1, 10_000, 2).expect("continuations");
        assert!(f.message.contains("(continuations 2 >= 2)") && f.message.contains("1 provider retries"), "{}", f.message);
        assert!(f.message.contains("10s waiting in total") && f.message.contains("2 auto-continuations"), "{}", f.message);
        let f = msg(5, 300_000, 2).expect("all");
        assert!(f.message.contains("retries 5 >= 5, waiting 5m00s >= 5m00s, continuations 2 >= 2"), "{}", f.message);
        assert!(msg(4, 299_999, 1).is_none());
    }

    /// The gap before an auto-continuation starts is not a lost process: a
    /// pending auto-continue (event log), or the new child's queue/startup,
    /// holds process_dead; without them the same journal reports it.
    #[test]
    fn process_dead_is_quiet_during_the_auto_continue_gap() {
        let lines = dead_worker(500);
        let mut e = ev(live_view(&lines, 10 * 60_000));
        assert!(run(&e).contains(&Rule::ProcessDead), "baseline: reported");
        e.auto_continuing = true;
        assert!(!run(&e).contains(&Rule::ProcessDead), "auto-continue pending");
        // The supervisor is already back in the queue for the next child.
        let sup = id(9);
        let mut queued = lines.clone();
        queued.push(TimelineLine::new(Kind::Begin, sup, 4, 1_000).span(7, Phase::Queue).dispatch(id(7)));
        let view = live_view(&queued, 10 * 60_000);
        assert_eq!(view.state, crate::agent::worker_timeline::LiveState::Queued);
        assert!(!run(&ev(view)).contains(&Rule::ProcessDead), "re-queued for the continuation");
        // The new child is starting: it is the current process, alive again.
        let mut next = lines.clone();
        next.push(TimelineLine::new(Kind::ProcStart, sup, 4, 2_000).dispatch(id(7)).target(id(2)).ids(Ids { cont: Some(1), ..Ids::default() }));
        let view = live_view(&next, 10 * 60_000);
        assert!(!run(&ev(view)).contains(&Rule::ProcessDead), "next proc_start");
    }

    /// A `job_start` / `job_wait` tool span amended with its job link after
    /// it ended must not look like an open, label-less tool: 6 minutes on
    /// there is no "tool running 5m00s, no baseline yet".
    #[test]
    fn post_end_job_amend_raises_no_tool_overrun() {
        let p = id(1);
        let link = Ids::new().with_job(id(0x2a), id(0x2b));
        let mut lines = vec![
            TimelineLine::new(Kind::Boot, p, 0, 0),
            TimelineLine::new(Kind::Begin, p, 1, 1_000).span(90, Phase::Tool).tool(ToolKind::JobStart),
            TimelineLine::new(Kind::Begin, p, 2, 1_100).span(91, Phase::Job).ids(link),
            TimelineLine::new(Kind::End, p, 3, 1_200).span(90, Phase::Tool).tool(ToolKind::JobStart).outcome(Outcome::Ok).from_mono(1_000),
            TimelineLine::new(Kind::Begin, p, 4, 1_200).span(90, Phase::Tool).ids(link),
            TimelineLine::new(Kind::Begin, p, 5, 2_000).span(92, Phase::Tool).tool(ToolKind::JobWait),
            TimelineLine::new(Kind::End, p, 6, 5_000).span(91, Phase::Job).ids(link).outcome(Outcome::Ok).from_mono(1_100),
            TimelineLine::new(Kind::End, p, 7, 5_000).span(92, Phase::Tool).tool(ToolKind::JobWait).outcome(Outcome::Ok).from_mono(2_000),
            TimelineLine::new(Kind::Begin, p, 8, 5_000).span(92, Phase::Tool).ids(link),
            TimelineLine::new(Kind::Progress, p, 9, 5_000 + 6 * 60_000),
        ];
        let now = 5_000 + 6 * 60_000;
        let view = live_view(&lines, now);
        assert!(view.active.iter().all(|s| !matches!(s.ph, Phase::Tool | Phase::Job)), "{:?}", view.active);
        assert!(crate::watchdog::baseline::active_tool(&view).is_none());
        assert!(!run(&ev(view)).contains(&Rule::ToolOverrun));
        // A job that really is still running stays visible to the watchdog.
        lines.push(TimelineLine::new(Kind::Begin, p, 10, 6_000).span(93, Phase::Job).ids(Ids::new().with_job(id(0x3a), id(0x3b))));
        let view = live_view(&lines, now);
        let tool = crate::watchdog::baseline::active_tool(&view).expect("the open job");
        assert_eq!((tool.id, tool.ph), (93, Phase::Job));
    }
}
