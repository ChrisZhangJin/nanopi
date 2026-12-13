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
        id: "a1".into(),
        label: None,
        state: "running".into(),
        elapsed_secs: 90,
        quiet_secs: Some(40),
        last: None,
        provider,
    }
}

fn pstate(
    failures: u32,
    continuations: u32,
    cooldown_until: Option<u64>,
) -> crate::mode::agents_strip::ProviderState {
    crate::mode::agents_strip::ProviderState {
        failures,
        continuations,
        category: "transport error".into(),
        diag: Default::default(),
        cooldown_until,
        last_failure_at: None,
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
        diag: Default::default(),
        at,
        kind,
        category: category.map(str::to_string),
        count: None,
        wait_secs: None,
        attempt: Some(1),
    };
    let streak = [
        ev(1_000, Kind::AttemptStart, None),
        ev(2_000, Kind::ProviderFailure, Some("rate limited")),
        ev(3_000, Kind::ProviderFailure, Some("rate limited")),
    ];
    let warn_at = |events: &[Event], now: u64| {
        deterministic_warning(&status(ProviderState::from_events(events, now)))
    };
    assert!(
        warn_at(&streak, 4_000).is_some_and(|w| w.starts_with("2 provider failures")),
        "fresh repeated failures warn"
    );
    assert_eq!(
        warn_at(&streak, 3_000 + STALE_STREAK_MS + 1),
        None,
        "an old streak must decay, not warn forever"
    );

    let mut recovered = streak.to_vec();
    recovered.push(ev(4_000, Kind::Recovered, None));
    assert_eq!(
        warn_at(&recovered, 4_500),
        None,
        "a success clears the streak"
    );
}

/// Deterministic warning without any LLM: repeated failures warn,
/// a single failure does not, and a running process with no failure
/// evidence is never reported as provider-healthy or failed.
#[test]
fn warning_is_deterministic_and_needs_no_model() {
    assert_eq!(
        deterministic_warning(&status(None)),
        None,
        "no failure evidence: nothing to say"
    );
    assert_eq!(
        deterministic_warning(&status(Some(pstate(1, 0, None)))),
        None
    );
    let w = deterministic_warning(&status(Some(pstate(2, 1, None)))).unwrap();
    assert!(
        w.contains("2 provider failures") && w.contains("1 automatic continuations"),
        "{w}"
    );
    assert!(
        deterministic_warning(&status(Some(pstate(1, 2, None)))).is_some(),
        "prolonged retries"
    );
}

#[test]
fn provider_line_reports_cooldown_from_the_clock() {
    let s = status(Some(pstate(2, 1, Some(100_000))));
    let line = provider_line(&s, 70_000).unwrap();
    assert!(
        line.contains("2 failures") && line.contains("cooldown 30s left"),
        "{line}"
    );
    assert!(provider_line(&s, 100_000).unwrap().contains("no cooldown"));
    assert_eq!(provider_line(&status(None), 0), None);
}

/// Design §2.4 cadence: visible live agents read at 1 s, hidden at 5 s,
/// ended agents once (their view is final). The UI tick itself never reads.
#[test]
fn timeline_reads_follow_the_visible_and_hidden_cadence() {
    let t0 = Instant::now();
    assert!(
        timeline_scan_due(None, t0, true, true),
        "first read is due at once"
    );
    assert!(
        !timeline_scan_due(Some(t0), t0 + Duration::from_millis(120), true, true),
        "a 120 ms tick does not read"
    );
    assert!(timeline_scan_due(
        Some(t0),
        t0 + TIMELINE_SCAN_VISIBLE,
        true,
        true
    ));
    assert!(
        !timeline_scan_due(Some(t0), t0 + Duration::from_secs(4), false, true),
        "hidden agents wait 5 s"
    );
    assert!(timeline_scan_due(
        Some(t0),
        t0 + TIMELINE_SCAN_HIDDEN,
        false,
        true
    ));
    assert!(
        !timeline_scan_due(Some(t0), t0 + Duration::from_secs(600), true, false),
        "an ended agent is not re-read"
    );
    assert!(
        timeline_scan_due(None, t0, true, false),
        "but its final view is read once"
    );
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
    assert!(!warning_scan_due(
        Some(t0),
        t0 + Duration::from_millis(990),
        1
    ));
    // At exactly the interval the scan runs again.
    assert!(warning_scan_due(Some(t0), t0 + WARNING_SCAN_INTERVAL, 1));
    // No live agents: never due, whatever the clock says.
    assert!(!warning_scan_due(None, t0 + WARNING_SCAN_INTERVAL * 10, 0));
    assert!(!warning_scan_due(
        Some(t0),
        t0 + WARNING_SCAN_INTERVAL * 10,
        0
    ));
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
    assert!(
        announce(&s, &mut warned),
        "surfaced at the first scan after the failure"
    );
    let ticks_between = next_scan
        .saturating_duration_since(failure_lands)
        .as_millis()
        + u128::from(tick.as_millis());
    assert!(ticks_between < 2000, "{ticks_between} ms > 2 s budget");
    assert!(
        !announce(&s, &mut warned),
        "same state is not re-announced on later scans"
    );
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
    assert!(
        tick(&s, &mut warned),
        "first tick at the threshold announces it"
    );
    assert!(!tick(&s, &mut warned));
    assert!(!tick(&s, &mut warned));
    assert!(
        !tick(&s, &mut warned),
        "same failure state is announced once, not per tick"
    );
}

/// The watcher never declares a worker healthy because its process is
/// alive: no provider evidence means no positive claim either way.
#[test]
fn alive_without_evidence_is_neither_healthy_nor_failed() {
    let s = status(None);
    assert_eq!(deterministic_warning(&s), None);
    assert_eq!(
        provider_line(&s, 0),
        None,
        "no provider line rather than a 'healthy' line"
    );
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
        assert_eq!(
            unknown_share(&lines, &mut cache, t0 + Duration::from_secs(i)),
            first
        );
    }
    assert_eq!(cache.computed, 1, "unchanged lines are never reduced again");
    // New lines inside the spacing: the old value stands.
    lines.push(TimelineLine::new(Kind::Progress, p, 2, 5_000));
    unknown_share(&lines, &mut cache, t0 + Duration::from_secs(31));
    assert_eq!(
        cache.computed, 2,
        "the first change after the spacing recomputes"
    );
    lines.push(TimelineLine::new(Kind::Progress, p, 3, 6_000));
    unknown_share(&lines, &mut cache, t0 + Duration::from_secs(32));
    assert_eq!(cache.computed, 2, "a change inside UNKNOWN_EVERY waits");
    unknown_share(
        &lines,
        &mut cache,
        t0 + Duration::from_secs(32) + UNKNOWN_EVERY,
    );
    assert_eq!(cache.computed, 3);
}

/// An `auto_continue` event holds `process_dead` for its wait plus the
/// grace; any later event, or no event, does not.
#[test]
fn auto_continue_pending_follows_the_event_log() {
    use crate::agent::worker_events::{append, Event, Kind};
    let d = tempfile::tempdir().unwrap();
    let ev = |at: u64, kind: Kind, wait: Option<u64>| Event {
        diag: Default::default(),
        at,
        kind,
        category: None,
        count: Some(1),
        wait_secs: wait,
        attempt: Some(1),
    };
    assert!(!auto_continue_pending(d.path(), 1_000_000), "no events");
    append(d.path(), &ev(1_000_000, Kind::ProviderFailure, None)).unwrap();
    assert!(
        !auto_continue_pending(d.path(), 1_000_001),
        "a failure alone is not a pending continuation"
    );
    append(d.path(), &ev(1_000_000, Kind::AutoContinue, Some(30))).unwrap();
    let until = 1_000_000 + 30_000 + AUTO_CONTINUE_GRACE_MS;
    assert!(auto_continue_pending(d.path(), until - 1));
    assert!(
        !auto_continue_pending(d.path(), until),
        "wait and grace elapsed"
    );
    append(d.path(), &ev(1_010_000, Kind::Resume, None)).unwrap();
    assert!(
        !auto_continue_pending(d.path(), 1_010_001),
        "the next attempt already wrote"
    );
}
