//! `agent_transfer` against the mock child. `$6` is the transcript, `${12}`
//! the model, `${14}` the base URL.
use super::*;
use crate::tool::agent::transfer::{transfer_with, TransferReason};

/// Every model does work first; then `first` runs for `gpt-5.4` and `rest`
/// for any other model.
fn worker(first: &str, rest: &str) -> String {
    format!(
        r#"
        echo "${{12}}" >> "$(dirname "$4")/attempts"
        test -e "$6" || printf '{{"type":"session","version":2,"id":"s","timestamp":"now","cwd":"%s","model":"%s","base_url":"%s"}}\n' "$PWD" "${{12}}" "${{14}}" > "$6"
        touch "$(dirname "$6")/tool-dispatched"
        case "${{12}}" in
          gpt-5.4) {first};;
          *) {rest};;
        esac"#
    )
}

fn ok() -> String {
    format!("echo '{OK_ENV}'")
}

fn fail(kind: &str) -> String {
    let failure = json!({"session_id":"s","model":"m","finish_reason":"error","duration_ms":1,
        "usage":{},"messages":[],"status":"failed","error_kind":kind,"error":"provider failed"});
    format!("echo '{failure}'; exit 1")
}

/// An unanswered tool call followed by nothing: the interrupted request.
const CALL: &str = r#"printf '{"type":"tool_call","id":"c1","timestamp":"now","tool_name":"bash","arguments":{}}\n' >> "$6""#;

fn setup(script: &str) -> (tempfile::TempDir, Launcher) {
    let (home, mut l) = guarded_launcher(script);
    tools_known(&mut l);
    (home, l)
}

fn transfer(
    l: &Launcher,
    cwd: &Path,
    reason: TransferReason,
    model: Option<&str>,
) -> Result<crate::tool::agent::transfer::Started, String> {
    transfer_with(l, "a1", reason, model, None, cwd, None)
}

fn agent_dir(l: &Launcher) -> PathBuf {
    l.registry.snapshot()[0].dir.clone()
}

fn state(l: &Launcher) -> AgentState {
    l.registry.snapshot()[0].state
}

fn read(l: &Launcher, file: &str) -> String {
    std::fs::read_to_string(agent_dir(l).join(file)).unwrap_or_default()
}

/// Wait for the first worker to be running with a transcript.
async fn running(l: &Launcher) {
    for _ in 0..500 {
        let snap = l.registry.snapshot();
        if snap.first().is_some_and(|e| {
            e.pid.is_some() && e.dir.join("attempts").exists() && e.dir.join("ready").exists()
        }) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("worker never became ready");
}

const HANG: &str = r#"touch "$(dirname "$6")/ready"; sleep 60"#;

async fn run(l: &Launcher, cwd: &Path, isolation: Option<&str>) -> ToolOutput {
    run_single(l, &agent_fixture(), "task", cwd, None, None, isolation).await
}

#[tokio::test]
async fn a_stalled_agent_moves_and_the_waiting_caller_gets_the_new_result() {
    // INT is ignored, so only the group kill ends it.
    let first = format!(
        r#"printf '{{"type":"message","id":"m","timestamp":"now","role":"user","content":"replayed brief"}}\n' >> "$6"; {CALL}; printf '{{"type":"tool' >> "$6"; trap '' INT; {HANG}"#
    );
    let (cwd, l) = setup(&worker(&first, &ok()));
    let (out, ()) = tokio::join!(run(&l, cwd.path(), None), async {
        running(&l).await;
        let started = transfer(
            &l,
            cwd.path(),
            TransferReason::Network,
            Some("beta/org/fallback"),
        )
        .unwrap();
        // Only one transfer at a time.
        let second = transfer(
            &l,
            cwd.path(),
            TransferReason::Other,
            Some("beta/org/third"),
        );
        assert!(second.err().unwrap().contains("already pending"));
        started.done.unwrap().await.unwrap().unwrap();
    });
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("transferred: "), "{}", out.content);
    assert_eq!(state(&l), AgentState::Completed);
    assert_eq!(read(&l, "attempts"), "gpt-5.4\norg/fallback\n");
    let transcript = read(&l, "transcript.jsonl");
    assert!(transcript.contains("replayed brief"), "{transcript}");
    assert!(transcript.contains("model_change"), "{transcript}");
    assert!(transcript.contains("outcome is UNKNOWN"), "{transcript}");
    assert!(!transcript.contains("{\"type\":\"tool{"), "{transcript}");
    assert!(read(&l, "brief.md").contains("You are a new model (org/fallback)"));
    assert!(read(&l, "events.jsonl").contains("\"transfer\""));
    assert!(!agent_dir(&l).join("pause.request").exists());
    let records = transfer_records(&agent_dir(&l));
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].reason, "network");
    // A later message continues on the new route.
    l.registry.reactivate("a1").unwrap();
    let again = prepare_continue(&l, "a1", &agent_dir(&l), cwd.path()).unwrap();
    assert_eq!(again.endpoint.unwrap().model, "org/fallback");
    // An endpoint change the parent did not record is still refused.
    crate::session::append_entry(
        &agent_dir(&l).join("transcript.jsonl"),
        &crate::session::SessionEntry::ModelChange {
            timestamp: "now".into(),
            from: "org/fallback".into(),
            to: "org/third".into(),
        },
    )
    .unwrap();
    let refused = prepare_continue(&l, "a1", &agent_dir(&l), cwd.path());
    assert!(refused.err().unwrap().contains("authorized route"));
}

#[tokio::test]
async fn exhausted_connect_failures_leave_a_transferable_agent() {
    let first = format!(
        r#"printf '{{"type":"message","id":"m","timestamp":"now","role":"user","content":"replayed brief"}}\n' >> "$6"; {}"#,
        fail("connect")
    );
    let (cwd, l) = setup(&worker(&first, &ok()));
    let out = run(&l, cwd.path(), None).await;
    assert!(out.is_error);
    assert!(out.content.contains("auto-continue 3/3"), "{}", out.content);
    assert!(out.content.contains("agent_transfer"), "{}", out.content);
    assert!(read(&l, "report.md").contains("agent_transfer"));
    assert_eq!(state(&l), AgentState::Failed);
    let started = transfer(&l, cwd.path(), TransferReason::Network, None).unwrap();
    assert!(started.done.is_none());
    l.registry.wait_stopped(&["a1".into()]).await;
    assert_eq!(
        state(&l),
        AgentState::Completed,
        "{}",
        read(&l, "report.md")
    );
    assert_ne!(read(&l, "attempts").lines().last(), Some("gpt-5.4"));
    assert!(read(&l, "transcript.jsonl").contains("replayed brief"));
}

#[tokio::test]
async fn billing_leaves_the_account_and_is_reported_not_automatic() {
    let (cwd, l) = setup(&worker(&fail("billing"), &ok()));
    let out = run(&l, cwd.path(), None).await;
    assert!(out.content.contains("agent_transfer"), "{}", out.content);
    assert_eq!(read(&l, "attempts"), "gpt-5.4\n");
    let started = transfer(&l, cwd.path(), TransferReason::Billing, None).unwrap();
    assert!(started.to.starts_with("beta/"), "{}", started.to);
    l.registry.wait_stopped(&["a1".into()]).await;
    assert_eq!(state(&l), AgentState::Completed);
}

#[tokio::test]
async fn refusals_touch_nothing_and_three_transfers_are_the_limit() {
    let (cwd, l) = setup(&worker(&ok(), &ok()));
    run(&l, cwd.path(), None).await;
    let snapshot =
        || ["brief.md", "tools.json", "transcript.jsonl", "report.md"].map(|f| read(&l, f));
    let before = snapshot();
    for (model, why) in [
        ("nope", "not in the active worker pool"),
        ("alpha/gpt-5.4", "already runs on"),
    ] {
        let err = transfer(&l, cwd.path(), TransferReason::Other, Some(model))
            .err()
            .unwrap();
        assert!(err.contains(why), "{err}");
    }
    assert!(transfer_with(
        &l,
        "a9",
        TransferReason::Other,
        None,
        None,
        cwd.path(),
        None
    )
    .is_err());
    assert_eq!(snapshot(), before);
    assert_eq!(state(&l), AgentState::Completed);
    for model in ["beta/org/fallback", "beta/org/third", "alpha/gpt-5.4-mini"] {
        transfer(&l, cwd.path(), TransferReason::Other, Some(model)).unwrap();
        l.registry.wait_stopped(&["a1".into()]).await;
        assert_eq!(state(&l), AgentState::Completed);
    }
    let err = transfer(&l, cwd.path(), TransferReason::Other, Some("alpha/gpt-5.4"))
        .err()
        .unwrap();
    assert!(err.contains("3 times"), "{err}");
}

#[tokio::test]
async fn a_failed_launch_of_the_new_model_can_be_transferred_again() {
    let broken = r#"if [ "${12}" = org/fallback ]; then exit 7; fi"#;
    let (cwd, l) = setup(&worker(&ok(), &format!("{broken}; {}", ok())));
    run(&l, cwd.path(), None).await;
    let transcript = read(&l, "transcript.jsonl");
    transfer(
        &l,
        cwd.path(),
        TransferReason::Other,
        Some("beta/org/fallback"),
    )
    .unwrap();
    l.registry.wait_stopped(&["a1".into()]).await;
    assert_eq!(state(&l), AgentState::Failed);
    assert!(read(&l, "transcript.jsonl").starts_with(&transcript));
    transfer(
        &l,
        cwd.path(),
        TransferReason::Other,
        Some("beta/org/third"),
    )
    .unwrap();
    l.registry.wait_stopped(&["a1".into()]).await;
    assert_eq!(
        state(&l),
        AgentState::Completed,
        "{}",
        read(&l, "report.md")
    );
}

#[tokio::test]
async fn a_stop_wins_over_a_pending_transfer() {
    let (cwd, l) = setup(&worker(HANG, &ok()));
    let (out, ()) = tokio::join!(run(&l, cwd.path(), None), async {
        running(&l).await;
        let started = transfer(&l, cwd.path(), TransferReason::Other, None).unwrap();
        l.registry.stop("a1").unwrap();
        assert!(started.done.unwrap().await.is_err());
    });
    assert!(out.is_error);
    assert!(state(&l).is_terminal());
    assert!(transfer_records(&agent_dir(&l)).is_empty());
    assert_eq!(read(&l, "attempts"), "gpt-5.4\n");
}

#[tokio::test]
async fn a_worktree_agent_keeps_its_tree_across_the_handover() {
    let repo = tmp_repo("transfer-worktree");
    let first = format!("echo one > one.txt; {HANG}");
    let second = format!("test -e one.txt && echo two > two.txt; {}", ok());
    let (_home, l) = setup(&worker(&first, &second));
    let (out, ()) = tokio::join!(run(&l, &repo, Some("worktree")), async {
        running(&l).await;
        let started = transfer(&l, &repo, TransferReason::Capability, None).unwrap();
        started.done.unwrap().await.unwrap().unwrap();
    });
    assert!(!out.is_error, "{}", out.content);
    let brief = read(&l, "brief.md");
    let tree = crate::agent::brief::front_matter_get(&brief, "worktree").map(PathBuf::from);
    for file in ["one.txt", "two.txt"] {
        assert!(
            repo.join(file).exists() || tree.as_ref().is_some_and(|t| t.join(file).exists()),
            "{file}: {}",
            out.content
        );
    }
    let _ = std::fs::remove_dir_all(&repo);
}

#[tokio::test]
async fn a_chain_step_handed_over_does_not_break_the_chain() {
    let script = format!(
        r#"
        test -e "$6" || printf '{{"type":"session","version":2,"id":"s","timestamp":"now","cwd":"%s","model":"%s","base_url":"%s"}}\n' "$PWD" "${{12}}" "${{14}}" > "$6"
        d="$(dirname "$4")"; echo "${{12}}" >> "$d/attempts"; touch "$d/tool-dispatched"
        if [ "$NANOPI_AGENT_ID" = a1 ] && [ ! -e "$d/ready" ]; then {HANG}; fi
        echo '{OK_ENV}'"#
    );
    let (cwd, l) = setup(&script);
    let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
    let ctx = ToolContext {
        cwd: cwd.path().to_path_buf(),
    };
    let args = with_contract(
        json!({"chain": [{"task": "first"}, {"task": "second"}], "background": false}),
    );
    let (out, ()) = tokio::join!(tool.execute(args, &ctx), async {
        running(&l).await;
        let started = transfer(&l, cwd.path(), TransferReason::Other, None).unwrap();
        started.done.unwrap().await.unwrap().unwrap();
    });
    let out = out.unwrap();
    assert!(!out.is_error, "{}", out.content);
    let states: Vec<_> = l.registry.snapshot().iter().map(|e| e.state).collect();
    assert_eq!(states, [AgentState::Completed, AgentState::Completed]);
}

#[tokio::test]
async fn only_a_capability_transfer_counts_against_the_old_model() {
    for (reason, counted) in [
        (TransferReason::Network, false),
        (TransferReason::Capability, true),
    ] {
        let _stats = crate::TempNanopiHome::new();
        let (cwd, l) = setup(&worker(&fail("server"), &ok()));
        run(&l, cwd.path(), None).await;
        transfer(&l, cwd.path(), reason, Some("beta/org/fallback")).unwrap();
        l.registry.wait_stopped(&["a1".into()]).await;
        let db = crate::stats::db_path().unwrap();
        let store =
            crate::stats::tool_durations::Store::open_with_timeout(&db, Duration::from_secs(1))
                .unwrap();
        drop(store);
        let now = chrono::Utc::now().timestamp_millis();
        let rows = crate::worker_routing::load_outcomes(now).unwrap_or_default();
        let old = rows.iter().find(|r| r.model == "gpt-5.4");
        assert_eq!(
            old.is_some_and(|r| r.n == 1 && r.w_fail > 0.9),
            counted,
            "{rows:?}"
        );
    }
}

#[tokio::test]
async fn a_paused_worker_is_interrupted_and_its_usage_stays_with_the_old_model() {
    let report = json!({"session_id":"s","model":"m","finish_reason":"stop","duration_ms":1,
        "usage":{"input_tokens":70,"output_tokens":7},"messages":[],"status":"interrupted"});
    let first = format!(
        r#"d="$(dirname "$4")"; trap 'echo '\''{report}'\''; exit 1' INT; touch "$d/ready"; while [ ! -e "$d/pause.request" ]; do sleep 0.02; done; touch "$d/pause.ack"; while :; do sleep 0.02; done"#
    );
    let (cwd, l) = setup(&worker(&first, &ok()));
    let (out, ()) = tokio::join!(run(&l, cwd.path(), None), async {
        running(&l).await;
        let started = transfer(&l, cwd.path(), TransferReason::Network, None).unwrap();
        started.done.unwrap().await.unwrap().unwrap();
    });
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(l.registry.worker_usage(&Default::default()).total, 77);
    assert!(!agent_dir(&l).join("pause.ack").exists());
    let events = read(&l, "events.jsonl");
    for part in [
        r#""from":"alpha/gpt-5.4""#,
        r#""to":""#,
        r#""reason":"network""#,
        r#""at":"#,
    ] {
        assert!(events.contains(part), "{part}: {events}");
    }
    // The next message runs on the new route, with the same tools, and the
    // submitted steps are still there.
    let to = transfer_records(&agent_dir(&l))[0].to_model.clone();
    let step = agent_dir(&l).join("steps/01.md");
    std::fs::create_dir_all(step.parent().unwrap()).unwrap();
    std::fs::write(&step, "done").unwrap();
    l.registry.reactivate("a1").unwrap();
    let again = prepare_continue(&l, "a1", &agent_dir(&l), cwd.path()).unwrap();
    let argv: Vec<_> = again.command.as_std().get_args().collect();
    let flag = argv.iter().position(|a| *a == "--tools").unwrap();
    assert_eq!(argv[flag + 1], "read,grep");
    assert_eq!(std::fs::read_to_string(&step).unwrap(), "done");
    let out = run_body(&l.registry, again).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(read(&l, "attempts").lines().last(), Some(to.as_str()));
    let listed = crate::tool::agent_ctl::ListAgentsTool::with_registry(l.registry.clone())
        .execute(
            json!({}),
            &ToolContext {
                cwd: cwd.path().to_path_buf(),
            },
        )
        .await
        .unwrap();
    assert!(listed.content.contains("transfers"), "{}", listed.content);
}

#[tokio::test]
async fn an_agent_from_an_earlier_process_can_be_transferred() {
    let (cwd, first) = setup(&worker(&ok(), &ok()));
    run(&first, cwd.path(), None).await;
    let l = Launcher {
        registry: AgentRegistry::with_run_id(
            &crate::config::AgentConfig::default(),
            first.registry.run_id().to_string(),
        ),
        spec: first.spec.clone(),
        program: first.program.clone(),
    };
    transfer(
        &l,
        cwd.path(),
        TransferReason::Other,
        Some("beta/org/fallback"),
    )
    .unwrap();
    l.registry.wait_stopped(&["a1".into()]).await;
    assert_eq!(
        state(&l),
        AgentState::Completed,
        "{}",
        read(&l, "report.md")
    );
    assert_eq!(read(&l, "attempts"), "gpt-5.4\norg/fallback\n");
}

#[tokio::test]
async fn a_batch_waiter_gets_the_result_of_the_new_model() {
    let script = format!(
        r#"
        test -e "$6" || printf '{{"type":"session","version":2,"id":"s","timestamp":"now","cwd":"%s","model":"%s","base_url":"%s"}}\n' "$PWD" "${{12}}" "${{14}}" > "$6"
        d="$(dirname "$4")"; echo "${{12}}" >> "$d/attempts"; touch "$d/tool-dispatched"
        if [ "$NANOPI_AGENT_ID" = a1 ] && [ ! -e "$d/ready" ]; then {HANG}; fi
        echo '{OK_ENV}'"#
    );
    let (cwd, l) = setup(&script);
    let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
    let ctx = ToolContext {
        cwd: cwd.path().to_path_buf(),
    };
    let args = with_contract(
        json!({"tasks": [{"task": "first"}, {"task": "second"}], "background": false}),
    );
    let (out, ()) = tokio::join!(tool.execute(args, &ctx), async {
        running(&l).await;
        let started = transfer(&l, cwd.path(), TransferReason::Other, None).unwrap();
        started.done.unwrap().await.unwrap().unwrap();
    });
    let out = out.unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("transferred: "), "{}", out.content);
}

#[tokio::test]
async fn budget_project_pool_and_vision_gates_refuse() {
    let (cwd, mut l) = setup(&worker(&ok(), &ok()));
    run(&l, cwd.path(), None).await;
    let refused = |l: &Launcher| {
        transfer(
            l,
            cwd.path(),
            TransferReason::Other,
            Some("beta/org/fallback"),
        )
        .err()
        .expect("must refuse")
    };
    let budget = l.spec.budget.clone();
    l.spec.budget.per_model_tokens = Some([("beta/org/fallback".to_string(), 0)].into());
    let err = refused(&l);
    assert!(err.contains("budget"), "{err}");
    l.spec.budget = budget;

    std::fs::create_dir_all(cwd.path().join(".nanopi")).unwrap();
    let config = cwd.path().join(".nanopi/config.toml");
    std::fs::write(&config, "[workers]\npool = ['alpha/gpt-5.4']\n").unwrap();
    let err = refused(&l);
    assert!(err.contains("not in the active worker pool"), "{err}");
    std::fs::remove_file(config).unwrap();

    let mut routing = (**l.spec.routing.as_ref().unwrap()).clone();
    for m in &mut routing.models {
        m.tags.vision = Some(false);
    }
    l.spec.routing = Some(Arc::new(routing));
    let append = |entry| {
        crate::session::append_entry(&agent_dir(&l).join("transcript.jsonl"), &entry).unwrap()
    };
    append(crate::session::SessionEntry::ToolCall {
        id: "img".into(),
        timestamp: "now".into(),
        tool_name: "read".into(),
        arguments: json!({}),
    });
    append(crate::session::SessionEntry::ToolResult {
        tool_call_id: "img".into(),
        timestamp: "now".into(),
        content: "shot".into(),
        is_error: false,
        images: vec![crate::tool::ImageAttachment {
            media_type: "image/png".into(),
            data_base64: "AA==".into(),
        }],
    });
    let err = refused(&l);
    assert!(err.contains("vision") || err.contains("image"), "{err}");
    assert_eq!(state(&l), AgentState::Completed);
    assert!(transfer_records(&agent_dir(&l)).is_empty());
}

#[tokio::test]
async fn the_tool_reports_refusals_in_band() {
    let (cwd, l) = setup(&worker(&ok(), &ok()));
    let tool = crate::tool::agent_ctl::TransferAgentTool::with_registry(l.registry.clone());
    let ctx = ToolContext {
        cwd: cwd.path().to_path_buf(),
    };
    for (args, why) in [
        (
            json!({"id": "a1", "reason": "bored"}),
            "reason must be one of",
        ),
        (json!({"id": "a9", "reason": "other"}), "a9"),
    ] {
        let out = tool.execute(args, &ctx).await.unwrap();
        assert!(out.is_error && out.content.contains(why), "{}", out.content);
    }
}

#[test]
fn only_main_and_orchestrator_registries_offer_agent_transfer() {
    use crate::tool::ToolRegistry;
    let has = |r: ToolRegistry| r.names().iter().any(|n| n == "agent_transfer");
    assert!(has(ToolRegistry::standard_with_control()));
    assert!(has(ToolRegistry::orchestrator()));
    assert!(!has(ToolRegistry::standard()));
    assert!(CONTROL_TOOLS.contains(&"agent_transfer"));
}

#[tokio::test]
async fn an_agent_that_finishes_first_is_not_handed_over() {
    let first = format!(
        r#"d="$(dirname "$4")"; touch "$d/ready"; while [ ! -e "$d/pause.request" ]; do sleep 0.01; done; {}"#,
        ok()
    );
    let (cwd, l) = setup(&worker(&first, &ok()));
    let (out, ()) = tokio::join!(run(&l, cwd.path(), None), async {
        running(&l).await;
        let started = transfer(&l, cwd.path(), TransferReason::Other, None).unwrap();
        let err = started.done.unwrap().await.unwrap().unwrap_err();
        assert!(err.contains("finished before"), "{err}");
    });
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(state(&l), AgentState::Completed);
    assert!(transfer_records(&agent_dir(&l)).is_empty());
    assert_eq!(read(&l, "attempts"), "gpt-5.4\n");
}

#[tokio::test]
async fn a_blocked_or_too_small_target_leaves_a_running_agent_alone() {
    let (cwd, l) = setup(&worker(HANG, &ok()));
    let (_, ()) = tokio::join!(run(&l, cwd.path(), None), async {
        running(&l).await;
        l.registry.trip_account("beta");
        let err = transfer(
            &l,
            cwd.path(),
            TransferReason::Other,
            Some("beta/org/fallback"),
        )
        .err()
        .unwrap();
        assert!(err.contains("beta/org/fallback"), "{err}");
        // A transcript no window holds.
        crate::session::append_entry(
            &agent_dir(&l).join("transcript.jsonl"),
            &crate::session::SessionEntry::Message {
                id: "big".into(),
                timestamp: "now".into(),
                role: "user".into(),
                content: "x".repeat(8_000_000),
                model: None,
            },
        )
        .unwrap();
        let err = transfer(
            &l,
            cwd.path(),
            TransferReason::Other,
            Some("alpha/gpt-5.4-mini"),
        )
        .err()
        .unwrap();
        assert!(err.contains("context"), "{err}");
        assert_eq!(state(&l), AgentState::Running);
        assert!(!agent_dir(&l).join("pause.request").exists());
        l.registry.stop("a1").unwrap();
    });
}
