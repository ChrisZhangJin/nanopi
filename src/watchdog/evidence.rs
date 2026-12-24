//! Evidence the watchdog reads about live agents: the incremental timeline
//! read, journal-derived retry counters, transcript failure runs, the
//! unknown-time share, and the legacy provider-failure warning for workers
//! without a timeline.

use std::time::{Duration, Instant};

use serde_json::Value;

use crate::agent_registry::AgentEntry;

use super::baseline::RunKey;

pub mod edits;

/// One live agent as the warning scan sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStatus {
    pub id: String,
    pub label: Option<String>,
    pub state: String,
    pub elapsed_secs: u64,
    /// Seconds since its transcript last changed (`None`: no transcript).
    pub quiet_secs: Option<u64>,
    /// Its most recent activity line, if any.
    pub last: Option<String>,
    /// Deterministic provider-failure signals from the worker's events.
    pub provider: Option<crate::mode::agents_strip::ProviderState>,
}

/// How often the deterministic warning scan reads agent files. Short enough
/// that a failure is reported within seconds; long enough that a 120 ms UI
/// tick never does file I/O for every agent.
pub const WARNING_SCAN_INTERVAL: Duration = Duration::from_secs(1);

/// Whether this UI tick may run the warning scan (`runner::scan`'s gate,
/// kept here so tests drive the real cadence the UI uses). Only live agents
/// make the scan worth anything, and a tick runs it at most once per
/// [`WARNING_SCAN_INTERVAL`]: a failure recorded just before a due tick is
/// picked up by that tick's snapshot, so the worst-case warning latency is
/// one interval (1 s), inside the 2 s determinism budget.
pub fn warning_scan_due(last_scan: Option<Instant>, now: Instant, live: usize) -> bool {
    live > 0 && last_scan.is_none_or(|t| now >= t + WARNING_SCAN_INTERVAL)
}

/// Refresh cadence of the live timeline read (design §2.4): visible agents
/// at 1 Hz, hidden or collapsed ones at 5 s. The UI tick never reads files.
pub const TIMELINE_SCAN_VISIBLE: Duration = Duration::from_secs(1);
pub const TIMELINE_SCAN_HIDDEN: Duration = Duration::from_secs(5);

/// Whether one agent's timeline should be read on this tick. Same gate as
/// [`warning_scan_due`]: a read is due when the last one is old enough, and
/// never for an agent that has already ended (its view is final).
pub fn timeline_scan_due(
    last_read: Option<Instant>,
    now: Instant,
    visible: bool,
    live: bool,
) -> bool {
    if !live {
        return last_read.is_none();
    }
    let every = if visible {
        TIMELINE_SCAN_VISIBLE
    } else {
        TIMELINE_SCAN_HIDDEN
    };
    last_read.is_none_or(|t| now >= t + every)
}

/// Counters the watchdog needs that the live view does not carry, derived
/// from the journal lines already in memory (design §3.2): provider retries in
/// the last 10 minutes of the current process, their planned wait, and the
/// dispatch's continuation count. Numbers only.
///
/// `now_mono` is on the supervisor's axis; a child's `mono` is on its own
/// process clock. Each retry is projected onto the supervisor axis through
/// the reducer's [`Projection`](crate::agent::worker_timeline::Projection);
/// a child that cannot be placed (no `proc_start`) is measured on its own
/// axis, with its last line as "now" (finding 3). `cont` is the supervisor's
/// count from the last `proc_start`, never a child's own line.
pub fn retry_counters(
    lines: &[crate::agent::worker_timeline::TimelineLine],
    now_mono: u64,
) -> (u64, u64, u64) {
    use crate::agent::worker_timeline::{Kind, Phase, Projection};
    let cont = lines
        .iter()
        .rev()
        .find(|l| l.k == Kind::ProcStart)
        .and_then(|l| l.cont)
        .map_or(0, u64::from);
    let Some(proc) = lines
        .iter()
        .rev()
        .find(|l| l.k == Kind::Boot)
        .map(|l| l.proc)
    else {
        return (0, 0, cont);
    };
    let projection = Projection::new(lines);
    let own_now = lines
        .iter()
        .filter(|l| l.proc == proc)
        .map(|l| l.mono)
        .max()
        .unwrap_or(0);
    let age = |mono: u64| match projection.mono(proc, mono) {
        Some(at) => i64::try_from(now_mono)
            .unwrap_or(i64::MAX)
            .saturating_sub(at)
            .max(0)
            .unsigned_abs(),
        None => own_now.saturating_sub(mono),
    };
    let window = 10 * 60_000;
    let mut count = 0u64;
    let mut wait = 0u64;
    for l in lines
        .iter()
        .filter(|l| l.k == Kind::Begin && l.ph == Some(Phase::RetryWait) && l.proc == proc)
    {
        if age(l.mono) <= window {
            count += 1;
            wait += l.wait_ms.unwrap_or(0);
        }
    }
    (count, wait, cont)
}

/// The reconciled unknown share for `unknown_high`, from the journal lines
/// the incremental reader already holds (finding 10): no file is re-read.
/// The reducer runs again only when lines changed since the last call, and
/// at most once per [`UNKNOWN_EVERY`] while they keep changing (the rule
/// needs ten minutes of coverage, so a 10 s old share is fresh enough).
#[derive(Debug, Default)]
pub struct UnknownCache {
    /// `(line count, last line's (proc, seq))` the value was computed from.
    seen: Option<(usize, Option<(crate::agent::worker_timeline::Id, u64)>)>,
    at: Option<Instant>,
    value: Option<(Option<f64>, u64, u64)>,
    /// How many times the reducer actually ran (tests).
    pub computed: u64,
}

/// Minimum spacing between two `unknown_high` reductions of one agent.
pub const UNKNOWN_EVERY: Duration = Duration::from_secs(10);

pub fn unknown_share(
    lines: &[crate::agent::worker_timeline::TimelineLine],
    cache: &mut UnknownCache,
    now: Instant,
) -> Option<(Option<f64>, u64, u64)> {
    let key = (lines.len(), lines.last().map(|l| (l.proc, l.seq)));
    if cache.seen == Some(key) {
        return cache.value;
    }
    if cache.value.is_some() && cache.at.is_some_and(|t| now < t + UNKNOWN_EVERY) {
        return cache.value;
    }
    cache.seen = Some(key);
    cache.at = Some(now);
    cache.value = if lines.is_empty() {
        None
    } else {
        cache.computed += 1;
        let sum = crate::agent::worker_timeline::aggregate(lines);
        Some((sum.unknown_pct(), sum.unknown_ms, sum.coverage_ms))
    };
    cache.value
}

/// Whether the active tool or job has produced output (design §3.2): the
/// `out_bytes` of its open span is set once bash output has grown. Pure.
pub fn tool_has_output(view: &crate::agent::worker_timeline::LiveView) -> bool {
    super::baseline::active_tool(view).is_some_and(|s| s.out_bytes.unwrap_or(0) > 0)
}

/// Read one worker's live timeline: the incremental journal plus the
/// short-lived `timeline.live` snapshot (design §2.4, §1.3). Blocking I/O:
/// call it from `spawn_blocking`, never from the UI tick.
///
/// `reader` keeps the journal offset between reads, so each call reads only
/// the bytes appended since the previous one. Lines accumulate in
/// `lines` (in-memory, bounded by the worker's 20 MiB journal cap), and the
/// returned view is derived from them on `now_mono`, the supervisor's axis.
pub fn read_timeline(
    dir: &std::path::Path,
    reader: &mut crate::agent::worker_timeline::TimelineReader,
    lines: &mut Vec<crate::agent::worker_timeline::TimelineLine>,
    now_mono: u64,
) -> crate::agent::worker_timeline::LiveView {
    use crate::agent::worker_timeline::{live_view, LiveSnapshot, Projection, LIVE_FILE};
    let poll = reader.poll();
    if poll.reset {
        lines.clear();
    }
    lines.extend(poll.lines);
    let mut view = live_view(lines, now_mono);
    // `timeline.live` is a replaced file of at most 4 KiB (design §2.4).
    let path = dir.join(LIVE_FILE);
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() <= 4096 {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Ok(snapshot) = serde_json::from_str::<LiveSnapshot>(&text) {
                    view.apply_snapshot(&snapshot, &Projection::new(lines), now_mono);
                }
            }
        }
    }
    view
}

/// How long after an auto-continuation's own wait the supervisor may still
/// take to start the next process (queue for a permit, spawn) before a dead
/// child counts as lost.
pub const AUTO_CONTINUE_GRACE_MS: u64 = 60_000;

/// Whether the newest event of the worker's `events.jsonl` is an
/// `auto_continue` whose wait plus [`AUTO_CONTINUE_GRACE_MS`] has not passed
/// at `now_ms` (unix ms). A later event of any other kind means the next
/// attempt already wrote something, so the hold ends.
pub fn auto_continue_pending(dir: &std::path::Path, now_ms: u64) -> bool {
    use crate::agent::worker_events::{tail, Kind};
    let events = tail(dir, 8);
    let Some(last) = events.last() else {
        return false;
    };
    last.kind == Kind::AutoContinue
        && now_ms
            < last
                .at
                .saturating_add(last.wait_secs.unwrap_or(0).saturating_mul(1000))
                .saturating_add(AUTO_CONTINUE_GRACE_MS)
}

/// Consecutive provider failures that make a worker "repeatedly failing".
pub const REPEATED_FAILURES: u32 = 2;
/// A continuation count at or above this, while the worker still is not
/// recovered, counts as a prolonged retry run.
pub const PROLONGED_CONTINUATIONS: u32 = 2;

/// Deterministic warning for one agent. Needs no LLM. Returns `None` when
/// the failure signals are below the thresholds. A running process alone is
/// never treated as healthy: the check looks at failure evidence only, and
/// a quiet worker is still reported as quiet, not as failed.
pub fn deterministic_warning(s: &AgentStatus) -> Option<String> {
    let p = s.provider.as_ref()?;
    // A failure streak that repeats, or a continuation run that keeps going.
    if p.failures >= REPEATED_FAILURES || p.continuations >= PROLONGED_CONTINUATIONS {
        let mut text = format!("{} provider failures: {}", p.failures, p.category);
        if p.continuations > 0 {
            text.push_str(&format!(", {} automatic continuations", p.continuations));
        }
        Some(text)
    } else {
        None
    }
}

/// One line summarising an agent's provider-failure state.
pub fn provider_line(s: &AgentStatus, now_ms: u64) -> Option<String> {
    let p = s.provider.as_ref()?;
    let cool = match p.cooldown_until {
        Some(t) if t > now_ms => format!("cooldown {}s left", (t - now_ms).div_ceil(1000)),
        _ => "no cooldown".into(),
    };
    Some(format!(
        "provider: {} failures, {} continuations, last {}, {cool}",
        p.failures, p.continuations, p.category
    ))
}

/// Snapshot every live agent. Reads only metadata and a bounded tail.
pub fn snapshot(entries: &[AgentEntry], now: Instant) -> Vec<AgentStatus> {
    let rows = crate::mode::agent_detail::collect_rows(entries, now);
    entries
        .iter()
        .filter(|e| !e.state.is_terminal())
        .map(|e| {
            let transcript = e.dir.join("transcript.jsonl");
            let quiet_secs = std::fs::metadata(&transcript)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .map(|d| d.as_secs());
            let (tail, cut) = crate::mode::agents_strip::read_tail_lines(&transcript);
            let last = crate::mode::agent_detail::panel_lines(&tail, cut)
                .into_iter()
                .rev()
                // Skip Dim lines (card status, prompt bodies): the last call,
                // reply or error is the agent's last activity.
                .find(|l| {
                    l.kind != crate::mode::agent_detail::LineKind::Dim && !l.text.trim().is_empty()
                })
                .map(|l| crate::mode::agents_strip::truncate_to_width(&l.text, 160));
            let row = rows.iter().find(|r| r.id == e.id);
            AgentStatus {
                id: e.id.clone(),
                label: row.and_then(|r| r.label.clone().or(r.role.clone())),
                state: e.state.as_str().to_string(),
                elapsed_secs: now.saturating_duration_since(e.started).as_secs(),
                quiet_secs,
                last,
                provider: crate::mode::agents_strip::ProviderState::from_events(
                    &crate::agent::worker_events::tail(&e.dir, 200),
                    crate::provider::health::now(),
                ),
            }
        })
        .collect()
}

/// Consecutive `edit`/`write` failures at the end of a worker's transcript
/// (design §3.2 `edit_failures`). Reads the tool name and `is_error` only; a
/// success of either tool resets the run, and no argument or output text is
/// kept. Also returns, for `same_failing_call`, the fingerprint of the most
/// recent run of identical failing calls (any tool), computed with `key` in
/// memory.
pub fn failure_runs(transcript: &std::path::Path, key: &RunKey, from: u64) -> (u64, u64) {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(transcript) else {
        return (0, 0);
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return (0, 0);
    };
    // Only the tail matters for a run; cap the read.
    let start = from.max(len.saturating_sub(1024 * 1024));
    if file.seek(SeekFrom::Start(start)).is_err() {
        return (0, 0);
    }
    let mut text = String::new();
    if file.read_to_string(&mut text).is_err() {
        return (0, 0);
    }

    // tool_call id -> (tool name, fingerprint) for the calls seen so far.
    let mut calls = std::collections::HashMap::<String, (String, Option<[u8; 16]>)>::new();
    let mut edit_run = 0u64;
    let mut same_run = 0u64;
    let mut same_fp: Option<[u8; 16]> = None;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match v["type"].as_str() {
            Some("tool_call") => {
                let name = v["tool_name"].as_str().unwrap_or("tool").to_string();
                let fp = v.get("arguments").map(|a| key.fingerprint(&name, a));
                if let Some(id) = v["id"].as_str() {
                    calls.insert(id.to_string(), (name, fp));
                }
            }
            Some("tool_result") => {
                let Some(id) = v["tool_call_id"].as_str() else {
                    continue;
                };
                let Some((name, fp)) = calls.get(id).cloned() else {
                    continue;
                };
                let failed = v["is_error"].as_bool() == Some(true);
                if matches!(name.as_str(), "edit" | "write") {
                    edit_run = if failed { edit_run + 1 } else { 0 };
                }
                // Every tool, not only `bash` (design §3.3 "同一工具调用"):
                // the fingerprint already covers the tool name, so a run is
                // consecutive failures of one identical call of any tool.
                match (failed, fp) {
                    (true, Some(f)) if same_fp == Some(f) => same_run += 1,
                    (true, Some(f)) => {
                        same_fp = Some(f);
                        same_run = 1;
                    }
                    _ => {
                        same_fp = None;
                        same_run = 0;
                    }
                }
            }
            _ => {}
        }
    }
    (edit_run, same_run)
}

#[cfg(test)]
mod transcript_feed_tests;

#[cfg(test)]
mod tests;
