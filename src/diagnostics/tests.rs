use super::*;

fn lines(run: &Path) -> Vec<Record> {
    let mut out = Vec::new();
    for name in ["events.2.jsonl", "events.1.jsonl", "events.jsonl"] {
        if let Ok(text) = fs::read_to_string(run.join(name)) {
            out.extend(
                text.lines()
                    .map(|s| serde_json::from_str::<Record>(s).unwrap()),
            );
        }
    }
    out
}

/// The unit-test process never calls `init`, so this is the disabled
/// path every production hook takes by default: nothing is allocated,
/// timed or queued.
#[test]
fn hooks_are_inert_while_disabled() {
    assert!(!enabled());
    let mut span = Span::new(Metric::ToolCall, Label::Bash);
    assert_eq!(span.id(), 0);
    assert!(span.shared.is_none() && span.started.is_none());
    span.finish(true);
    drop(span);
    emit(Metric::Queues, Label::None, Numbers::default());
    observe_duration(Metric::TickGap, Duration::from_millis(5));
    heartbeat();
    let _tui = tui_start();
    let mut body = Body::new(Label::Openai, 0);
    body.chunk(10);
    assert!(
        body.span.numbers.bytes.is_some(),
        "counted locally, never sent"
    );
    assert_eq!(current_parent(), 0);
}

#[test]
fn detail_fields_are_scrubbed_and_bounded() {
    let d = Detail::for_tool_call(
        "bash",
        &serde_json::json!({"command": "API_TOKEN=hunter2secret curl -H 'Authorization: Bearer abcDEF123456789xyz' https://user:pw@api.example.com/v1?key=sk-live0123456789abcdef && echo done"}),
    );
    let command = d.command.unwrap();
    assert!(command.chars().count() <= COMMAND_PREFIX_CAP, "{command}");
    assert!(command.starts_with("API_TOKEN=*** curl"), "{command}");
    for secret in [
        "hunter2secret",
        "abcDEF123456789xyz",
        "example.com",
        "user:pw",
        "sk-live",
    ] {
        assert!(!command.contains(secret), "{secret} in {command}");
    }
    assert_eq!(d.tool.as_deref(), Some("bash"));

    let d = Detail::for_tool_call(
        "read",
        &serde_json::json!({"path": "/home/someone/private/notes.txt"}),
    );
    assert_eq!(d.file.as_deref(), Some("notes.txt"));
    assert!(d.command.is_none());

    let d = Detail::for_tool_call(
        "mcp__github__search",
        &serde_json::json!({"query": "secret words"}),
    );
    assert_eq!(d.tool.as_deref(), Some("mcp__github__search"));
    assert!(d.command.is_none() && d.file.is_none());

    let long = format!(
        "HTTP 401: Bearer sk-ant-0123456789abcdefghij at https://gateway.internal/x {}",
        "x ".repeat(500)
    );
    let e = Detail::default().error(&long).error.unwrap();
    assert!(e.chars().count() <= DETAIL_CAP);
    assert!(
        !e.contains("sk-ant") && !e.contains("gateway.internal"),
        "{e}"
    );
    let id = "01a254cf-075d-7462-a1d6-678950997338";
    assert_eq!(Detail::default().session(id).session.as_deref(), Some(id));
    assert_eq!(
        Detail::default()
            .model("anthropic/claude-opus-4")
            .model
            .as_deref(),
        Some("anthropic/claude-opus-4")
    );
    assert!(Detail::default()
        .account("https://user@host/x")
        .account
        .is_none());
    assert!(Detail::default()
        .model("sk-ant-0123456789abcdefghij")
        .model
        .is_none());
    let multi = Detail::default()
        .reason("line one\nline\ttwo")
        .reason
        .unwrap();
    assert_eq!(multi, "line one line two");
}

#[test]
fn rotation_is_bounded_and_summary_admits_lost_history() {
    let home = tempfile::tempdir().unwrap();
    let run = home.path().join("run-fixture");
    fs::create_dir(&run).unwrap();
    let mut writer = RotatingWriter::new(&run, 1200).unwrap();
    let (tx, _) = mpsc::sync_channel(1);
    let shared = Shared {
        tx,
        started: Instant::now(),
        run_id: "fixture".into(),
        seq: AtomicU64::new(0),
        ids: AtomicU64::new(1),
        dropped: AtomicU64::new(0),
        writer_errors: AtomicU64::new(0),
        stop: AtomicBool::new(false),
        tui: AtomicBool::new(false),
        heartbeat_ms: AtomicU64::new(0),
        level: Level::Basic,
    };
    for _ in 0..50 {
        writer
            .write(&shared.record(
                Metric::ToolExecute,
                Label::Read,
                Outcome::Ok,
                1,
                Some(20.0),
                Numbers::default(),
            ))
            .unwrap();
    }
    for entry in fs::read_dir(&run).unwrap().flatten() {
        assert!(entry.metadata().unwrap().len() <= 1200);
    }
    assert!(lines(&run).len() < 50);
    let summary = summarize(&run).unwrap();
    assert_eq!(summary["incomplete"], true);
    assert_eq!(summary["groups"][0]["stats"]["p95_ms"], 20.0);
}

#[test]
fn full_run_summary_preserves_counts_when_detail_rotates() {
    let home = tempfile::tempdir().unwrap();
    let run = home.path().join("run-fixture");
    fs::create_dir(&run).unwrap();
    let mut writer = RotatingWriter::new(&run, 1200).unwrap();
    let (tx, _) = mpsc::sync_channel(1);
    let shared = Shared {
        tx,
        started: Instant::now(),
        run_id: "fixture".into(),
        seq: AtomicU64::new(0),
        ids: AtomicU64::new(1),
        dropped: AtomicU64::new(0),
        writer_errors: AtomicU64::new(0),
        stop: AtomicBool::new(false),
        tui: AtomicBool::new(false),
        heartbeat_ms: AtomicU64::new(0),
        level: Level::Basic,
    };
    writer
        .write(&shared.record(
            Metric::Run,
            Label::None,
            Outcome::Incomplete,
            0,
            None,
            Numbers::default(),
        ))
        .unwrap();
    writer
        .write(&shared.record(
            Metric::Resource,
            Label::None,
            Outcome::Ok,
            0,
            None,
            Numbers {
                rss_kib: Some(1024),
                peak_rss_kib: Some(2048),
                ..Default::default()
            },
        ))
        .unwrap();
    writer
        .write(&shared.record(
            Metric::EventLoopRecovered,
            Label::None,
            Outcome::Ok,
            0,
            Some(2400.0),
            Numbers::default(),
        ))
        .unwrap();
    for _ in 0..50 {
        writer
            .write(&shared.record(
                Metric::ToolExecute,
                Label::Read,
                Outcome::Ok,
                1,
                Some(20.0),
                Numbers::default(),
            ))
            .unwrap();
    }
    writer
        .write(&shared.record(
            Metric::Run,
            Label::None,
            Outcome::Ok,
            0,
            Some(100.0),
            Numbers::default(),
        ))
        .unwrap();
    let totals = std::mem::take(&mut writer.collector).value("fixture", 0, 0);
    write_summary(&run, &totals).unwrap();
    let summary = summarize(&run).unwrap();
    assert_eq!(summary["incomplete"], false);
    assert_eq!(summary["detail_history_incomplete"], true);
    assert_eq!(summary["summary_records"], 54);
    assert!(summary["records"].as_u64().unwrap() < 54);
    assert_eq!(summary["run_summaries"][0]["peak_rss_kib"], 2048);
    assert_eq!(summary["run_summaries"][0]["max_ui_stall_ms"], 2400);
    let group = summary["run_summaries"][0]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["operation"] == "tool_execute")
        .unwrap();
    assert_eq!(group["stats"]["count"], 50);
}

#[test]
fn full_run_summary_keeps_dropped_counts_even_when_details_are_gone() {
    let home = tempfile::tempdir().unwrap();
    let run = home.path().join("run-fixture");
    fs::create_dir(&run).unwrap();
    let mut collector = summary::Collector::default();
    let record = Record {
        schema_version: 1,
        timestamp: "2026-12-06T00:00:00Z".into(),
        run_id: "fixture".into(),
        build: "fixture-build".into(),
        pid: 1,
        seq: 0,
        uptime_ms: 1,
        operation: Metric::ProviderRequest,
        label: Label::Openai,
        outcome: Outcome::Error,
        span_id: 1,
        parent_span_id: 0,
        duration_ms: Some(10.0),
        numbers: Numbers::default(),
        dropped_total: 7,
        writer_errors: 2,
        ui_phase: None,
        detail: None,
    };
    for _ in 0..3 {
        collector.push(&record);
    }
    write_summary(&run, &collector.value("fixture", 7, 2)).unwrap();
    let summary = summarize(&run).unwrap();
    assert_eq!(summary["dropped_records"], 7);
    assert_eq!(summary["writer_errors"], 2);
    assert_eq!(summary["incomplete"], true);
    assert_eq!(summary["detail_history_incomplete"], true);
}

#[test]
fn overflow_is_nonblocking_and_reported_on_shutdown() {
    let home = tempfile::tempdir().unwrap();
    let (guard, run) = start(&home.path().join("private"), 2048, 1, Level::Basic).unwrap();
    for _ in 0..30_000 {
        guard.shared.send(guard.shared.record(
            Metric::Queues,
            Label::None,
            Outcome::Ok,
            0,
            None,
            Numbers::default(),
        ));
    }
    assert!(guard.shared.dropped.load(Relaxed) > 0);
    drop(guard);
    // `Guard::drop` waits at most 1.5 s on purpose (shutdown never blocks);
    // a starved writer thread may finish after that, so wait for its
    // final step (`active` is removed after `completed` is written).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while run.join("active").exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(!run.join("active").exists());
    assert!(run.join("completed").exists());
    assert!(
        summarize(&run).unwrap()["dropped_records"]
            .as_u64()
            .unwrap()
            > 0
    );
}

#[test]
fn independent_monitor_detects_and_recovers_without_a_tokio_tick() {
    let home = tempfile::tempdir().unwrap();
    let (guard, run) = start(&home.path().join("private"), 20_000, 32, Level::Basic).unwrap();
    guard.shared.tui.store(true, Relaxed);
    let deadline = Instant::now() + Duration::from_secs(4);
    while !lines(&run)
        .iter()
        .any(|r| r.operation == Metric::EventLoopStalled)
    {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(30));
    }
    guard
        .shared
        .heartbeat_ms
        .store(guard.shared.now_ms(), Relaxed);
    let deadline = Instant::now() + Duration::from_secs(1);
    while !lines(&run)
        .iter()
        .any(|r| r.operation == Metric::EventLoopRecovered)
    {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(guard);
    let recovered = lines(&run)
        .into_iter()
        .find(|r| r.operation == Metric::EventLoopRecovered)
        .unwrap();
    assert!(
        recovered.duration_ms.unwrap() >= 2000.0,
        "recovery must retain the full stall duration"
    );
}

#[test]
fn fresh_heartbeats_do_not_report_stalls() {
    let home = tempfile::tempdir().unwrap();
    let (guard, run) = start(&home.path().join("private"), 20_000, 32, Level::Basic).unwrap();
    guard.shared.tui.store(true, Relaxed);
    for _ in 0..12 {
        guard
            .shared
            .heartbeat_ms
            .store(guard.shared.now_ms(), Relaxed);
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(guard);
    assert!(!lines(&run)
        .iter()
        .any(|r| r.operation == Metric::EventLoopStalled));
}

#[test]
fn prune_bounds_completed_and_abandoned_runs_but_keeps_live_runs() {
    let home = tempfile::tempdir().unwrap();
    for n in 0..10 {
        let dir = home.path().join(format!("run-{n:02}"));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("completed"), b"").unwrap();
    }
    for name in ["run-unknown", "run-active"] {
        fs::create_dir(home.path().join(name)).unwrap();
    }
    for n in 0..10 {
        let dir = home.path().join(format!("run-dead-{n:02}"));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("active"), b"4294967295\n").unwrap();
    }
    fs::write(
        home.path().join("run-active/active"),
        format!("{}\n", std::process::id()),
    )
    .unwrap();
    prune(home.path());
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 17);
    assert!(home.path().join("run-unknown").exists());
    assert!(home.path().join("run-active").exists());
}

#[cfg(unix)]
#[test]
fn permissions_are_private_and_symlinks_are_rejected() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("private");
    let (guard, run) = start(&dir, 20_000, 32, Level::Basic).unwrap();
    drop(guard);
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(run.join("events.jsonl"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    symlink(&dir, home.path().join("link")).unwrap();
    assert!(start(&home.path().join("link"), 2000, 1, Level::Basic).is_err());
}
