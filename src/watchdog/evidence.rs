//! Evidence the watchdog reads about live agents: the incremental timeline
//! read, journal-derived retry counters, transcript failure runs, the
//! unknown-time share, and the legacy provider-failure warning for workers
//! without a timeline.

use std::time::{Duration, Instant};

use serde_json::Value;

use crate::agent_registry::AgentEntry;

use super::baseline::RunKey;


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
pub fn timeline_scan_due(last_read: Option<Instant>, now: Instant, visible: bool, live: bool) -> bool {
    if !live {
        return last_read.is_none();
    }
    let every = if visible { TIMELINE_SCAN_VISIBLE } else { TIMELINE_SCAN_HIDDEN };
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
pub fn retry_counters(lines: &[crate::agent::worker_timeline::TimelineLine], now_mono: u64) -> (u64, u64, u64) {
    use crate::agent::worker_timeline::{Kind, Phase, Projection};
    let cont = lines.iter().rev().find(|l| l.k == Kind::ProcStart).and_then(|l| l.cont).map_or(0, u64::from);
    let Some(proc) = lines.iter().rev().find(|l| l.k == Kind::Boot).map(|l| l.proc) else { return (0, 0, cont) };
    let projection = Projection::new(lines);
    let own_now = lines.iter().filter(|l| l.proc == proc).map(|l| l.mono).max().unwrap_or(0);
    let age = |mono: u64| match projection.mono(proc, mono) {
        Some(at) => i64::try_from(now_mono).unwrap_or(i64::MAX).saturating_sub(at).max(0).unsigned_abs(),
        None => own_now.saturating_sub(mono),
    };
    let window = 10 * 60_000;
    let mut count = 0u64;
    let mut wait = 0u64;
    for l in lines.iter().filter(|l| l.k == Kind::Begin && l.ph == Some(Phase::RetryWait) && l.proc == proc) {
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
    let Some(last) = events.last() else { return false };
    last.kind == Kind::AutoContinue
        && now_ms < last.at.saturating_add(last.wait_secs.unwrap_or(0).saturating_mul(1000)).saturating_add(AUTO_CONTINUE_GRACE_MS)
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
    Some(format!("provider: {} failures, {} continuations, last {}, {cool}", p.failures, p.continuations, p.category))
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
                .find(|l| l.kind != crate::mode::agent_detail::LineKind::Dim && !l.text.trim().is_empty())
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
    let Ok(mut file) = std::fs::File::open(transcript) else { return (0, 0) };
    let Ok(len) = file.metadata().map(|m| m.len()) else { return (0, 0) };
    // Only the tail matters for a run; cap the read.
    let start = from.max(len.saturating_sub(1024 * 1024));
    if file.seek(SeekFrom::Start(start)).is_err() { return (0, 0) }
    let mut text = String::new();
    if file.read_to_string(&mut text).is_err() { return (0, 0) }

    // tool_call id -> (tool name, fingerprint) for the calls seen so far.
    let mut calls = std::collections::HashMap::<String, (String, Option<[u8; 16]>)>::new();
    let mut edit_run = 0u64;
    let mut same_run = 0u64;
    let mut same_fp: Option<[u8; 16]> = None;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        match v["type"].as_str() {
            Some("tool_call") => {
                let name = v["tool_name"].as_str().unwrap_or("tool").to_string();
                let fp = v.get("arguments").map(|a| key.fingerprint(&name, a));
                if let Some(id) = v["id"].as_str() {
                    calls.insert(id.to_string(), (name, fp));
                }
            }
            Some("tool_result") => {
                let Some(id) = v["tool_call_id"].as_str() else { continue };
                let Some((name, fp)) = calls.get(id).cloned() else { continue };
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
mod transcript_feed_tests {
    //! Design §3.2 feeds: `edit_failures` and `same_failing_call` read from the
    //! transcript in memory, and T23 holds end to end on a real file.
    use super::*;
    use crate::watchdog::notifier::WatchdogNotifier;
    use crate::watchdog::rules::{Finding, Rule, Severity, Unit};
    use serde_json::json;

    const SECRET: &str = "sk-SYNTHETIC-SECRET-7f3a91";

    fn write_transcript(dir: &std::path::Path, lines: &[serde_json::Value]) -> std::path::PathBuf {
        let path = dir.join("transcript.jsonl");
        let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&path, body).unwrap();
        path
    }

    /// Three identical failing bash calls with a secret in the arguments, then
    /// an edit failure run. Counts come out right and nothing secret is read out.
    #[test]
    fn t23_secret_in_args_stays_in_memory_and_counts_are_right() {
        let dir = tempfile::tempdir().unwrap();
        let args = json!({"command": format!("curl -H 'Authorization: {SECRET}' https://h/x")});
        let mut lines = Vec::new();
        for i in 0..3 {
            let id = format!("b{i}");
            lines.push(json!({"type":"tool_call","id":id,"tool_name":"bash","arguments":args}));
            lines.push(json!({"type":"tool_result","tool_call_id":id,"is_error":true}));
        }
        for i in 0..4 {
            let id = format!("e{i}");
            lines.push(json!({"type":"tool_call","id":id,"tool_name":"edit","arguments":{"path":"x.rs","oldText":SECRET}}));
            lines.push(json!({"type":"tool_result","tool_call_id":id,"is_error":true}));
        }
        let path = write_transcript(dir.path(), &lines);
        let key = RunKey::random();
        let (edit, same) = failure_runs(&path, &key, 0);
        assert_eq!(edit, 4, "four edit failures in a row");
        assert_eq!(same, 4, "the latest run is the four identical failing edits, not the bash run");

        // Same bash call three times in a row, last in the file.
        let mut tail = Vec::new();
        for i in 0..3 {
            let id = format!("t{i}");
            tail.push(json!({"type":"tool_call","id":id,"tool_name":"bash","arguments":args}));
            tail.push(json!({"type":"tool_result","tool_call_id":id,"is_error":true}));
        }
        let path = write_transcript(dir.path(), &tail);
        let (_, same) = failure_runs(&path, &key, 0);
        assert_eq!(same, 3);

        // No file the watchdog writes, and no finding built from the run, holds the secret.
        let finding = Finding {
            rule: Rule::SameFailingCall, severity: Severity::Warn, agent: "a3".into(),
            dispatch: String::new(), scope: String::new(), observed: same, threshold: 3, unit: Unit::Count,
            message: format!("a3: the same bash call failed {same} times in a row"),
        };
        let mut n = WatchdogNotifier::default();
        let rendered = format!("{:?} {:?}", n.observe("d1", &[finding], std::time::Instant::now()), path);
        assert!(!rendered.contains(SECRET));
        // The watchdog writes nothing into the worker directory: the only file
        // there is the transcript it reads, and it is never rewritten.
        let names: Vec<String> = std::fs::read_dir(dir.path()).unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["transcript.jsonl"], "no watchdog file is written");
    }

    /// The fingerprint depends on the process's run key: a second process sees a
    /// different value for the same call, so cross-process correlation is impossible.
    #[test]
    fn fingerprints_differ_across_processes() {
        let dir = tempfile::tempdir().unwrap();
        let lines: Vec<_> = (0..3).flat_map(|i| {
            let id = format!("c{i}");
            [
                json!({"type":"tool_call","id":id,"tool_name":"bash","arguments":{"command":"make"}}),
                json!({"type":"tool_result","tool_call_id":id,"is_error":true}),
            ]
        }).collect();
        let path = write_transcript(dir.path(), &lines);
        let a = RunKey::random();
        let b = RunKey::random();
        assert_eq!(failure_runs(&path, &a, 0).1, 3);
        assert_eq!(failure_runs(&path, &b, 0).1, 3, "the same run is counted under either key");
        // The raw value is run-keyed: a's fingerprint is not b's.
        assert_ne!(a.fingerprint("bash", &json!({"command":"make"})), b.fingerprint("bash", &json!({"command":"make"})));
    }

    /// Finding 26: `same_failing_call` counts identical failing calls of any
    /// tool, and a different call in between breaks the run.
    #[test]
    fn same_failing_call_tracks_every_tool() {
        let dir = tempfile::tempdir().unwrap();
        let mut lines = Vec::new();
        for i in 0..3 {
            let id = format!("r{i}");
            lines.push(json!({"type":"tool_call","id":id,"tool_name":"read","arguments":{"path":"missing.rs"}}));
            lines.push(json!({"type":"tool_result","tool_call_id":id,"is_error":true}));
        }
        let path = write_transcript(dir.path(), &lines);
        assert_eq!(failure_runs(&path, &RunKey::random(), 0).1, 3, "three identical failing reads");

        // A different failing call in the middle restarts the run.
        let mut mixed = lines.clone();
        mixed.insert(2, json!({"type":"tool_call","id":"g","tool_name":"grep","arguments":{"pattern":"x"}}));
        mixed.insert(3, json!({"type":"tool_result","tool_call_id":"g","is_error":true}));
        let path = write_transcript(dir.path(), &mixed);
        assert_eq!(failure_runs(&path, &RunKey::random(), 0).1, 2, "the grep failure broke the read run");
    }

    /// A success resets the edit run.
    #[test]
    fn a_successful_edit_resets_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let mut lines = Vec::new();
        for i in 0..3 {
            lines.push(json!({"type":"tool_call","id":format!("f{i}"),"tool_name":"edit","arguments":{}}));
            lines.push(json!({"type":"tool_result","tool_call_id":format!("f{i}"),"is_error":true}));
        }
        lines.push(json!({"type":"tool_call","id":"ok","tool_name":"write","arguments":{}}));
        lines.push(json!({"type":"tool_result","tool_call_id":"ok"}));
        let path = write_transcript(dir.path(), &lines);
        assert_eq!(failure_runs(&path, &RunKey::random(), 0).0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::worker_timeline::{Id, Kind, TimelineLine};

    fn id(n: u8) -> Id {
        Id::from_hex(&format!("{n:02x}").repeat(16)).unwrap()
    }

    #[test]
    fn snapshot_reads_only_live_agents_and_their_last_activity() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("a1");
        let done = dir.path().join("a2");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(&done).unwrap();
        std::fs::write(
            live.join("transcript.jsonl"),
            serde_json::json!({"type":"tool_call","id":"c","timestamp":"t","tool_name":"bash","arguments":{"command":"cargo test"}}).to_string() + "\n",
        )
        .unwrap();
        let now = Instant::now();
        let entry = |id: &str, dir: &std::path::Path, state| AgentEntry {
            route: Default::default(),
            id: id.into(),
            pid: None,
            transcript_start: None,
            state,
            started: now - Duration::from_secs(90),
            finished: None,
            dir: dir.to_path_buf(),
        };
        let s = snapshot(
            &[
                entry("a1", &live, crate::agent_registry::AgentState::Running),
                entry("a2", &done, crate::agent_registry::AgentState::Completed),
            ],
            now,
        );
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].id, "a1");
        assert_eq!(s[0].state, "running");
        assert_eq!(s[0].last.as_deref(), Some("⚙ bash(cargo test)"));
        assert_eq!(s[0].elapsed_secs, 90);
    }

    fn status(provider: Option<crate::mode::agents_strip::ProviderState>) -> AgentStatus {
        AgentStatus {
            id: "a1".into(), label: None, state: "running".into(), elapsed_secs: 90,
            quiet_secs: Some(40), last: None, provider,
        }
    }

    fn pstate(failures: u32, continuations: u32, cooldown_until: Option<u64>) -> crate::mode::agents_strip::ProviderState {
        crate::mode::agents_strip::ProviderState {
            failures, continuations, category: "transport error".into(), diag: Default::default(), cooldown_until, last_failure_at: None,
        }
    }

    /// S1, end to end through the watch path: two failures warn while fresh;
    /// once the streak is older than STALE_STREAK_MS with no later event, the
    /// derived state is gone and no "provider failures" warning remains.
    /// A success (Recovered) also clears it. Explicit timestamps, no sleeping.
    #[test]
    fn s1_old_failure_streak_decays_and_success_clears_it() {
        use crate::agent::worker_events::{Event, Kind};
        use crate::mode::agents_strip::{ProviderState, STALE_STREAK_MS};
        let ev = |at: u64, kind: Kind, category: Option<&str>| Event {
            diag: Default::default(), at, kind, category: category.map(str::to_string), count: None, wait_secs: None, attempt: Some(1),
        };
        let streak = [
            ev(1_000, Kind::AttemptStart, None),
            ev(2_000, Kind::ProviderFailure, Some("rate limited")),
            ev(3_000, Kind::ProviderFailure, Some("rate limited")),
        ];
        let warn_at = |events: &[Event], now: u64| {
            deterministic_warning(&status(ProviderState::from_events(events, now)))
        };
        assert!(warn_at(&streak, 4_000).is_some_and(|w| w.starts_with("2 provider failures")), "fresh repeated failures warn");
        assert_eq!(warn_at(&streak, 3_000 + STALE_STREAK_MS + 1), None, "an old streak must decay, not warn forever");

        let mut recovered = streak.to_vec();
        recovered.push(ev(4_000, Kind::Recovered, None));
        assert_eq!(warn_at(&recovered, 4_500), None, "a success clears the streak");
    }

    /// Deterministic warning without any LLM: repeated failures warn,
    /// a single failure does not, and a running process with no failure
    /// evidence is never reported as provider-healthy or failed.
    #[test]
    fn warning_is_deterministic_and_needs_no_model() {
        assert_eq!(deterministic_warning(&status(None)), None, "no failure evidence: nothing to say");
        assert_eq!(deterministic_warning(&status(Some(pstate(1, 0, None)))), None);
        let w = deterministic_warning(&status(Some(pstate(2, 1, None)))).unwrap();
        assert!(w.contains("2 provider failures") && w.contains("1 automatic continuations"), "{w}");
        assert!(deterministic_warning(&status(Some(pstate(1, 2, None)))).is_some(), "prolonged retries");
    }

    #[test]
    fn provider_line_reports_cooldown_from_the_clock() {
        let s = status(Some(pstate(2, 1, Some(100_000))));
        let line = provider_line(&s, 70_000).unwrap();
        assert!(line.contains("2 failures") && line.contains("cooldown 30s left"), "{line}");
        assert!(provider_line(&s, 100_000).unwrap().contains("no cooldown"));
        assert_eq!(provider_line(&status(None), 0), None);
    }

    /// Design §2.4 cadence: visible live agents read at 1 s, hidden at 5 s,
    /// ended agents once (their view is final). The UI tick itself never reads.
    #[test]
    fn timeline_reads_follow_the_visible_and_hidden_cadence() {
        let t0 = Instant::now();
        assert!(timeline_scan_due(None, t0, true, true), "first read is due at once");
        assert!(!timeline_scan_due(Some(t0), t0 + Duration::from_millis(120), true, true), "a 120 ms tick does not read");
        assert!(timeline_scan_due(Some(t0), t0 + TIMELINE_SCAN_VISIBLE, true, true));
        assert!(!timeline_scan_due(Some(t0), t0 + Duration::from_secs(4), false, true), "hidden agents wait 5 s");
        assert!(timeline_scan_due(Some(t0), t0 + TIMELINE_SCAN_HIDDEN, false, true));
        assert!(!timeline_scan_due(Some(t0), t0 + Duration::from_secs(600), true, false), "an ended agent is not re-read");
        assert!(timeline_scan_due(None, t0, true, false), "but its final view is read once");
    }

    /// A failure recorded at time `f` is surfaced by the first scan after
    /// `f`: with a scan due at every 120 ms UI tick, the warning shows
    /// within one interval (~1 s), never 2 s or more, and a repeat tick
    /// with the same warning text queues nothing new (dedupe is the
    /// caller's `{id}:{warning}` set).
    #[test]
    fn warning_scan_is_throttled_and_failure_latency_stays_under_2s() {
        let tick = Duration::from_millis(120);
        let t0 = Instant::now();
        // First tick with live agents: due at once.
        assert!(warning_scan_due(None, t0, 1));
        // 120 ms later: inside the 1 s window, no file I/O on this tick.
        assert!(!warning_scan_due(Some(t0), t0 + tick, 1));
        assert!(!warning_scan_due(Some(t0), t0 + Duration::from_millis(990), 1));
        // At exactly the interval the scan runs again.
        assert!(warning_scan_due(Some(t0), t0 + WARNING_SCAN_INTERVAL, 1));
        // No live agents: never due, whatever the clock says.
        assert!(!warning_scan_due(None, t0 + WARNING_SCAN_INTERVAL * 10, 0));
        assert!(!warning_scan_due(Some(t0), t0 + WARNING_SCAN_INTERVAL * 10, 0));
        // Worst case: a failure lands just after a scan. The next due scan is
        // a full interval later, so the warning appears within ~1 s + one
        // tick, i.e. under 2 s, and it announces exactly once.
        let failure_lands = t0 + Duration::from_millis(1);
        let next_scan = t0 + WARNING_SCAN_INTERVAL;
        let mut warned = std::collections::HashSet::<String>::new();
        let s = status(Some(pstate(2, 0, None)));
        let announce = |st: &AgentStatus, warned: &mut std::collections::HashSet<String>| -> bool {
            deterministic_warning(st).is_some_and(|w| warned.insert(format!("{}:{w}", st.id)))
        };
        assert!(announce(&s, &mut warned), "surfaced at the first scan after the failure");
        let ticks_between = next_scan.saturating_duration_since(failure_lands).as_millis() + u128::from(tick.as_millis());
        assert!(ticks_between < 2000, "{ticks_between} ms > 2 s budget");
        assert!(!announce(&s, &mut warned), "same state is not re-announced on later scans");
    }

    /// Fake clock: the deterministic warning is produced from the snapshot
    /// alone, so it appears at the first tick after failures, with no model
    /// call and no schedule wait; a repeat tick produces nothing new.
    #[test]
    fn warning_is_available_on_the_next_tick_without_a_model() {
        let mut warned = std::collections::HashSet::<String>::new();
        // Returns true only when this tick newly announces a warning.
        let tick = |st: &AgentStatus, warned: &mut std::collections::HashSet<String>| -> bool {
            deterministic_warning(st).is_some_and(|w| warned.insert(format!("{}:{w}", st.id)))
        };
        let mut s = status(Some(pstate(1, 0, None)));
        assert!(!tick(&s, &mut warned), "one failure is not yet a warning");
        s.provider = Some(pstate(2, 0, Some(9_000)));
        assert!(tick(&s, &mut warned), "first tick at the threshold announces it");
        assert!(!tick(&s, &mut warned));
        assert!(!tick(&s, &mut warned));
        assert!(!tick(&s, &mut warned), "same failure state is announced once, not per tick");
    }

    /// The watcher never declares a worker healthy because its process is
    /// alive: no provider evidence means no positive claim either way.
    #[test]
    fn alive_without_evidence_is_neither_healthy_nor_failed() {
        let s = status(None);
        assert_eq!(deterministic_warning(&s), None);
        assert_eq!(provider_line(&s, 0), None, "no provider line rather than a 'healthy' line");
    }

    #[test]
    fn unknown_share_is_computed_from_memory_and_only_on_change() {
        let p = id(1);
        let d = id(7);
        let mut lines = vec![
            TimelineLine::new(Kind::RunStart, p, 0, 0).dispatch(d),
            TimelineLine::new(Kind::Boot, p, 1, 0),
        ];
        let mut cache = UnknownCache::default();
        let t0 = Instant::now();
        let first = unknown_share(&lines, &mut cache, t0);
        assert!(first.is_some());
        assert_eq!(cache.computed, 1);
        // Same lines: no recomputation however often the scan runs.
        for i in 1..30 {
            assert_eq!(unknown_share(&lines, &mut cache, t0 + Duration::from_secs(i)), first);
        }
        assert_eq!(cache.computed, 1, "unchanged lines are never reduced again");
        // New lines inside the spacing: the old value stands.
        lines.push(TimelineLine::new(Kind::Progress, p, 2, 5_000));
        unknown_share(&lines, &mut cache, t0 + Duration::from_secs(31));
        assert_eq!(cache.computed, 2, "the first change after the spacing recomputes");
        lines.push(TimelineLine::new(Kind::Progress, p, 3, 6_000));
        unknown_share(&lines, &mut cache, t0 + Duration::from_secs(32));
        assert_eq!(cache.computed, 2, "a change inside UNKNOWN_EVERY waits");
        unknown_share(&lines, &mut cache, t0 + Duration::from_secs(32) + UNKNOWN_EVERY);
        assert_eq!(cache.computed, 3);
    }

    /// An `auto_continue` event holds `process_dead` for its wait plus the
    /// grace; any later event, or no event, does not.
    #[test]
    fn auto_continue_pending_follows_the_event_log() {
        use crate::agent::worker_events::{append, Event, Kind};
        let d = tempfile::tempdir().unwrap();
        let ev = |at: u64, kind: Kind, wait: Option<u64>| Event {
            diag: Default::default(), at, kind, category: None, count: Some(1), wait_secs: wait, attempt: Some(1),
        };
        assert!(!auto_continue_pending(d.path(), 1_000_000), "no events");
        append(d.path(), &ev(1_000_000, Kind::ProviderFailure, None)).unwrap();
        assert!(!auto_continue_pending(d.path(), 1_000_001), "a failure alone is not a pending continuation");
        append(d.path(), &ev(1_000_000, Kind::AutoContinue, Some(30))).unwrap();
        let until = 1_000_000 + 30_000 + AUTO_CONTINUE_GRACE_MS;
        assert!(auto_continue_pending(d.path(), until - 1));
        assert!(!auto_continue_pending(d.path(), until), "wait and grace elapsed");
        append(d.path(), &ev(1_010_000, Kind::Resume, None)).unwrap();
        assert!(!auto_continue_pending(d.path(), 1_010_001), "the next attempt already wrote");
    }
}
