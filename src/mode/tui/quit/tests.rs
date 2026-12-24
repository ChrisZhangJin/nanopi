use super::*;
use crate::mode::tui::tests::mkapp;

fn work(agents: usize, tasks: usize, jobs: usize) -> LiveWork {
    LiveWork {
        agents: (0..agents)
            .map(|i| LiveAgent {
                id: format!("a{i}"),
                label: format!("agent{i}"),
                dir: PathBuf::from("/tmp"),
                state: crate::agent_registry::AgentState::Running,
                pid: Some(1),
                elapsed_secs: 65,
            })
            .collect(),
        tasks: (0..tasks)
            .map(|i| LiveTask {
                id: i as u32 + 1,
                text: format!("task{i}"),
                due_in_secs: 30,
                due_unix: 0,
            })
            .collect(),
        jobs: (0..jobs)
            .map(|i| LiveJob {
                short_id: format!("j-{i}"),
                label: None,
                elapsed_ms: 0,
            })
            .collect(),
    }
}

fn key(code: KeyCode, m: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, m)
}

#[test]
fn quit_without_work_exits_directly() {
    let mut app = mkapp();
    assert!(matches!(
        request_quit(&mut app, LiveWork::default()),
        Some(KeyAction::Exit)
    ));
    assert!(app.quit_confirm.is_none());
}

#[test]
fn quit_with_work_asks_by_default() {
    for setting in [None, Some("ask"), Some("bogus")] {
        let mut app = mkapp();
        app.settings_file.on_quit_with_work = setting.map(Into::into);
        assert!(
            request_quit(&mut app, work(1, 0, 0)).is_none(),
            "{setting:?}"
        );
        assert!(app.quit_confirm.is_some());
        assert!(dock_overlay_open(&app));
    }
}

#[cfg(unix)]
#[test]
fn quit_with_keep_setting_keeps_without_overlay() {
    let mut app = mkapp();
    app.settings_file.on_quit_with_work = Some("keep".into());
    let w = work(1, 1, 0);
    match request_quit(&mut app, w.clone()) {
        Some(KeyAction::QuitKeep(got)) => assert_eq!(got, w),
        other => panic!("{other:?}"),
    }
    assert!(app.quit_confirm.is_none());
}

#[test]
fn quit_with_stop_setting_skips_overlay() {
    let mut app = mkapp();
    app.settings_file.on_quit_with_work = Some("stop".into());
    let w = work(0, 1, 0);
    match request_quit(&mut app, w.clone()) {
        Some(KeyAction::QuitStop(got)) => assert_eq!(got, w),
        other => panic!("{other:?}"),
    }
    assert!(app.quit_confirm.is_none());
}

#[test]
fn overlay_keys_esc_cancel_and_ctrl_c_stop() {
    let mut app = mkapp();
    request_quit(&mut app, work(1, 1, 1));
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Esc, KeyModifiers::NONE)),
        KeyAction::Nothing
    ));
    assert!(app.quit_confirm.is_none());

    request_quit(&mut app, work(1, 1, 1));
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        KeyAction::QuitStop(_)
    ));
    assert!(app.quit_confirm.is_none());

    // Enter on the default (first) item keeps on unix, stops
    // elsewhere; the item after it stops; the last cancels.
    request_quit(&mut app, work(1, 0, 0));
    let enter = interpret_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE));
    #[cfg(unix)]
    assert!(matches!(enter, KeyAction::QuitKeep(_)), "{enter:?}");
    #[cfg(not(unix))]
    assert!(matches!(enter, KeyAction::QuitStop(_)), "{enter:?}");
    #[cfg(unix)]
    {
        request_quit(&mut app, work(1, 0, 0));
        interpret_key(&mut app, key(KeyCode::Down, KeyModifiers::NONE));
        assert!(matches!(
            interpret_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE)),
            KeyAction::QuitStop(_)
        ));
    }
    request_quit(&mut app, work(1, 0, 0));
    for _ in 1..QuitChoice::ALL.len() {
        interpret_key(&mut app, key(KeyCode::Down, KeyModifiers::NONE));
    }
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE)),
        KeyAction::Nothing
    ));
    assert!(app.quit_confirm.is_none());
}

#[test]
fn overlay_lines_cap_at_three_and_note_jobs() {
    let [a, t, j] = quit_confirm_lines(&work(5, 0, 2));
    assert_eq!(
        a,
        "  agents: agent0 (1m05s), agent1 (1m05s), agent2 (1m05s) … +2"
    );
    assert_eq!(t, "  tasks:  none");
    assert_eq!(j, "  jobs:   j-0, j-1  (jobs stop on quit)");
    let [_, t, _] = quit_confirm_lines(&work(0, 1, 0));
    assert_eq!(t, "  tasks:  #1 task0 (in 30s)");
}

#[test]
fn quit_menu_lists_keep_stop_cancel() {
    let c = QuitConfirm::new(work(1, 0, 0));
    let labels: Vec<_> = c.menu.visible().iter().map(|i| i.label.clone()).collect();
    #[cfg(unix)]
    assert_eq!(
        labels,
        [
            "Keep them running and quit (resume this session to collect them)",
            "Stop everything and quit",
            "Don't quit (Esc)"
        ]
    );
    #[cfg(not(unix))]
    assert_eq!(labels, ["Stop everything and quit", "Don't quit (Esc)"]);
}

#[test]
fn signals_route_hup_to_keep_and_term_to_stop() {
    #[cfg(unix)]
    {
        use crate::mode::exit_signal::{EXIT_SIGHUP, EXIT_SIGTERM};
        assert_eq!(signal_quit_mode(EXIT_SIGHUP), Some(SignalQuit::Keep));
        assert_eq!(signal_quit_mode(EXIT_SIGTERM), Some(SignalQuit::Stop));
    }
    assert_eq!(signal_quit_mode(0), None);
    assert_eq!(signal_quit_mode(1), None);
}

/// A signal exit after `/quit` already recorded, or with no work in
/// flight, writes nothing.
#[test]
fn quit_on_signal_skips_recorded_or_idle_exits() {
    let home = crate::TempNanopiHome::new();
    let path = home.path().join("s.jsonl");
    session::open_or_create_at(&path, home.path(), "m", "http://x").unwrap();
    let slot: Arc<Mutex<Option<Agent>>> = Arc::new(Mutex::new(None));
    let mut app = mkapp();
    quit_on_signal(&mut app, &slot, 129);
    quit_on_signal(&mut app, &slot, 143);
    assert!(!app.quit_recorded, "no work: nothing kept or stopped");
    app.quit_recorded = true;
    app.schedule
        .add(
            std::time::Duration::from_secs(600),
            "t",
            None,
            std::time::Instant::now(),
        )
        .unwrap();
    quit_on_signal(&mut app, &slot, 143);
    let (_, entries) = session::read_session(&path).unwrap();
    assert!(entries.is_empty());
}

#[test]
fn quit_keep_entry_takes_detach_results() {
    let mut w = work(3, 1, 2);
    w.tasks[0].due_unix = 1_800_000_000;
    let detached = vec![
        crate::agent_registry::DetachedAgent {
            id: "a0".into(),
            label: Some("x".into()),
            dir: PathBuf::from("/d/a0"),
            pid: 4242,
            acked: true,
        },
        crate::agent_registry::DetachedAgent {
            id: "a1".into(),
            label: None,
            dir: PathBuf::from("/d/a1"),
            pid: 4343,
            acked: false,
        },
    ];
    let entry = quit_keep_entry(&w, &detached, "t");
    let json = serde_json::to_value(&entry).unwrap();
    let back: session::SessionEntry = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&back).unwrap(), json);
    let session::SessionEntry::QuitState {
        mode,
        agents,
        tasks,
        jobs_stopped,
        ..
    } = entry
    else {
        panic!()
    };
    assert_eq!(mode, "keep");
    assert_eq!(
        (
            agents[0].state.as_str(),
            agents[0].pid,
            agents[0].dir.as_str()
        ),
        ("detached", Some(4242), "/d/a0")
    );
    assert_eq!(
        (agents[1].state.as_str(), agents[1].pid),
        ("detach_failed", Some(4343))
    );
    assert_eq!(agents[2].state, "stopped", "not detached → dies on exit");
    assert_eq!(tasks[0].due_unix, 1_800_000_000);
    assert_eq!(jobs_stopped, 2);
}

#[test]
fn resume_hint_for_keep_names_kept_agents() {
    let mut w = work(2, 1, 0);
    w.agents[0].id = "a3".into();
    w.agents[0].label = "Curie".into();
    let entries = vec![quit_keep_entry(&w, &[], "t")];
    assert_eq!(
        quit_resume_hint(&entries),
        [
            "◐ Last quit kept running: a3 Curie, a1 agent1 — they are re-attached below",
            "◐ Scheduled tasks that never ran: #1 task0",
        ]
    );
}

#[test]
fn on_quit_with_work_cycles_in_settings() {
    let _home = crate::TempNanopiHome::new();
    let mut app = mkapp();
    let label = |app: &App| {
        build_settings_menu(&app.settings_file)
            .visible()
            .iter()
            .map(|i| i.label.clone())
            .find(|l| l.starts_with("On quit with work"))
            .expect("row")
    };
    assert!(label(&app).ends_with(" ask"), "{}", label(&app));
    cycle_settings_row(&mut app, SettingsRow::OnQuitWithWork);
    assert_eq!(app.settings_file.on_quit_with_work.as_deref(), Some("keep"));
    cycle_settings_row(&mut app, SettingsRow::OnQuitWithWork);
    assert_eq!(app.settings_file.on_quit_with_work.as_deref(), Some("stop"));
    assert!(label(&app).ends_with(" stop"));
    cycle_settings_row(&mut app, SettingsRow::OnQuitWithWork);
    assert_eq!(app.settings_file.on_quit_with_work.as_deref(), Some("ask"));
    assert_eq!(
        crate::settings_toml::load().on_quit_with_work.as_deref(),
        Some("ask"),
        "saved"
    );
}

/// Every quit key/command yields RequestQuit; with nothing in flight
/// that exits directly.
#[test]
fn quit_paths_without_work_exit_directly() {
    let keys = [
        key(KeyCode::Char('c'), KeyModifiers::CONTROL),
        key(KeyCode::Char('d'), KeyModifiers::CONTROL),
    ];
    for k in keys {
        let mut app = mkapp();
        assert!(matches!(interpret_key(&mut app, k), KeyAction::RequestQuit));
        assert!(matches!(
            request_quit(&mut app, LiveWork::default()),
            Some(KeyAction::Exit)
        ));
    }
    for cmd in ["/quit", "/exit"] {
        let mut app = mkapp();
        crate::mode::tui::tests::seed_input(&mut app, cmd);
        assert!(
            matches!(
                interpret_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE)),
                KeyAction::RequestQuit
            ),
            "{cmd}"
        );
        assert!(matches!(
            request_quit(&mut app, LiveWork::default()),
            Some(KeyAction::Exit)
        ));
    }
}

/// A pending scheduled task is live work: the overlay opens and
/// names it.
#[test]
fn scheduled_task_opens_overlay() {
    let mut app = mkapp();
    let now = std::time::Instant::now();
    app.schedule
        .add(std::time::Duration::from_secs(600), "check CI", None, now)
        .unwrap();
    let tasks = live_work(&app).tasks;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].text, "check CI");
    assert!(tasks[0].due_unix > 0);
    let w = LiveWork {
        tasks,
        ..LiveWork::default()
    };
    assert!(request_quit(&mut app, w).is_none());
    let c = app.quit_confirm.as_ref().expect("overlay");
    assert!(quit_confirm_lines(&c.work)[1].contains("#1 check CI"));
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Esc, KeyModifiers::NONE)),
        KeyAction::Nothing
    ));
    assert!(app.quit_confirm.is_none());
    assert_eq!(app.schedule.len(), 1, "Esc leaves the work alone");
}

#[test]
fn quit_state_round_trips_through_session_file() {
    let home = crate::TempNanopiHome::new();
    let path = home.path().join("s.jsonl");
    session::open_or_create_at(&path, home.path(), "m", "http://x").unwrap();
    let mut w = work(2, 1, 3);
    w.tasks[0].due_unix = 1_800_000_000;
    let entry = quit_state_entry(&w, "2026-12-14T00:00:00+00:00");
    session::append_entry(&path, &entry).unwrap();
    let (_, entries) = session::read_session(&path).unwrap();
    let json = |e: &session::SessionEntry| serde_json::to_value(e).unwrap();
    assert_eq!(entries.last().map(json), Some(json(&entry)));
    match entry {
        session::SessionEntry::QuitState {
            mode,
            agents,
            tasks,
            jobs_stopped,
            ..
        } => {
            assert_eq!(mode, "stop");
            assert_eq!(agents[1].id, "a1");
            assert_eq!(agents[1].state, "running");
            assert_eq!(agents[1].pid, Some(1));
            assert_eq!(tasks[0].due_unix, 1_800_000_000);
            assert_eq!(jobs_stopped, 3);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn old_session_without_quit_state_reads_and_has_no_hint() {
    let home = crate::TempNanopiHome::new();
    let path = home.path().join("old.jsonl");
    std::fs::write(
            &path,
            concat!(
                r#"{"type":"session","version":2,"id":"x","timestamp":"t","cwd":"/","model":"m","base_url":"u"}"#,
                "\n",
                r#"{"type":"message","id":"1","timestamp":"t","role":"user","content":"hi"}"#,
                "\n",
            ),
        )
        .unwrap();
    let (_, entries) = session::read_session(&path).unwrap();
    assert_eq!(entries.len(), 1);
    assert!(quit_resume_hint(&entries).is_empty());
    // A quit_state written by a version with fewer fields still reads.
    let e: session::SessionEntry = serde_json::from_str(r#"{"type":"quit_state"}"#).unwrap();
    assert!(matches!(e, session::SessionEntry::QuitState { .. }));
}

fn msg(role: &str) -> session::SessionEntry {
    session::SessionEntry::Message {
        id: "m".into(),
        timestamp: "t".into(),
        role: role.into(),
        content: "x".into(),
        model: None,
    }
}

#[test]
fn resume_hint_text() {
    let mut w = work(4, 2, 1);
    w.agents[0].id = "a3".into();
    w.agents[0].label = "Curie".into();
    w.agents[0].dir = PathBuf::from("/p/.nanopi/agents/r/a3");
    w.tasks[0].id = 4;
    w.tasks[0].text = "check CI".into();
    let entries = vec![msg("user"), quit_state_entry(&w, "t")];
    let hint = quit_resume_hint(&entries);
    assert_eq!(
        hint,
        [
            "◐ Last quit stopped: a3 Curie (brief: /p/.nanopi/agents/r/a3/brief.md), \
                 a1 agent1 (brief: /tmp/brief.md), a2 agent2 (brief: /tmp/brief.md) … +1",
            "◐ Scheduled tasks that never ran: #4 check CI, #2 task1",
        ]
    );
    // Only the parts with content.
    let only_tasks = vec![quit_state_entry(&work(0, 1, 2), "t")];
    assert_eq!(
        quit_resume_hint(&only_tasks),
        ["◐ Scheduled tasks that never ran: #1 task0"]
    );
    assert!(quit_resume_hint(&[quit_state_entry(&work(0, 0, 2), "t")]).is_empty());
    assert!(quit_resume_hint(&[msg("user")]).is_empty());
}

#[test]
fn resume_hint_gone_once_a_message_follows() {
    let w = work(1, 1, 0);
    let entries = vec![quit_state_entry(&w, "t"), msg("user")];
    assert!(quit_resume_hint(&entries).is_empty());
    // A later quit brings it back, for that quit only.
    let entries = vec![
        quit_state_entry(&w, "t"),
        msg("user"),
        quit_state_entry(&work(0, 1, 0), "t2"),
    ];
    assert_eq!(
        quit_resume_hint(&entries),
        ["◐ Scheduled tasks that never ran: #1 task0"]
    );
}
