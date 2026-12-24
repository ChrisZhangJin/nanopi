//! `agent_transfer` against the mock child. `$6` is the transcript, `${12}`
//! the model, `${14}` the base URL.
use super::*;
use crate::tool::agent::transfer::{transfer_with, TransferReason, FAIL_AT};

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
        // Not `load_outcomes`: a parallel test may have cached this path
        // while the store was still empty.
        let now = chrono::Utc::now().timestamp_millis();
        let rows = store
            .query_outcome_stats(now, crate::stats::outcome::OUTCOME_HALF_LIFE_DAYS)
            .unwrap();
        let old = rows.iter().find(|r| r.model == "gpt-5.4");
        assert_eq!(
            old.is_some_and(|r| r.n == 1 && r.w_fail > 0.9),
            counted,
            "{rows:?}"
        );
    }
}

#[tokio::test]
async fn a_busy_stats_store_does_not_lose_the_capability_outcome() {
    let _stats = crate::TempNanopiHome::new();
    let db = crate::stats::db_path().unwrap();
    let wait = Duration::from_secs(5);
    drop(crate::stats::tool_durations::Store::open_with_timeout(&db, wait).unwrap());
    let (locked, ready) = std::sync::mpsc::channel();
    let path = db.clone();
    let holder = std::thread::spawn(move || {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        locked.send(()).unwrap();
        std::thread::sleep(Duration::from_secs(2));
        conn.execute_batch("COMMIT").unwrap();
    });
    ready.recv().unwrap();
    let agent = tempfile::tempdir().unwrap();
    crate::agent_registry::record_transfer_outcome(agent.path(), "alpha", "gpt-5.4", 1);
    holder.join().unwrap();
    let rows: i64 = rusqlite::Connection::open(db)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM dispatch_outcomes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1);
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
                origin: None,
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

/// Makes this test's registry and launch spec the process-wide ones, for
/// entry points that look them up.
pub(crate) struct Installed;

impl Installed {
    pub(crate) fn new(l: &Launcher) -> Self {
        crate::agent_registry::TEST_GLOBAL.set(Some(l.registry.clone()));
        crate::tool::agent::TEST_LAUNCH_SPEC.set(Some(l.spec.clone()));
        Self
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        crate::agent_registry::TEST_GLOBAL.set(None);
        crate::tool::agent::TEST_LAUNCH_SPEC.set(None);
        FAIL_AT.set(None);
    }
}

/// An agent that ended on `gpt-5.4` and can be moved.
pub(crate) async fn ended_agent() -> (tempfile::TempDir, Launcher) {
    let (cwd, l) = setup(&worker(&ok(), &ok()));
    run(&l, cwd.path(), None).await;
    (cwd, l)
}

/// What a new nanopi process that joins the same run starts from.
fn restarted(l: &Launcher) -> Launcher {
    Launcher {
        registry: AgentRegistry::with_run_id(
            &crate::config::AgentConfig::default(),
            l.registry.run_id().to_string(),
        ),
        spec: l.spec.clone(),
        program: l.program.clone(),
    }
}

fn context(cwd: &Path) -> ToolContext {
    ToolContext {
        cwd: cwd.to_path_buf(),
    }
}

async fn send(l: &Launcher, cwd: &Path, message: &str) -> Value {
    let out = crate::tool::agent_ctl::SendMessageTool::with_registry(l.registry.clone())
        .execute(json!({"id": "a1", "message": message}), &context(cwd))
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    l.registry.wait_stopped(&["a1".into()]).await;
    serde_json::from_str(&out.content).unwrap()
}

async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..500 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn a_live_worker_is_interrupted_only_after_it_acknowledged() {
    // Reaches its boundary after 100 ms, well inside the pause wait.
    let first = format!(
        r#"d="$(dirname "$4")"; trap 'test -e "$d/pause.ack" && touch "$d/int-after-ack"; exit 1' INT; touch "$d/ready"; while [ ! -e "$d/pause.request" ]; do sleep 0.01; done; sleep 0.1; echo boundary > "$d/boundary"; touch "$d/pause.ack"; while :; do sleep 0.01; done"#
    );
    let (cwd, l) = setup(&worker(&first, &ok()));
    let (out, ()) = tokio::join!(run(&l, cwd.path(), None), async {
        running(&l).await;
        let started = transfer(&l, cwd.path(), TransferReason::Other, None).unwrap();
        started.done.unwrap().await.unwrap().unwrap();
    });
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(read(&l, "boundary"), "boundary\n");
    assert!(agent_dir(&l).join("int-after-ack").exists());
    assert_eq!(read(&l, "attempts").lines().count(), 2);
}

#[tokio::test]
async fn send_message_runs_the_new_model_also_after_a_restart() {
    let (cwd, l) = ended_agent().await;
    let _installed = Installed::new(&l);
    transfer(
        &l,
        cwd.path(),
        TransferReason::Other,
        Some("beta/org/fallback"),
    )
    .unwrap();
    l.registry.wait_stopped(&["a1".into()]).await;
    let sent = send(&l, cwd.path(), "SECOND-TASK").await;
    assert_eq!(sent["delivered"], "continuing");
    assert_eq!(
        state(&l),
        AgentState::Completed,
        "{}",
        read(&l, "report.md")
    );
    assert!(read(&l, "brief.md").contains("SECOND-TASK"));
    assert_eq!(
        read(&l, "attempts"),
        "gpt-5.4\norg/fallback\norg/fallback\n"
    );

    let l = restarted(&l);
    send(&l, cwd.path(), "THIRD-TASK").await;
    assert_eq!(
        state(&l),
        AgentState::Completed,
        "{}",
        read(&l, "report.md")
    );
    assert_eq!(read(&l, "attempts").lines().last(), Some("org/fallback"));

    let l = restarted(&l);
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
    assert_eq!(read(&l, "attempts").lines().last(), Some("org/third"));
    assert_eq!(transfer_records(&agent_dir(&l)).len(), 2);
}

#[tokio::test]
async fn background_agents_deliver_exactly_one_result_after_a_handover() {
    let script = worker(
        &format!(
            r#"if [ "$NANOPI_AGENT_ID" = a1 ]; then {HANG}; fi; {}"#,
            ok()
        ),
        &ok(),
    );
    for args in [
        json!({"task": "only", "background": true}),
        json!({"tasks": [{"task": "first"}, {"task": "second"}], "background": true}),
    ] {
        let (cwd, l) = setup(&script);
        let agents = args["tasks"].as_array().map_or(1, Vec::len);
        let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
        let out = tool
            .execute(with_contract(args), &context(cwd.path()))
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        running(&l).await;
        let started = transfer(&l, cwd.path(), TransferReason::Other, None).unwrap();
        started.done.unwrap().await.unwrap().unwrap();
        l.registry.wait_background().await;
        let reports = l.registry.take_reports().unwrap();
        for n in 1..=agents {
            let line = format!("[agent a{n} finished: done]");
            assert_eq!(reports.matches(&line).count(), 1, "{reports}");
        }
        assert_eq!(reports.matches(" finished: ").count(), agents, "{reports}");
        assert_eq!(reports.matches("transferred: ").count(), 1, "{reports}");
    }
}

#[tokio::test]
async fn an_auth_failure_after_work_suggests_a_transfer() {
    let (cwd, l) = setup(&worker(&fail("auth"), &ok()));
    let out = run(&l, cwd.path(), None).await;
    let hint = r#"agent_transfer {"id": "a1", "reason": "other"}"#;
    assert!(
        out.is_error && out.content.contains(hint),
        "{}",
        out.content
    );
    assert!(read(&l, "report.md").contains(hint));
    assert_eq!(read(&l, "attempts"), "gpt-5.4\n");
}

#[tokio::test]
async fn the_tool_moves_live_and_ended_agents() {
    let (cwd, l) = setup(&worker(HANG, &ok()));
    let _installed = Installed::new(&l);
    let tool = crate::tool::agent_ctl::TransferAgentTool::with_registry(l.registry.clone());
    let ctx = context(cwd.path());
    let call = |model: &str| {
        tool.execute(
            json!({"id": "a1", "reason": "network", "model": model, "message": "EXTRA-NOTE"}),
            &ctx,
        )
    };
    let (out, moved) = tokio::join!(run(&l, cwd.path(), None), async {
        running(&l).await;
        call("beta/org/fallback").await.unwrap()
    });
    assert!(!out.is_error, "{}", out.content);
    let reply: Value = serde_json::from_str(&moved.content).unwrap();
    assert_eq!(reply["state"], "transferred", "{reply}");
    assert_eq!(reply["from"], "alpha/gpt-5.4");
    assert_eq!(reply["to"], "beta/org/fallback");
    assert!(read(&l, "brief.md").contains("EXTRA-NOTE"));

    let moved = call("beta/org/third").await.unwrap();
    let reply: Value = serde_json::from_str(&moved.content).unwrap();
    assert_eq!(reply["state"], "continuing", "{reply}");
    l.registry.wait_stopped(&["a1".into()]).await;
    assert_eq!(state(&l), AgentState::Completed);
    assert_eq!(read(&l, "attempts"), "gpt-5.4\norg/fallback\norg/third\n");
}

const RECORDS: [&str; 3] = ["brief.md", "tools.json", "transcript.jsonl"];

#[tokio::test]
async fn a_crash_while_recording_leaves_an_agent_that_can_move_or_continue() {
    for write in 1..=4 {
        for resume in [false, true] {
            let (cwd, l) = ended_agent().await;
            let _installed = Installed::new(&l);
            let before = RECORDS.map(|f| read(&l, f));
            FAIL_AT.set(Some((write, true)));
            let to = Some("beta/org/fallback");
            assert!(transfer(&l, cwd.path(), TransferReason::Other, to).is_err());
            FAIL_AT.set(None);
            assert_ne!(RECORDS.map(|f| read(&l, f)), before, "write {write}");

            let l = restarted(&l);
            let last = if resume {
                send(&l, cwd.path(), "go on").await;
                "gpt-5.4"
            } else {
                transfer(&l, cwd.path(), TransferReason::Other, to)
                    .unwrap_or_else(|e| panic!("write {write}: {e}"));
                l.registry.wait_stopped(&["a1".into()]).await;
                "org/fallback"
            };
            assert_eq!(
                state(&l),
                AgentState::Completed,
                "{}",
                read(&l, "report.md")
            );
            assert_eq!(read(&l, "attempts").lines().last(), Some(last));
            assert!(read(&l, "transcript.jsonl").starts_with(&before[2]));
            let moves = transfer_records(&agent_dir(&l)).len();
            assert_eq!(moves, usize::from(!resume), "write {write}");
        }
    }
}

#[tokio::test]
async fn a_failed_write_changes_nothing_and_ends_a_live_agent_once() {
    for write in 1..=4 {
        let (cwd, l) = ended_agent().await;
        let _installed = Installed::new(&l);
        let before = RECORDS.map(|f| read(&l, f));
        FAIL_AT.set(Some((write, false)));
        let to = Some("beta/org/fallback");
        assert!(transfer(&l, cwd.path(), TransferReason::Other, to).is_err());
        assert_eq!(RECORDS.map(|f| read(&l, f)), before, "write {write}");
        assert_eq!(state(&l), AgentState::Completed);
    }
    let (cwd, l) = setup(&worker(HANG, &ok()));
    let _installed = Installed::new(&l);
    FAIL_AT.set(Some((4, false)));
    let (out, ()) = tokio::join!(run(&l, cwd.path(), None), async {
        running(&l).await;
        let started = transfer(&l, cwd.path(), TransferReason::Other, None).unwrap();
        assert!(started.done.unwrap().await.unwrap().is_err());
    });
    assert!(out.is_error && out.content.contains("transfer failed"));
    assert_eq!(state(&l), AgentState::Failed);
    assert!(transfer_records(&agent_dir(&l)).is_empty());
    FAIL_AT.set(None);
    transfer(&l, cwd.path(), TransferReason::Other, None).unwrap();
    l.registry.wait_stopped(&["a1".into()]).await;
    assert_eq!(
        state(&l),
        AgentState::Completed,
        "{}",
        read(&l, "report.md")
    );
}

#[tokio::test]
async fn a_stop_during_the_pause_does_not_pause_the_next_run() {
    let script = format!(
        r#"d="$(dirname "$4")"; if [ -e "$d/ready" ]; then test ! -e "$d/pause.request" || touch "$d/still-paused"; {}; else {HANG}; fi"#,
        ok()
    );
    let (cwd, l) = setup(&worker(&script, &ok()));
    let _installed = Installed::new(&l);
    let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
    let args = with_contract(json!({"task": "t", "background": true}));
    tool.execute(args, &context(cwd.path())).await.unwrap();
    running(&l).await;
    let _started = transfer(&l, cwd.path(), TransferReason::Other, None).unwrap();
    let request = agent_dir(&l).join("pause.request");
    wait_for("the pause request", || request.exists()).await;
    l.registry.stop("a1").unwrap();
    l.registry.wait_stopped(&["a1".into()]).await;
    assert_eq!(state(&l), AgentState::Stopped);
    send(&l, cwd.path(), "go on").await;
    assert_eq!(
        state(&l),
        AgentState::Completed,
        "{}",
        read(&l, "report.md")
    );
    assert!(!agent_dir(&l).join("still-paused").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_kept_past_quit_is_neither_paused_nor_interrupted() {
    let first = r#"d="$(dirname "$4")"; trap 'touch "$d/detached.ack"' USR1; trap 'touch "$d/interrupted"; exit 1' INT; echo $$ > "$d/worker.pid"; touch "$d/ready"; while :; do sleep 0.01; done"#;
    let (cwd, l) = setup(&worker(first, &ok()));
    let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
    let args = with_contract(json!({"task": "t", "background": true}));
    tool.execute(args, &context(cwd.path())).await.unwrap();
    running(&l).await;
    let started = transfer(&l, cwd.path(), TransferReason::Other, None).unwrap();
    let dir = agent_dir(&l);
    wait_for("the pause request", || dir.join("pause.request").exists()).await;
    let kept = tokio::task::block_in_place(|| l.registry.detach_all("s"));
    // Past the pause and the exit wait.
    tokio::time::sleep(Duration::from_millis(900)).await;
    let pid: i32 = read(&l, "worker.pid").trim().parse().unwrap();
    let alive = !pid_dead(pid);
    let paused = dir.join("pause.request").exists();
    // SAFETY: the group of the worker this test started, still unreaped.
    unsafe { libc::killpg(pid, libc::SIGKILL) };
    assert!(kept[0].acked && alive);
    assert!(!paused && !dir.join("interrupted").exists());
    assert!(started.done.unwrap().await.is_err());
    let again = transfer(&l, cwd.path(), TransferReason::Other, None);
    assert!(again.err().unwrap().contains("detached"));
}

#[tokio::test]
async fn the_report_of_a_moved_continuation_hides_the_new_accounts_key() {
    let hang_once = format!(
        r#"if [ -e "$(dirname "$4")/again" ]; then {HANG}; fi; {}"#,
        ok()
    );
    let leak = r#"printf -- '---\nid: a1\nstate: done\n---\n\nkey m4-fake-key-beta\n' > "$(dirname "$4")/report.md""#;
    let (cwd, l) = setup(&worker(&hang_once, &format!("{leak}; {}", ok())));
    run(&l, cwd.path(), None).await;
    let dir = agent_dir(&l);
    std::fs::write(dir.join("again"), "").unwrap();
    let prepared = prepare_continue(&l, "a1", &dir, cwd.path()).unwrap();
    l.registry.reactivate("a1").unwrap();
    spawn_continue_background(&l.registry, prepared);
    running(&l).await;
    let to = Some("beta/org/fallback");
    let started = transfer(&l, cwd.path(), TransferReason::Other, to).unwrap();
    started.done.unwrap().await.unwrap().unwrap();
    l.registry.wait_stopped(&["a1".into()]).await;
    let report = l.registry.take_reports().unwrap();
    assert!(report.contains("[agent a1 finished: done]"), "{report}");
    assert!(report.contains("key "), "{report}");
    assert!(!report.contains("m4-fake-key-beta"), "{report}");
}

#[tokio::test]
async fn a_queued_agent_moves_without_a_slot_on_the_account_it_leaves() {
    // `alpha` runs one worker at a time, and a1 holds that slot.
    let (cwd, l) = setup(&worker(HANG, &ok()));
    let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
    for task in ["holder", "queued"] {
        let args = with_contract(json!({"task": task, "background": true}));
        let out = tool.execute(args, &context(cwd.path())).await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        running(&l).await;
    }
    let queued = l.registry.snapshot()[1].clone();
    assert_eq!((queued.state, queued.pid), (AgentState::Queued, None));
    // Queued on a continuation: it has a transcript to move.
    std::fs::copy(
        agent_dir(&l).join("transcript.jsonl"),
        queued.dir.join("transcript.jsonl"),
    )
    .unwrap();
    // Let a2 reach the queue for the slot.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(l.registry.snapshot()[1].pid, None);
    let to = Some("beta/org/fallback");
    let started = transfer_with(
        &l,
        "a2",
        TransferReason::Network,
        to,
        None,
        cwd.path(),
        None,
    )
    .unwrap();
    let moved = tokio::time::timeout(Duration::from_secs(5), started.done.unwrap()).await;
    let holder = state(&l);
    l.registry.stop("a1").unwrap();
    l.registry.wait_background().await;
    moved.expect("waited for the old account").unwrap().unwrap();
    assert_eq!(holder, AgentState::Running);
    assert_eq!(l.registry.snapshot()[1].state, AgentState::Completed);
}

#[tokio::test]
async fn the_limit_is_checked_again_when_the_switch_is_applied() {
    let (cwd, l) = setup(&worker(HANG, &ok()));
    let (out, ()) = tokio::join!(run(&l, cwd.path(), None), async {
        running(&l).await;
        let started = transfer(&l, cwd.path(), TransferReason::Other, None).unwrap();
        let path = agent_dir(&l).join("tools.json");
        let url = l.spec.parent.as_ref().unwrap().base_url.clone();
        let mut tools: Value = serde_json::from_str(&read(&l, "tools.json")).unwrap();
        let record = json!({"from_account": "alpha", "from_model": "gpt-5.4", "from_base_url": url,
            "to_account": "alpha", "to_model": "gpt-5.4", "to_base_url": url, "reason": "other", "at": "now"});
        tools["transfers"] = json!([record, record, record]);
        std::fs::write(path, tools.to_string()).unwrap();
        let err = started.done.unwrap().await.unwrap().unwrap_err();
        assert!(err.contains("3 times"), "{err}");
    });
    assert!(out.is_error);
    assert_eq!(transfer_records(&agent_dir(&l)).len(), 3);
}

#[tokio::test]
async fn only_the_agents_own_process_is_interrupted() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    let first = r#"d="$(dirname "$4")"; trap 'touch "$d/interrupted"; exit 1' INT; touch "$d/ready"; while :; do sleep 0.01; done"#;
    let (cwd, l) = setup(&worker(first, &ok()));
    // Stands in for a process that got the worker's pid after it was reaped.
    let mut bystander = std::process::Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    let (out, ()) = tokio::join!(run(&l, cwd.path(), None), async {
        running(&l).await;
        l.registry.set_pid("a1", bystander.id());
        let started = transfer(&l, cwd.path(), TransferReason::Other, None).unwrap();
        started.done.unwrap().await.unwrap().unwrap();
    });
    bystander.kill().unwrap();
    let signal = bystander.wait().unwrap().signal();
    assert_eq!(signal, Some(libc::SIGKILL), "the bystander was interrupted");
    assert!(agent_dir(&l).join("interrupted").exists());
    assert!(!out.is_error, "{}", out.content);
}

#[tokio::test]
async fn a_switch_prepared_for_an_older_route_is_refused() {
    let (cwd, l) = setup(&worker(HANG, &ok()));
    let (out, ()) = tokio::join!(run(&l, cwd.path(), None), async {
        running(&l).await;
        let to = Some("beta/org/fallback");
        let started = transfer(&l, cwd.path(), TransferReason::Other, to).unwrap();
        // Another transfer was applied after this one passed its checks.
        let mut route = l.registry.snapshot()[0].route.clone();
        route.model = Some("gpt-5.4-mini".into());
        l.registry.record_route("a1", route, true);
        let err = started.done.unwrap().await.unwrap().unwrap_err();
        assert!(err.contains("moved to another model meanwhile"), "{err}");
    });
    assert!(out.is_error);
    assert!(transfer_records(&agent_dir(&l)).is_empty());
}

/// The capability hint: split first, move a redo, say nothing when the
/// provider or the user ended the run.
#[test]
fn one_failure_hint_matches_how_the_worker_ended() {
    use crate::tool::agent::transfer::failure_hint;
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let plan = crate::agent::brief::plan_from_value(
        &json!({
            "goals": [{"goal": "g", "acceptance": "a"}],
            "plan": {"assessment": crate::agent::difficulty::test_assessment(&[]), "steps": [{"do": "one", "how": "h", "verify": "v"}]}
        }),
        "",
    )
    .unwrap();
    crate::agent::brief::write_plan(d, &plan).unwrap();
    std::fs::write(d.join("transcript.jsonl"), "x\n").unwrap();
    let brief = |extra: &str| {
        std::fs::write(d.join("brief.md"), format!("---\nid: a1\n{extra}---\n")).unwrap()
    };
    let hint = |status: &str, kind| failure_hint("a1", d, status, kind, None);
    brief("");
    for status in ["limit_reached", "completed", "failed"] {
        let h = hint(status, None).unwrap();
        assert!(h.contains("split the remaining steps") && h.contains("\"supersedes\": \"a1\""));
        assert!(!h.contains("agent_transfer"), "{h}");
    }
    assert!(hint("failed", Some(ErrorKind::Other)).is_some());
    for kind in [ErrorKind::Server, ErrorKind::RateLimit, ErrorKind::Billing] {
        assert_eq!(hint("failed", Some(kind)), None);
    }

    std::fs::remove_file(d.join("transcript.jsonl")).unwrap();
    assert!(hint("failed", None).is_some());

    brief("supersedes: a0\n");
    let h = hint("limit_reached", None).unwrap();
    assert!(h.contains("agent_transfer") && h.contains("\"reason\": \"capability\""));
    assert!(!h.contains("split"), "{h}");

    brief("stop_by: user\n");
    assert_eq!(hint("limit_reached", None), None);

    brief("");
    std::fs::write(d.join("events.jsonl"), "{\"kind\":\"provider_failure\"}\n").unwrap();
    assert_eq!(hint("completed", None), None);
    std::fs::remove_file(d.join("events.jsonl")).unwrap();
    std::fs::create_dir(d.join("steps")).unwrap();
    std::fs::write(d.join("steps/01.md"), "done").unwrap();
    assert_eq!(hint("completed", None), None);
}

#[tokio::test]
async fn a_limit_reached_report_carries_the_hint_once() {
    let limit = json!({"session_id":"s","model":"m","finish_reason":"stop","duration_ms":1,
        "usage":{},"messages":[],"status":"limit_reached"});
    let limit = format!("echo '{limit}'");
    let (cwd, l) = setup(&worker(&limit, &limit));
    let out = run(&l, cwd.path(), None).await;
    let needle = "split the remaining steps";
    assert_eq!(out.content.matches(needle).count(), 1, "{}", out.content);
    assert_eq!(read(&l, "report.md").matches(needle).count(), 1);

    // A redo records what it replaced, so its own failure says to move it.
    let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
    let ctx = ToolContext {
        cwd: cwd.path().to_path_buf(),
    };
    let args = with_contract(json!({"task": "rest", "supersedes": "a1", "background": false}));
    let out = tool.execute(args, &ctx).await.unwrap();
    assert!(!out.content.contains(needle), "{}", out.content);
    assert_eq!(
        out.content.matches("agent_transfer {").count(),
        1,
        "{}",
        out.content
    );
}
