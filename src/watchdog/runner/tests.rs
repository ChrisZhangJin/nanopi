use super::*;
use std::time::Duration;

/// No live agent: the scan never reads files and returns nothing.
#[test]
fn scan_is_idle_without_live_agents() {
    let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
    let out = scan(&mut state, &[], Instant::now(), None);
    assert_eq!(out, ScanOutput::default());
    assert!(state.scan_at.is_none());
}

fn live_entry(dir: &std::path::Path, now: Instant) -> AgentEntry {
    AgentEntry {
        route: Default::default(),
        id: "a3".into(),
        pid: None,
        transcript_start: None,
        state: crate::agent_registry::AgentState::Running,
        started: now - Duration::from_secs(5),
        finished: None,
        dir: dir.to_path_buf(),
    }
}

/// Put a ready view into the state, as a finished background read would.
fn with_view(state: &mut WatchdogState, entry: &AgentEntry, view: LiveView) {
    state.timelines.insert(
        entry.id.clone(),
        AgentTimelineCache {
            dir: entry.dir.clone(),
            state: None,
            pending: None,
            last_read: Some(Instant::now()),
            view: Some(view),
            counters: (0, 0, 0),
            expect: None,
            unknown: None,
            recorded: RecordedCalls::default(),
            durations: TranscriptDurations::default(),
            final_read: false,
            failure_runs: (0, 0),
            unknown_cache: UnknownCache::default(),
            planned_steps: None,
            terminal_steps: None,
            edits: Default::default(),
            calls_without_edit: None,
        },
    );
}

#[test]
fn terminal_info_is_visible_with_no_live_workers() {
    let dir = tempfile::tempdir().unwrap();
    let now = Instant::now();
    let mut entry = live_entry(dir.path(), now);
    entry.state = crate::agent_registry::AgentState::Stopped;
    let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
    with_view(&mut state, &entry, LiveView::default());
    state.timelines.get_mut(&entry.id).unwrap().terminal_steps = Some((1, 2));
    let out = scan(&mut state, std::slice::from_ref(&entry), now, None);
    assert!(out.lines.is_empty() && out.registry.is_empty());
    assert_eq!(
        state.info_line(&entry.id).as_deref(),
        Some("⊙ a3: steps_unreported: 1/2 planned steps submitted")
    );
}

fn headers_open(started: u64, req: u32, span: u32) -> Vec<TimelineLine> {
    use crate::agent::worker_timeline::{Id, Ids, Kind, Phase};
    let p = Id::from_hex("01000000000000000000000000000001").unwrap();
    vec![
        TimelineLine::new(Kind::Boot, p, 1, 0),
        TimelineLine::new(Kind::Begin, p, 2, started)
            .span(span, Phase::Headers)
            .ids(Ids {
                req: Some(req),
                ..Ids::default()
            }),
    ]
}

/// Rule 1/2/6: an info finding (headers_slow) never reaches the
/// scrollback or the registry; it is the agent's info marker while it
/// holds and vanishes, with no `cleared`, when it is gone. A second slow
/// request of the same agent is the same key.
#[test]
fn info_stays_off_the_scrollback_and_registry_and_shows_in_place() {
    use crate::agent::worker_timeline::live_view;
    let dir = tempfile::tempdir().unwrap();
    let now = Instant::now();
    let entry = live_entry(dir.path(), now);
    let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
    with_view(
        &mut state,
        &entry,
        live_view(&headers_open(0, 1, 0), 50_000),
    );
    let out = scan(&mut state, std::slice::from_ref(&entry), now, None);
    assert!(out.lines.is_empty() && out.registry.is_empty(), "{out:?}");
    assert_eq!(
        state.info_marker("a3").as_deref(),
        Some("⊙ headers_slow 50s")
    );
    assert!(state
        .info_line("a3")
        .unwrap()
        .contains("waiting 50s for response headers"));
    // Another slow request: still nothing out, still one marker.
    with_view(
        &mut state,
        &entry,
        live_view(&headers_open(0, 2, 5), 70_000),
    );
    let out = scan(
        &mut state,
        std::slice::from_ref(&entry),
        now + Duration::from_secs(1),
        None,
    );
    assert_eq!(out, ScanOutput::default());
    assert_eq!(state.info_notes("a3").len(), 1);
    // Condition gone: marker gone, no cleared line.
    with_view(
        &mut state,
        &entry,
        LiveView {
            liveness: crate::agent::worker_timeline::Liveness::Alive,
            has_worker: true,
            ..LiveView::default()
        },
    );
    let out = scan(
        &mut state,
        std::slice::from_ref(&entry),
        now + Duration::from_secs(2),
        None,
    );
    assert_eq!(out, ScanOutput::default(), "no cleared for info");
    assert!(state.info_marker("a3").is_none());
    assert!(state.info_line("a3").is_none());
}

/// Rule 1/6: a warning goes to the scrollback and to the registry once;
/// its cooldown repeat is scrollback only; its `cleared` is scrollback only.
#[test]
fn warn_reaches_the_registry_exactly_once() {
    use crate::agent::worker_timeline::{live_view, Id, Kind};
    let dir = tempfile::tempdir().unwrap();
    let now = Instant::now();
    let entry = live_entry(dir.path(), now);
    let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
    let p = Id::from_hex("01000000000000000000000000000001").unwrap();
    let boot = vec![TimelineLine::new(Kind::Boot, p, 1, 0)];
    with_view(&mut state, &entry, live_view(&boot, 181_000));
    let out = scan(&mut state, std::slice::from_ref(&entry), now, None);
    assert_eq!(
        out.registry,
        vec!["[watchdog] a3: no heartbeat for 3m01s but the process is alive".to_string()]
    );
    assert_eq!(out.lines.len(), 1);
    assert_eq!(out.lines[0].1, Tone::Warn);
    assert!(
        state.info_marker("a3").is_none(),
        "a warning is not an info marker"
    );
    for s in 1..=5u64 {
        let out = scan(
            &mut state,
            std::slice::from_ref(&entry),
            now + Duration::from_secs(s),
            None,
        );
        assert_eq!(out, ScanOutput::default(), "scan {s}");
    }
    let later = now + crate::watchdog::WATCHDOG_COOLDOWN + Duration::from_secs(6);
    let out = scan(&mut state, std::slice::from_ref(&entry), later, None);
    assert_eq!(out.lines.len(), 1, "cooldown repeat in the scrollback");
    assert!(out.registry.is_empty(), "but not a second registry note");
    with_view(&mut state, &entry, live_view(&boot, 1_000));
    let out = scan(
        &mut state,
        std::slice::from_ref(&entry),
        later + Duration::from_secs(1),
        None,
    );
    assert_eq!(
        out.lines,
        vec![("⊙ a3: heartbeat_lost_alive cleared".to_string(), Tone::Info)]
    );
    assert!(out.registry.is_empty(), "cleared is scrollback only");
}

/// The running tool's expected duration is shown only for the span it
/// was looked up for and only with a baseline; `tool_overrun` uses the
/// same expectation and names the class and the usual time.
#[test]
fn expected_duration_follows_the_running_span() {
    use crate::agent::worker_timeline::{live_view, Id, Kind, Phase, ToolKind};
    let dir = tempfile::tempdir().unwrap();
    let now = Instant::now();
    let entry = live_entry(dir.path(), now);
    let p = Id::from_hex("01000000000000000000000000000001").unwrap();
    let lines = vec![
        TimelineLine::new(Kind::Boot, p, 1, 0),
        TimelineLine::new(Kind::Begin, p, 2, 0)
            .span(4, Phase::Tool)
            .tool(ToolKind::Bash),
    ];
    let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
    with_view(&mut state, &entry, live_view(&lines, 72_000));
    assert!(
        state.expect_line("a3").is_none(),
        "no baseline: nothing shown"
    );
    let x = |calls| ToolExpect {
        class: "cargo test".into(),
        calls,
        avg_ms: 45_000,
    };
    state.timelines.get_mut("a3").unwrap().expect = Some(((Some(p), 4), x(0)));
    assert!(
        state.expect_line("a3").is_none(),
        "a class with no calls shows nothing"
    );
    state.timelines.get_mut("a3").unwrap().expect = Some(((Some(p), 4), x(7)));
    assert_eq!(
        state.expect_line("a3").as_deref(),
        Some("cargo test · 1m12s / expected ~45s")
    );
    assert_eq!(state.expect_hint("a3").as_deref(), Some("expected ~45s"));
    // Another span is running now: the cached expectation is stale.
    state.timelines.get_mut("a3").unwrap().expect = Some(((Some(p), 3), x(7)));
    assert!(state.expect_line("a3").is_none());

    // 6m10s against ~45s: past max(2m15s, 2m45s) = info, shown in place.
    state.timelines.get_mut("a3").unwrap().expect = Some(((Some(p), 4), x(7)));
    state.timelines.get_mut("a3").unwrap().view = Some(live_view(&lines, 370_000));
    let out = scan(&mut state, std::slice::from_ref(&entry), now, None);
    assert!(
        out.lines.iter().all(|(l, _)| !l.contains("cargo test")),
        "info stays off the scrollback: {out:?}"
    );
    let line = state.info_line("a3").unwrap();
    assert!(
        line.contains("a3: cargo test running 6m10s, usually ~45s"),
        "{line}"
    );
}

/// Rule 4: `report.md` front matter with a terminal state is read as such.
#[test]
fn report_front_matter_terminal_state_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    assert!(!report_is_terminal(dir.path()), "no report yet");
    std::fs::write(
        dir.path().join("report.md"),
        "---\nid: a3\nstate: running\n---\n",
    )
    .unwrap();
    assert!(!report_is_terminal(dir.path()));
    std::fs::write(
        dir.path().join("report.md"),
        "---\nid: a3\nstate: done\nended: x\n---\n# Report\n",
    )
    .unwrap();
    assert!(report_is_terminal(dir.path()));
}

/// Rule 4 end to end: a dead worker whose report says done is not reported.
#[test]
fn dead_worker_with_a_done_report_is_not_reported() {
    use crate::agent::worker_timeline::{live_view, Id, Kind, Outcome};
    let dir = tempfile::tempdir().unwrap();
    let now = Instant::now();
    let entry = live_entry(dir.path(), now);
    let sup = Id::from_hex("09000000000000000000000000000009").unwrap();
    let child = Id::from_hex("01000000000000000000000000000001").unwrap();
    let d = Id::from_hex("07000000000000000000000000000007").unwrap();
    let lines = vec![
        TimelineLine::new(Kind::RunStart, sup, 0, 0).dispatch(d),
        TimelineLine::new(Kind::ProcStart, sup, 1, 0)
            .dispatch(d)
            .target(child),
        TimelineLine::new(Kind::Boot, child, 0, 0),
        TimelineLine::new(Kind::ProcExit, sup, 2, 1_000)
            .dispatch(d)
            .target(child)
            .outcome(Outcome::Ok),
    ];
    std::fs::write(
        dir.path().join("report.md"),
        "---\nid: a3\nstate: done\n---\n",
    )
    .unwrap();
    let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
    with_view(&mut state, &entry, live_view(&lines, 120_000));
    assert_eq!(
        scan(&mut state, std::slice::from_ref(&entry), now, None),
        ScanOutput::default()
    );
    // Without the report it would be reported.
    std::fs::remove_file(dir.path().join("report.md")).unwrap();
    let out = scan(
        &mut state,
        std::slice::from_ref(&entry),
        now + Duration::from_secs(1),
        None,
    );
    assert_eq!(out.registry.len(), 1, "{out:?}");
}

/// A legacy worker (no timeline) with repeated provider failures warns
/// once per failure state, inside the scan interval gate.
#[test]
fn legacy_worker_warns_once_through_the_scan() {
    let dir = tempfile::tempdir().unwrap();
    let ev = |at: u64, kind: &str| {
        serde_json::json!({"at": at, "kind": kind, "category": "rate limited", "attempt": 1})
            .to_string()
    };
    let now_ms = crate::provider::health::now();
    let body = [
        ev(now_ms - 3_000, "attempt_start"),
        ev(now_ms - 2_000, "provider_failure"),
        ev(now_ms - 1_000, "provider_failure"),
    ]
    .join("\n")
        + "\n";
    std::fs::write(dir.path().join(crate::agent::worker_events::FILE), body).unwrap();
    let now = Instant::now();
    let entry = AgentEntry {
        route: Default::default(),
        id: "a1".into(),
        pid: None,
        transcript_start: None,
        state: crate::agent_registry::AgentState::Running,
        started: now - Duration::from_secs(5),
        finished: None,
        dir: dir.path().to_path_buf(),
    };
    let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
    let out = scan(&mut state, std::slice::from_ref(&entry), now, None);
    assert_eq!(out.lines.len(), 1, "{out:?}");
    assert!(
        out.lines[0].0.starts_with("⚠ a1 · 2 provider failures"),
        "{out:?}"
    );
    assert_eq!(out.lines[0].1, Tone::Warn);
    assert!(
        out.registry.is_empty(),
        "legacy warnings stay in the scrollback"
    );
    // Inside the interval: no scan at all.
    assert_eq!(
        scan(
            &mut state,
            std::slice::from_ref(&entry),
            now + Duration::from_millis(120),
            None
        ),
        ScanOutput::default()
    );
    // Next interval, same state: not repeated.
    let later = now + super::super::evidence::WARNING_SCAN_INTERVAL;
    assert!(scan(&mut state, std::slice::from_ref(&entry), later, None)
        .lines
        .is_empty());
}

/// A queued agent is not judged, however stale its (pre-queue) view is.
#[test]
fn queued_agent_is_not_reported() {
    use crate::agent::worker_timeline::{live_view, Id, Kind};
    let dir = tempfile::tempdir().unwrap();
    let now = Instant::now();
    let mut entry = live_entry(dir.path(), now);
    entry.state = crate::agent_registry::AgentState::Queued;
    let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
    let p = Id::from_hex("01000000000000000000000000000001").unwrap();
    with_view(
        &mut state,
        &entry,
        live_view(&[TimelineLine::new(Kind::Boot, p, 1, 0)], 181_000),
    );
    assert_eq!(
        scan(&mut state, std::slice::from_ref(&entry), now, None),
        ScanOutput::default()
    );
    entry.state = crate::agent_registry::AgentState::Running;
    let out = scan(
        &mut state,
        std::slice::from_ref(&entry),
        now + Duration::from_secs(1),
        None,
    );
    assert_eq!(
        out.registry.len(),
        1,
        "the same view is judged once it runs: {out:?}"
    );
}

/// An agent that ended gets no `cleared` line and no later repeat, even
/// with no other live agent to drive a scan.
#[test]
fn ended_agent_gets_no_cleared_or_repeat() {
    use crate::agent::worker_timeline::{live_view, Id, Kind};
    let dir = tempfile::tempdir().unwrap();
    let now = Instant::now();
    let mut entry = live_entry(dir.path(), now);
    let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
    let p = Id::from_hex("01000000000000000000000000000001").unwrap();
    with_view(
        &mut state,
        &entry,
        live_view(&[TimelineLine::new(Kind::Boot, p, 1, 0)], 181_000),
    );
    let out = scan(&mut state, std::slice::from_ref(&entry), now, None);
    assert_eq!(out.line_agents, vec!["a3".to_string()]);
    assert_eq!(out.lines.len(), 1);
    entry.state = crate::agent_registry::AgentState::Completed;
    assert_eq!(
        scan(
            &mut state,
            std::slice::from_ref(&entry),
            now + Duration::from_secs(2),
            None
        ),
        ScanOutput::default()
    );
    assert_eq!(state.notifier.active(), 0);
    // Running again (a reactivation) is a fresh anomaly, not a repeat or clear.
    entry.state = crate::agent_registry::AgentState::Running;
    let out = scan(
        &mut state,
        std::slice::from_ref(&entry),
        now + crate::watchdog::WATCHDOG_COOLDOWN * 2,
        None,
    );
    assert!(
        out.lines.iter().all(|(l, _)| !l.contains("cleared")),
        "{out:?}"
    );
}

/// Two nanopi processes watching the same run print and send the
/// warning once between them; a later cooldown repeat is also once.
#[test]
fn two_processes_on_one_run_report_once() {
    use crate::agent::worker_timeline::{live_view, Id, Kind};
    let run = tempfile::tempdir().unwrap();
    std::fs::write(run.path().join("run.pid"), std::process::id().to_string()).unwrap();
    let agent_dir = run.path().join("a3");
    std::fs::create_dir(&agent_dir).unwrap();
    let now = Instant::now();
    let entry = live_entry(&agent_dir, now);
    let p = Id::from_hex("01000000000000000000000000000001").unwrap();
    let view = live_view(&[TimelineLine::new(Kind::Boot, p, 1, 0)], 181_000);
    let mut a = WatchdogState::new(crate::config::WatchdogConfig::default());
    let mut b = WatchdogState::new(crate::config::WatchdogConfig::default());
    with_view(&mut a, &entry, view.clone());
    with_view(&mut b, &entry, view);
    let oa = scan(&mut a, std::slice::from_ref(&entry), now, None);
    let ob = scan(&mut b, std::slice::from_ref(&entry), now, None);
    assert_eq!(oa.registry.len() + ob.registry.len(), 1, "{oa:?} {ob:?}");
    assert_eq!(oa.lines.len() + ob.lines.len(), 1);
    // Cooldown repeat: one line between them, still no second registry note.
    let later = now + crate::watchdog::WATCHDOG_COOLDOWN + Duration::from_secs(6);
    let oa = scan(&mut a, std::slice::from_ref(&entry), later, None);
    let ob = scan(&mut b, std::slice::from_ref(&entry), later, None);
    assert_eq!(oa.lines.len() + ob.lines.len(), 1, "{oa:?} {ob:?}");
    assert!(oa.registry.is_empty() && ob.registry.is_empty());
    let markers = std::fs::read_dir(run.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(".watchdog-"))
        .count();
    assert_eq!(markers, 2, "first + one repeat");
}

/// A notice still queued for an idle prompt is dropped once its agent ended.
#[test]
fn queued_lines_of_an_ended_agent_are_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let now = Instant::now();
    let mut entry = live_entry(dir.path(), now);
    let mut lines = vec![
        ("⊙ a3: x".to_string(), 1u8, "a3".to_string()),
        ("legacy".to_string(), 2u8, String::new()),
        ("⊙ a9: y".to_string(), 3u8, "a9".to_string()),
    ];
    drop_ended_lines(&mut lines, std::slice::from_ref(&entry));
    assert_eq!(
        lines.iter().map(|l| l.2.as_str()).collect::<Vec<_>>(),
        ["a3", ""],
        "a9 is not in the registry, a3 is live"
    );
    entry.state = crate::agent_registry::AgentState::Completed;
    drop_ended_lines(&mut lines, std::slice::from_ref(&entry));
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].0, "legacy");
}
