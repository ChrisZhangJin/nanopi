use super::*;
use crate::mode::tui::tests::{line_texts, mkapp};

#[test]
fn turn_policy_table_matches_design() {
    use TurnClass::*;
    let cases = [
        (KeyAction::NewSession, NeedsIdle),
        (KeyAction::ResumeSession(PathBuf::from("x")), NeedsIdle),
        (KeyAction::ApplyImport("x".into()), NeedsIdle),
        (KeyAction::ApplyExport(String::new()), NeedsIdle),
        (KeyAction::OpenModelPicker, Immediate),
        (KeyAction::ForkChosen(PathBuf::from("x"), 0), NeedsIdle),
        (KeyAction::ApplyName("n".into()), Deferred),
        (KeyAction::Reload, Deferred),
        (KeyAction::SetOrchestrator(true), Deferred),
        (KeyAction::CycleThinking, Deferred),
        (KeyAction::Effort(EffortCmd::Set(None)), Deferred),
        (
            KeyAction::Profile(ProfileCmd::Use(Some("w".into()))),
            Deferred,
        ),
        (KeyAction::Profile(ProfileCmd::Use(None)), Immediate),
        (KeyAction::Profile(ProfileCmd::List), Immediate),
        (KeyAction::Profile(ProfileCmd::Show), Immediate),
        (KeyAction::Effort(EffortCmd::Show), Immediate),
        (KeyAction::ShowSkills, Immediate),
        (KeyAction::ShowTools(String::new()), Immediate),
        (KeyAction::CopyLastReply, Immediate),
        (KeyAction::ShowCurrentName, Immediate),
        (KeyAction::ShowWorkerUsage, Immediate),
        (KeyAction::Memory(String::new()), Immediate),
        (KeyAction::OpenResumePicker, Immediate),
        (KeyAction::Compact, Immediate),
        (KeyAction::StartTurn("x".into()), Prompt),
        (KeyAction::SteerTurn("x".into()), Prompt),
    ];
    for (action, want) in cases {
        assert_eq!(classify(&action), want, "{action:?}");
    }
}

#[test]
fn turn_busy_single_source() {
    let mut app = mkapp();
    assert!(!turn_busy(&app, false));
    assert!(turn_busy(&app, true));
    app.status = Status::Streaming;
    assert!(turn_busy(&app, false));
}

#[test]
fn skill_invocation_mid_turn_steers() {
    let mut app = mkapp();
    app.skills_cache = vec![crate::resources::Skill {
        name: "demo".into(),
        description: "d".into(),
        file_path: PathBuf::from("/tmp/SKILL.md"),
        base_dir: PathBuf::from("/tmp"),
        source: crate::resources::SkillSource::Project,
        disable_model_invocation: false,
        when_files: vec![],
    }];
    app.status = Status::Streaming;
    assert!(
        matches!(submit_or_chat(&app, "/skill:demo go"), KeyAction::SteerTurn(t) if t == "/skill:demo go")
    );
}

#[test]
fn last_reply_snapshot_skips_empty_assistant_text() {
    use crate::agent::context::{AssistantBlock, ContextMessage};
    let mut ctx = crate::agent::context::Context::default();
    ctx.messages.push(ContextMessage::Assistant {
        content: vec![AssistantBlock::Text {
            text: "first".into(),
        }],
    });
    ctx.messages.push(ContextMessage::Assistant {
        content: vec![AssistantBlock::Text { text: "  ".into() }],
    });
    assert_eq!(last_assistant_text(&ctx).as_deref(), Some("first"));
}

fn cfg(text: &str) -> crate::config::Config {
    toml::from_str(text).unwrap()
}

#[test]
fn profile_ref_problems_flags_missing_account() {
    let c = cfg("[orchestrator]\nmodel = \"default/anthropic/claude-opus-5-5\"\n");
    let problems = profile_ref_problems("work", &c, &["office"]);
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].field, "orchestrator");
    let text = line_texts(&ref_problem_lines(&problems)).join("\n");
    assert!(
        text.contains(
            "✗ orchestrator: default/anthropic/claude-opus-5-5 — no account \"default\" (accounts: office)"
        ),
        "{text}"
    );
    // Fixed config: the problem disappears.
    let fixed = cfg("[orchestrator]\nmodel = \"office/anthropic/claude-opus-5-5\"\n");
    assert!(profile_ref_problems("work", &fixed, &["office"]).is_empty());
}

#[test]
fn profile_ref_problems_names_pool_index() {
    let c = cfg("[workers]\npool = [\"office/a\", \"gone/b\"]\n");
    let p = profile_ref_problems("work", &c, &["office"]);
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].field, "worker pool #2");
    assert!(p[0]
        .summary()
        .starts_with("worker pool #2: gone/b — no account \"gone\""));
}

#[test]
fn profile_ref_problems_accepts_implicit_account() {
    let c = cfg("[orchestrator]\nmodel = \"plain-model\"\n[workers]\ndefault = \"office/w\"\npool = [\"office/*\"]\n");
    assert!(profile_ref_problems("work", &c, &["office"]).is_empty());
    let bad = profile_ref_problems("work", &c, &[]);
    // An unqualified model uses the implicit account; only the two explicit ones are checked.
    assert_eq!(bad.len(), 2);
}

#[test]
fn profile_list_marks_invalid_profile() {
    let home = tempfile::tempdir().unwrap();
    let p = crate::profile::create_in(home.path(), "work", None).unwrap();
    std::fs::write(&p, "[orchestrator]\nmodel = \"gone/m\"\n").unwrap();
    let text = line_texts(&profile_list_lines(home.path(), "work", 120)).join("\n");
    assert!(
        text.contains("✗ orchestrator: gone/m — no account \"gone\""),
        "{text}"
    );
    // Editing config.toml is picked up on the next render: no cache.
    std::fs::write(&p, "[orchestrator]\nmodel = \"plain-model\"\n").unwrap();
    let text = line_texts(&profile_list_lines(home.path(), "work", 120)).join("\n");
    assert!(!text.contains('✗'), "{text}");
}

/// `/skills`, `/tools`, `/copy`, `/name` read these snapshots, so they
/// still answer while a turn holds the Agent (the slot is empty).
#[tokio::test]
async fn skills_tools_copy_answer_mid_turn() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = crate::mode::tui::tests::agent_with_id(dir.path(), "snap", Default::default());
    a.context
        .messages
        .push(crate::agent::context::ContextMessage::Assistant {
            content: vec![crate::agent::context::AssistantBlock::Text {
                text: "done".into(),
            }],
        });
    let slot = Arc::new(Mutex::new(Some(a)));
    let mut app = mkapp();
    refresh_status(&mut app, &slot).await;
    let taken = slot.lock().await.take(); // a turn now owns the Agent
    refresh_status(&mut app, &slot).await; // must not wipe the snapshot
    assert!(!app.tools_cache.is_empty());
    assert_eq!(app.last_reply.as_deref(), Some("done"));
    assert!(app
        .session_path
        .as_ref()
        .is_some_and(|p| p.ends_with("snap.jsonl")));
    drop(taken);
}

/// A refused `/new`, `/resume` or `/profile use` mid-turn changes nothing:
/// the goal generation (bumped by `end_goal_and_loop`) stays put and the
/// command never reaches the session code.
#[tokio::test]
async fn new_session_mid_turn_keeps_goal_and_panel() {
    for action in [
        KeyAction::NewSession,
        KeyAction::ApplyExport(String::new()),
        KeyAction::ResumeSession(PathBuf::from("/nonexistent.jsonl")),
        KeyAction::Profile(ProfileCmd::Use(Some("work".into()))),
    ] {
        let mut app = mkapp();
        app.status = Status::Streaming;
        let gen_before = app.goal_gen;
        let mut term = crate::mode::tui::tests::test_term();
        let slot = Arc::new(Mutex::new(None));
        handle_action(
            action,
            &mut app,
            &mut term,
            &slot,
            &mut None,
            &mut None,
            &mut std::collections::VecDeque::new(),
            &mut None,
            &mut None,
        )
        .await
        .unwrap();
        assert_eq!(app.goal_gen, gen_before);
        assert!(app.agent_panel.is_none());
    }
}

/// Same with an empty slot and an idle status (turn_task alive): `/new`
/// with no Agent must not end the goal either.
#[tokio::test]
async fn new_session_without_agent_keeps_goal() {
    let mut app = mkapp();
    let gen_before = app.goal_gen;
    let mut term = crate::mode::tui::tests::test_term();
    let slot = Arc::new(Mutex::new(None));
    session_actions(KeyAction::NewSession, &mut app, &mut term, &slot)
        .await
        .unwrap();
    assert_eq!(app.goal_gen, gen_before);
}
