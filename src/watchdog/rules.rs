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
    NoEdits,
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
            Self::NoEdits => "no_edits",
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
    /// `no_edits`: tool calls without a file change; 0 disables.
    pub no_edit_calls: u64,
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
            no_edit_calls: c.no_edit_calls,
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
    /// Tool calls of a task to change files that has changed none and
    /// submitted no step (`evidence::edits`); `None` otherwise.
    pub calls_without_edit: Option<u64>,
}

/// Expected time for the first step, before any step gives a pace.
pub const STEP_FIRST_EXPECT_MS: u64 = 15 * 60_000;
/// `step_stalled` never fires before this long without a step.
pub const STEP_STALLED_FLOOR_MS: u64 = 20 * 60_000;

/// `step_stalled` threshold: `max(expected step × 3, 20 min)`, where the
/// expected step is elapsed ÷ completed steps (15 min before the first).
pub fn step_stalled_threshold(elapsed_ms: u64, steps_done: u64) -> u64 {
    let expected = if steps_done == 0 {
        STEP_FIRST_EXPECT_MS
    } else {
        elapsed_ms / steps_done
    };
    expected.saturating_mul(3).max(STEP_STALLED_FLOOR_MS)
}

/// `steps_unreported` for an agent that has ended: fewer submitted steps
/// than planned is info. Pure; the caller decides the agent is terminal.
pub fn steps_unreported(
    agent: &str,
    view: Option<&crate::agent::worker_timeline::LiveView>,
    done: u64,
    total: u64,
) -> Option<Finding> {
    (done < total).then(|| Finding {
        rule: Rule::StepsUnreported,
        severity: Severity::Info,
        agent: agent.to_string(),
        dispatch: view
            .and_then(|v| v.dispatch)
            .map(|d| d.to_hex())
            .unwrap_or_default(),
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
    let expect = e
        .tool_expect
        .as_ref()
        .filter(|_| !matches!(kind, "job_wait" | "job_output"));
    let label = expect.map_or_else(
        || kind.to_string(),
        |x| crate::mode::agents_strip::display_safe(&x.class),
    );
    match expect.filter(|x| x.calls >= BASELINE_MIN_CALLS) {
        Some(x) => {
            let (info, warn) = overrun_limits(x.avg_ms);
            if ms <= info {
                return None;
            }
            let (severity, limit) = if ms > warn && !e.tool_has_output {
                (Severity::Warn, warn)
            } else {
                (Severity::Info, info)
            };
            Some((
                severity,
                limit,
                format!(
                    "{label} running {}, usually ~{}",
                    format_hms(ms),
                    format_hms(x.avg_ms)
                ),
            ))
        }
        None => {
            let limit = if is_command_class(kind) {
                t.tool_overrun_cold_bash_ms
            } else {
                t.tool_overrun_cold_other_ms
            };
            if ms <= limit {
                return None;
            }
            // Output progress lowers the severity one step, as §3.2 says.
            let severity = if e.tool_has_output {
                Severity::Info
            } else {
                Severity::Warn
            };
            Some((
                severity,
                limit,
                if let Some(x) = expect.filter(|x| x.known()) {
                    format!(
                        "{label} running {}, usually ~{} (cold-start limit {})",
                        format_hms(ms),
                        format_hms(x.avg_ms),
                        format_hms(limit)
                    )
                } else {
                    format!(
                        "{label} running {}, no baseline yet (limit {})",
                        format_hms(ms),
                        format_hms(limit)
                    )
                },
            ))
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
    let span_scope = |s: &crate::agent::worker_timeline::LiveSpan| {
        format!("{agent}/{proc}/{}:{}", s.ph.label(), s.id)
    };
    let mut push = |rule, severity, observed, threshold, unit, scope: String, message: String| {
        out.push(Finding {
            rule,
            severity,
            agent: agent.to_string(),
            dispatch: dispatch.clone(),
            scope,
            observed,
            threshold,
            unit,
            message,
        });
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
            let severity = if v.progress_age_ms >= 2 * t.stream_silence_ms {
                Severity::Warn
            } else {
                Severity::Info
            };
            push(
                Rule::StreamSilence,
                severity,
                v.progress_age_ms,
                t.stream_silence_ms,
                Unit::Ms,
                span_scope(body),
                render(
                    agent,
                    format!("response stream quiet {}", format_hms(v.progress_age_ms)),
                ),
            );
        }
    }

    // headers_slow: an open headers wait over the threshold.
    if let Some(h) = v.active.iter().find(|s| s.ph == Phase::Headers) {
        if h.ms >= t.headers_slow_ms {
            let try_no = h.try_.unwrap_or(0);
            // Deduplicated per agent, not per request span: a slow provider
            // makes every request slow and is one condition. Always info.
            push(
                Rule::HeadersSlow,
                Severity::Info,
                h.ms,
                t.headers_slow_ms,
                Unit::Ms,
                agent.to_string(),
                render(
                    agent,
                    format!(
                        "waiting {} for response headers (try {try_no})",
                        format_hms(h.ms)
                    ),
                ),
            );
        }
    }

    // tool_overrun / tool_silent / no_progress use the active tool or job.
    let tool = super::baseline::active_tool(v);
    if let Some(tool) = tool {
        let class = if tool.ph == Phase::Job {
            "bash"
        } else {
            tool.tool.map_or("tool", |k| k.label())
        };
        if tool.ms >= t.tool_overrun_min_ms.max(120_000) {
            if let Some((severity, limit, message)) = overrun(e, t, class, tool.ms) {
                push(
                    Rule::ToolOverrun,
                    severity,
                    tool.ms,
                    limit,
                    Unit::Ms,
                    span_scope(tool),
                    render(agent, message),
                );
            }
        }
        // tool_silent: bash/job only, process alive, long quiet.
        if matches!(class, "bash" | "job_start")
            && v.liveness == Liveness::Alive
            && v.quiet_ms >= t.tool_silent_ms
        {
            let severity = if v.quiet_ms >= 2 * t.tool_silent_ms {
                Severity::Warn
            } else {
                Severity::Info
            };
            push(
                Rule::ToolSilent,
                severity,
                v.quiet_ms,
                t.tool_silent_ms,
                Unit::Ms,
                span_scope(tool),
                render(
                    agent,
                    format!(
                        "{class} has printed nothing for {} (process alive)",
                        format_hms(v.quiet_ms)
                    ),
                ),
            );
        }
    }

    // no_progress: long silence on content with healthy heartbeats, outside
    // waits that have their own rules. A long tool already reports itself.
    let waiting = matches!(
        v.state,
        LiveState::Paused | LiveState::RetryWait | LiveState::Continuing
    ) || v.active.iter().any(|s| s.ph == Phase::Pause);
    let heartbeat_ok = v.heartbeat_age_ms < t.heartbeat_lost_ms;
    if !waiting && tool.is_none() && heartbeat_ok && v.progress_age_ms >= t.no_progress_ms {
        let severity = if v.progress_age_ms >= 2 * t.no_progress_ms {
            Severity::Warn
        } else {
            Severity::Info
        };
        push(
            Rule::NoProgress,
            severity,
            v.progress_age_ms,
            t.no_progress_ms,
            Unit::Ms,
            format!("{agent}/{proc}"),
            render(
                agent,
                format!(
                    "no progress for {} (heartbeats normal, phase: {})",
                    format_hms(v.progress_age_ms),
                    v.state.label()
                ),
            ),
        );
    }

    // step_stalled: no plan step submitted for much longer than this
    // agent's own pace. Always info: the hard limit is step_overdue.
    // step_overdue: the current step has run past `step_max_ms`. Warn, so
    // the orchestrator stops, re-plans and redispatches; scoped per step so
    // the notifier announces each step once.
    if let Some(total) = e.planned_steps.filter(|&n| v.steps_done < n) {
        let in_gap =
            e.auto_continuing || matches!(v.state, LiveState::Queued | LiveState::Starting);
        let running = v.liveness == Liveness::Alive && !waiting && !in_gap;
        let limit = step_stalled_threshold(v.elapsed_ms, v.steps_done);
        if running && v.step_age_ms > limit {
            push(
                Rule::StepStalled,
                Severity::Info,
                v.step_age_ms,
                limit,
                Unit::Ms,
                agent.to_string(),
                render(
                    agent,
                    format!(
                        "no plan step submitted for {} ({}/{total} done, limit {})",
                        format_hms(v.step_age_ms),
                        v.steps_done,
                        format_hms(limit)
                    ),
                ),
            );
        }
        if running && t.step_max_ms > 0 && v.step_age_ms > t.step_max_ms {
            let step = v.steps_done + 1;
            push(
                Rule::StepOverdue,
                Severity::Warn,
                v.step_age_ms,
                t.step_max_ms,
                Unit::Ms,
                format!("{agent}/step{step}"),
                render(
                    agent,
                    format!(
                        "step {step}/{total} running {}m (limit {}m) — stop it, review the brief, \
                    split the remaining work into smaller steps and redispatch",
                        v.step_age_ms / 60_000,
                        t.step_max_ms / 60_000
                    ),
                ),
            );
        }
    }

    // heartbeat_lost_alive: the supervisor's handle says alive but the
    // heartbeat is old. A clock jump suppresses it (design §3.2).
    let clock_jump = e.clock_jump || v.clock_jump;
    if v.liveness == Liveness::Alive && v.heartbeat_age_ms > t.heartbeat_lost_ms && !clock_jump {
        push(
            Rule::HeartbeatLostAlive,
            Severity::Warn,
            v.heartbeat_age_ms,
            t.heartbeat_lost_ms,
            Unit::Ms,
            format!("{agent}/{proc}"),
            render(
                agent,
                format!(
                    "no heartbeat for {} but the process is alive",
                    format_hms(v.heartbeat_age_ms)
                ),
            ),
        );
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
    let continuing = matches!(
        v.state,
        LiveState::Continuing | LiveState::RetryWait | LiveState::Queued | LiveState::Starting
    ) || e.auto_continuing;
    let dead_ms = v.exited_ms.unwrap_or(0);
    if v.liveness == Liveness::Dead
        && !v.state.is_terminal()
        && !continuing
        && !e.report_terminal
        && dead_ms >= PROCESS_DEAD_GRACE_MS
    {
        push(
            Rule::ProcessDead,
            Severity::Warn,
            0,
            0,
            Unit::Count,
            format!("{agent}/{proc}"),
            render(agent, "worker process exited without a final state".into()),
        );
    }
    // no_edits: a running worker whose task is to change files has made many
    // calls and no change. `observed` is the stage reached, not the call
    // count, so the notifier's doubling rule fires exactly at the second.
    if let Some(calls) = e.calls_without_edit {
        let limit = t.no_edit_calls;
        if limit > 0 && calls >= limit && v.steps_done == 0 && v.liveness != Liveness::Dead {
            let second = limit.saturating_mul(2);
            let (stage, body) = if calls >= second {
                (
                    second,
                    format!(
                        "{calls} tool calls and still no file change — stop it, check the brief \
                         and redispatch smaller, or transfer it"
                    ),
                )
            } else {
                (
                    limit,
                    format!(
                        "{calls} tool calls and no file change yet — send it a message to apply \
                         the decided approach now"
                    ),
                )
            };
            push(
                Rule::NoEdits,
                Severity::Warn,
                stage,
                limit,
                Unit::Count,
                agent.to_string(),
                render(agent, body),
            );
        }
    }
    drop(push);
    push_counters(e, t, agent, &dispatch, &mut out);
    out
}

/// The counter rules (failing calls, edit failures, retry storm, unknown
/// share): they need no heartbeat, so they also run for a queued agent.
fn push_counters(
    e: &Evidence,
    t: &Thresholds,
    agent: &str,
    dispatch: &str,
    out: &mut Vec<Finding>,
) {
    let Some(v) = e.view.as_ref() else { return };
    let mut push = |rule, severity, observed, threshold, unit, scope: String, message: String| {
        out.push(Finding {
            rule,
            severity,
            agent: agent.to_string(),
            dispatch: dispatch.to_string(),
            scope,
            observed,
            threshold,
            unit,
            message,
        });
    };

    // same_failing_call: a fingerprint failed `same_failing_calls` times in a row.
    if e.same_call_failures >= t.same_failing_calls {
        push(
            Rule::SameFailingCall,
            Severity::Warn,
            e.same_call_failures,
            t.same_failing_calls,
            Unit::Count,
            agent.to_string(),
            render(
                agent,
                format!(
                    "the same tool call failed {} times in a row",
                    e.same_call_failures
                ),
            ),
        );
    }

    // edit_failures: consecutive edit/write errors.
    if e.edit_failures >= t.edit_failures {
        push(
            Rule::EditFailures,
            Severity::Warn,
            e.edit_failures,
            t.edit_failures,
            Unit::Count,
            agent.to_string(),
            render(
                agent,
                format!("{} edit/write failures in a row", e.edit_failures),
            ),
        );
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
            why.push(format!(
                "retries {} >= {}",
                e.retries_10m, t.retry_storm_count
            ));
        }
        if by_wait {
            why.push(format!(
                "waiting {} >= {}",
                format_hms(e.retry_wait_ms),
                format_hms(t.retry_storm_wait_ms)
            ));
        }
        if by_cont {
            why.push(format!(
                "continuations {} >= {}",
                e.continuations, t.retry_storm_cont
            ));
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
        if pct > t.unknown_pct as f64
            && e.unknown_ms >= t.unknown_min_ms
            && e.coverage_ms >= 600_000
        {
            push(
                Rule::UnknownHigh,
                Severity::Info,
                pct.round() as u64,
                t.unknown_pct,
                Unit::Pct,
                agent.to_string(),
                render(
                    agent,
                    format!("{}% of elapsed time is unaccounted", pct.round() as u64),
                ),
            );
        }
    }
}

/// `1h02m`, `3m05s`, `42s` for finding messages (same shape as the strip).
pub fn format_hms(ms: u64) -> String {
    crate::util::duration::hms(ms / 1000)
}

#[cfg(test)]
pub(super) mod tests;
