use super::*;

/// [`spawn_and_collect_with`] without a pid hook.
async fn spawn_and_collect(command: Command, timeout: Duration) -> ToolOutput {
    spawn_and_collect_with(command, timeout, std::future::pending(), |_| {}).await
}

/// A valid dispatch contract (1 goal, 1 step) for fixtures.
fn test_plan() -> crate::agent::brief::DispatchPlan {
    crate::agent::brief::plan_from_value(&with_contract(json!({"task": "t"})), "").unwrap()
}

/// Fill in a valid `goals` + `plan` wherever a dispatch item (top level
/// with `task`, or each `tasks`/`chain` entry) lacks one.
fn with_contract(mut v: Value) -> Value {
    fn fill(it: &mut Value) {
        if let Some(o) = it.as_object_mut() {
            o.entry("goals")
                .or_insert_with(|| json!([{"goal": "do the task", "acceptance": "it is done"}]));
            o.entry("plan").or_insert_with(
                || json!({"steps": [{"do": "do it", "how": "h", "verify": "v", "goal": 1}]}),
            );
            if let Some(plan) = o.get_mut("plan").and_then(Value::as_object_mut) {
                plan.entry("assessment")
                    .or_insert_with(|| crate::agent::difficulty::test_assessment(&[]));
            }
        }
    }
    if v.get("task").is_some() {
        fill(&mut v);
    }
    if let Some(arr) = v.as_array_mut() {
        arr.iter_mut().for_each(fill);
    }
    for list in ["tasks", "chain"] {
        if let Some(arr) = v.get_mut(list).and_then(Value::as_array_mut) {
            arr.iter_mut().for_each(fill);
        }
    }
    v
}

fn brief_fixture(dir: &Path) {
    use crate::agent::brief::{render_brief_with_meta, BriefMeta, BriefSpec};
    std::fs::create_dir_all(dir).unwrap();
    let spec = BriefSpec {
        task: "t".into(),
        role: None,
        tools: vec![],
        model: None,
        plan: None,
    };
    let meta = BriefMeta {
        route: Default::default(),
        id: "a1".into(),
        state: "running".into(),
        started: "2026-10-04T10:00:00+08:00".into(),
        parent: "run".into(),
        label: None,
        worktree: None,
        branch: None,
        personality: None,
        name: None,
    };
    std::fs::write(dir.join("brief.md"), render_brief_with_meta(&spec, &meta)).unwrap();
}

#[test]
fn concurrent_worktree_outcome_and_state_both_survive() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = crate::worktree::Worktree {
        path: tmp.path().join("wt"),
        branch: "b".into(),
        base: "base".into(),
        repo_root: tmp.path().into(),
    };
    for round in 0..20 {
        let dir = tmp.path().join("run").join(format!("a{round}"));
        brief_fixture(&dir);
        let barrier = std::sync::Barrier::new(3);
        std::thread::scope(|s| {
            s.spawn(|| {
                barrier.wait();
                record_worktree_outcome(
                    &dir,
                    &wt,
                    &crate::worktree::WorktreeOutcome::Removed,
                    None,
                );
            });
            s.spawn(|| {
                barrier.wait();
                crate::archive::set_agent_state(&dir, "completed").unwrap();
            });
            s.spawn(|| {
                barrier.wait();
                crate::agent::brief::update_front_matter(&dir, &[("difficulty", "hard")]).unwrap();
            });
        });
        let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap();
        let get = |k| crate::agent::brief::front_matter_get(&brief, k);
        assert_eq!(get("state").as_deref(), Some("completed"), "{brief}");
        assert_eq!(
            get("worktree_outcome").as_deref(),
            Some(crate::worktree::WorktreeOutcome::Removed.key()),
            "{brief}"
        );
        assert_eq!(get("difficulty").as_deref(), Some("hard"), "{brief}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("brief.md"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}

#[cfg(unix)]
#[test]
fn write_private_creates_and_replaces_with_mode_0600() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("tools.json");
    std::fs::write(&p, "old").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    write_private(&p, "new").unwrap();
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
    assert_eq!(
        std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let fresh = tmp.path().join("fresh.md");
    write_private(&fresh, "x").unwrap();
    assert_eq!(
        std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let names: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
}

#[test]
fn prepare_run_and_prepare_continue_strip_nanopi_run_id_from_child_env() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&crate::config::AgentConfig::default());
    let l = Launcher {
        registry: reg,
        spec: ChildLaunchSpec {
            parent: Some(endpoint_fixture("M")),
            ..Default::default()
        },
        program: ChildProgram {
            program: PathBuf::from("true"),
            leading_args: Vec::new(),
        },
    };
    let agent = crate::agent::agents::AgentConfig {
        name: "scout".into(),
        description: "d".into(),
        tools: Some(vec![]),
        model: None,
        system_prompt: String::new(),
        source: crate::agent::agents::AgentSource::User,
        file_path: PathBuf::from("/nonexistent/scout.md"),
    };
    let prepared = prepare_run(&l, &agent, "task", tmp.path(), None, None, None).unwrap();
    let envs: Vec<_> = prepared.command.as_std().get_envs().collect();
    assert!(
        envs.iter()
            .any(|(k, v)| *k == "NANOPI_RUN_ID" && v.is_none()),
        "{envs:?}"
    );

    let continued = prepare_continue(&l, &prepared.id, &prepared.dir, tmp.path()).unwrap();
    let envs2: Vec<_> = continued.command.as_std().get_envs().collect();
    assert!(
        envs2
            .iter()
            .any(|(k, v)| *k == "NANOPI_RUN_ID" && v.is_none()),
        "{envs2:?}"
    );
}

#[test]
fn o6_legacy_continuation_refuses_a_different_model_or_account() {
    let tmp = tempfile::tempdir().unwrap();
    let mut l = Launcher {
        registry: AgentRegistry::new(&crate::config::AgentConfig::default()),
        spec: ChildLaunchSpec {
            parent: Some(endpoint_fixture("original")),
            ..Default::default()
        },
        program: ChildProgram {
            program: PathBuf::from("true"),
            leading_args: Vec::new(),
        },
    };
    let p = prepare_run(&l, &agent_fixture(), "task", tmp.path(), None, None, None).unwrap();
    let check = |l: &Launcher| prepare_continue(l, &p.id, &p.dir, tmp.path());
    assert!(check(&l).is_ok());
    l.spec.parent.as_mut().unwrap().model = "other".into();
    assert!(check(&l).is_err());
    l.spec.parent = Some(endpoint_fixture("original"));
    l.spec.parent.as_mut().unwrap().account_id = "other".into();
    assert!(check(&l).is_err());
}

/// A dispatch contract lands in the brief (`## Goals`/`## Steps` and
/// front-matter `difficulty`) and in `plan.json`, survives a
/// continuation in the same directory, and a dispatch without one
/// writes neither.
#[test]
fn dispatch_plan_is_written_and_survives_continuation() {
    let tmp = tempfile::tempdir().unwrap();
    let l = Launcher {
        registry: AgentRegistry::new(&crate::config::AgentConfig::default()),
        spec: ChildLaunchSpec {
            parent: Some(endpoint_fixture("original")),
            ..Default::default()
        },
        program: ChildProgram {
            program: PathBuf::from("true"),
            leading_args: Vec::new(),
        },
    };
    let plan = crate::agent::brief::plan_from_value(&json!({
        "goals": [{"goal": "fix the bug", "acceptance": "tests pass"}],
        "plan": {"assessment": crate::agent::difficulty::test_assessment(&[]), "steps": (["inspect", "fix", "test", "lint", "report"].map(|t| json!({"do": t, "how": "h", "verify": "v", "goal": 1}))),
                 "estimated_calls": {"min": 3, "max": 6}}
    }), "").unwrap();
    let p = prepare_routed_run(
        &l,
        &agent_fixture(),
        "task",
        tmp.path(),
        None,
        None,
        None,
        None,
        Some(&plan),
        false,
    )
    .unwrap();
    let brief = std::fs::read_to_string(p.dir.join("brief.md")).unwrap();
    assert!(
        brief.contains("## Goals\n\n1. fix the bug\n   Acceptance: tests pass"),
        "{brief}"
    );
    assert!(
        brief.contains("## Steps") && brief.contains("3. test (goal 1)"),
        "{brief}"
    );
    assert!(
        brief.contains("Estimated model calls: 3–6 — an estimate"),
        "{brief}"
    );
    assert_eq!(
        crate::agent::brief::front_matter_get(&brief, "difficulty").as_deref(),
        Some("medium")
    );
    assert_eq!(crate::agent::brief::load_plan(&p.dir).as_ref(), Some(&plan));
    assert_eq!(
        crate::agent::brief::load_plan(&p.dir).unwrap().step_texts(),
        ["inspect", "fix", "test", "lint", "report"]
    );
    prepare_continue(&l, &p.id, &p.dir, tmp.path()).unwrap();
    assert_eq!(crate::agent::brief::load_plan(&p.dir), Some(plan));

    let q = prepare_routed_run(
        &l,
        &agent_fixture(),
        "task",
        tmp.path(),
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    assert!(!q.dir.join(crate::agent::brief::PLAN_FILE).exists());
    let brief = std::fs::read_to_string(q.dir.join("brief.md")).unwrap();
    assert!(
        !brief.contains("## Steps") && !brief.contains("difficulty:"),
        "{brief}"
    );
    assert!(crate::agent::brief::load_plan(&q.dir).is_none());
}

fn contract(steps: usize) -> crate::agent::brief::DispatchPlan {
    crate::agent::brief::plan_from_value(&json!({
        "goals": [{"goal": "g", "acceptance": "a"}],
        "plan": {"assessment": crate::agent::difficulty::test_assessment(&[]), "steps": (0..steps).map(|i| json!({"do": format!("s{i}"), "how": "h", "verify": "v", "goal": 1})).collect::<Vec<_>>()}
    }), "").unwrap()
}

/// Without worker routing the worker runs on the parent's model (or an
/// inline/agent-file model), judged by the same frontier rule.
#[test]
fn unrouted_dispatch_checks_the_parent_or_pinned_model() {
    let tmp = tempfile::tempdir().unwrap();
    let launcher = |model: &str| Launcher {
        registry: AgentRegistry::new(&crate::config::AgentConfig::default()),
        spec: ChildLaunchSpec {
            parent: Some(endpoint_fixture(model)),
            ..Default::default()
        },
        program: ChildProgram {
            program: PathBuf::from("true"),
            leading_args: Vec::new(),
        },
    };
    let run = |l: &Launcher, agent: &AgentConfig, n: usize| {
        prepare_routed_run(
            l,
            agent,
            "task",
            tmp.path(),
            None,
            None,
            None,
            None,
            Some(&contract(n)),
            false,
        )
    };
    let plain = launcher("plain-model");
    assert!(run(&plain, &agent_fixture(), 8).is_ok());
    assert!(run(&plain, &agent_fixture(), 9).is_ok());
    assert!(run(&launcher("claude-opus-5-5"), &agent_fixture(), 12).is_ok());
    // The `/account` ceiling of the parent's account/model applies.
    std::fs::write(
        tmp.path().join("accounts.toml"),
        "[accounts.fixture]\nbase_url = \"http://127.0.0.1:1/v1\"\nkey_env = \"X\"\n",
    )
    .unwrap();
    for (model, max) in [
        ("plain-model", crate::agent::difficulty::Difficulty::Medium),
        ("other-model", crate::agent::difficulty::Difficulty::Easy),
    ] {
        crate::account::AccountStore::set_model_max_difficulty(tmp.path(), "fixture", model, max)
            .unwrap();
    }
    let capped = |model: &str| {
        let mut l = launcher(model);
        l.spec.health_home = Some(tmp.path().to_path_buf());
        l
    };
    assert!(run(&capped("plain-model"), &agent_fixture(), 8).is_ok());
    let err = run(&capped("plain-model"), &agent_fixture(), 9)
        .err()
        .unwrap()
        .content;
    assert!(
        err.contains("highest difficulty available now is medium"),
        "{err}"
    );
    let err = run(&capped("other-model"), &agent_fixture(), 5)
        .err()
        .unwrap()
        .content;
    assert!(
        err.contains("highest difficulty available now is easy"),
        "{err}"
    );
    // An inline model is checked against its own account setting.
    let mut pinned = agent_fixture();
    pinned.model = Some("other-model".into());
    let err = run(&capped("claude-opus-5-5"), &pinned, 5)
        .err()
        .unwrap()
        .content;
    assert!(err.contains("other-model takes at most easy"), "{err}");
}

#[test]
fn cap_report_leaves_small_report_unchanged() {
    let text = "a".repeat(100);
    let path = Path::new("/tmp/report.md");
    assert_eq!(cap_report(text.clone(), path), text);
}

#[test]
fn cap_report_truncates_at_8kb_with_path_note() {
    let text = "x".repeat(20 * 1024);
    let path = Path::new("/tmp/agents/run/a1/report.md");
    let capped = cap_report(text, path);
    assert!(capped.len() <= PARENT_REPORT_CAP + 200);
    assert!(capped.contains("report truncated"));
    assert!(capped.contains("/tmp/agents/run/a1/report.md"));
}

/// A multibyte character straddling the cap is dropped whole instead of
/// panicking, and a cap inside the very first character yields just the note.
#[test]
fn cap_report_cuts_multibyte_text_on_a_char_boundary() {
    let path = Path::new("/tmp/agents/run/a1/report.md");
    // 3-byte chars: 8192 is not a multiple of 3, so the cap lands mid-char.
    let text = "你".repeat(PARENT_REPORT_CAP);
    let capped = cap_report(text, path);
    let body = capped.split("\n…(report truncated").next().unwrap();
    assert!(body.len() <= PARENT_REPORT_CAP && body.chars().all(|c| c == '你'));
    assert_eq!(body.len() % 3, 0);
    assert!(capped.contains("report truncated"));
}

/// A stopped or failed worker with no report of its own still gets the
/// submitted steps, its state and k/N; the parent's cap still applies.
#[test]
fn ensure_report_stitches_partial_steps_and_cap_still_applies() {
    for (state, why) in [
        (AgentState::Stopped, "stopped by parent"),
        (AgentState::Failed, "provider down"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let plan = crate::agent::brief::plan_from_value(
            &json!({
                "goals": [{"goal": "g", "acceptance": "a"}],
                "plan": {"assessment": crate::agent::difficulty::test_assessment(&[]), "steps": [{"do": "one", "how": "h", "verify": "v", "goal": 1}, {"do": "two", "how": "h", "verify": "v", "goal": 1}]}
            }),
            "",
        )
        .unwrap();
        crate::agent::brief::write_plan(dir.path(), &plan).unwrap();
        std::fs::create_dir(dir.path().join("steps")).unwrap();
        std::fs::write(
            dir.path().join("steps/01.md"),
            "# Step 1: one\n\nCompleted: 2026-12-10T06:00:00.000Z\n\n## Summary\n\nfirst done\n",
        )
        .unwrap();
        let reason = format!("{} {why}", "x".repeat(PARENT_REPORT_CAP));
        ensure_report(dir.path(), "a1", state, &reason);
        let path = dir.path().join("report.md");
        let report = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            crate::agent::brief::front_matter_get(&report, "state").as_deref(),
            Some(state.as_str())
        );
        assert!(
            report.contains(&format!("State: {} · Completed 1/2.", state.as_str())),
            "{report}"
        );
        assert!(
            report.contains("- Step 1: one — [submitted](steps/01.md)")
                && report.contains("- Step 2: two — incomplete"),
            "{report}"
        );
        assert!(
            report.contains("first done") && report.trim_end().ends_with(why),
            "{report}"
        );
        let capped = cap_report(report, &path);
        assert!(
            capped.len() < PARENT_REPORT_CAP + 200 && capped.contains("report truncated"),
            "{}",
            capped.len()
        );
    }
}

#[test]
fn cap_report_never_splits_a_utf8_char() {
    // Multi-byte char ('é', 2 bytes) straddling the 8 KiB cut point.
    let mut text = "a".repeat(PARENT_REPORT_CAP - 1);
    text.push('é');
    text.push_str(&"b".repeat(100));
    let path = Path::new("/tmp/report.md");
    let capped = cap_report(text, path);
    // Must be valid UTF-8 (String guarantees this) and must not
    // contain a replacement character from a bad cut.
    assert!(!capped.contains('\u{FFFD}'));
    assert!(capped.contains("report truncated"));
}

#[test]
fn roster_and_all_schema_shapes_share_exactly_the_same_ids() {
    let (home, store, cfg, ep) = crate::worker_routing::tests::fixture();
    let mut spec = ChildLaunchSpec::default();
    spec.configure(home.path(), store, &cfg, ep);
    let r = spec.routing.clone().unwrap();
    let tool = AgentTool {
        spec: Some(spec),
        ..Default::default()
    };
    let schema = tool.spec().parameters;
    let p = &schema["properties"];
    // Profile routing picks worker models in code: no model field at all.
    for p in [
        p,
        &p["tasks"]["items"]["properties"],
        &p["chain"]["items"]["properties"],
    ] {
        assert!(
            p.get("model").is_none() && p.get("model_reason").is_none(),
            "{p}"
        );
    }
    let prompt = crate::agent::system_prompt::worker_roster(&r);
    let ids: Vec<_> = prompt
        .lines()
        .filter_map(|l| l.strip_prefix('`')?.split_once("` | ").map(|(id, _)| id))
        .collect();
    assert_eq!(ids, r.ids());
    assert!(!prompt.contains("fixture-alpha") && !prompt.contains("127.0.0.1"));
}

#[test]
fn pool_refresh_replaces_roster_for_future_launches_not_existing_snapshots() {
    let (home, store, mut cfg, ep) = crate::worker_routing::tests::fixture();
    let mut spec = ChildLaunchSpec::default();
    spec.configure(home.path(), store.clone(), &cfg, ep.clone());
    let running = spec.clone();
    cfg.workers
        .as_mut()
        .unwrap()
        .pool
        .as_mut()
        .unwrap()
        .retain(|r| r.to_string() != "beta/org/custom");
    spec.configure(home.path(), store, &cfg, ep);
    let new = spec.routing.as_ref().unwrap();
    let old = running.routing.as_ref().unwrap();
    assert_eq!(new.preference, old.preference);
    assert!(old.ids().contains(&"beta/org/custom"));
    assert!(!new.ids().contains(&"beta/org/custom"));
    assert!(!crate::agent::system_prompt::worker_roster(new).contains("beta/org/custom"));
}

#[test]
fn orchestrator_only_pool_offers_no_enum_and_roster_says_own_model() {
    let (home, store, mut cfg, ep) = crate::worker_routing::tests::fixture();
    let w = cfg.workers.as_mut().unwrap();
    w.default = None;
    w.pool = Some(vec![]);
    let mut spec = ChildLaunchSpec::default();
    spec.configure(home.path(), store.clone(), &cfg, ep.clone());
    let r = spec.routing.clone().unwrap();
    let tool = AgentTool {
        spec: Some(spec),
        ..Default::default()
    };
    assert!(tool.spec().parameters["properties"].get("model").is_none());
    let roster = crate::agent::system_prompt::worker_roster(&r);
    assert!(
        roster.contains("`alpha/gpt-5.4`, your own model") && !roster.contains(" | "),
        "{roster}"
    );
    // With a pool: the roster is listed, but the orchestrator never picks.
    cfg.workers.as_mut().unwrap().pool = Some(vec!["beta/claude-sonnet-4-5".parse().unwrap()]);
    let mut spec = ChildLaunchSpec::default();
    spec.configure(home.path(), store, &cfg, ep);
    let r = spec.routing.clone().unwrap();
    let roster = crate::agent::system_prompt::worker_roster(&r);
    assert!(
        roster.contains("`beta/claude-sonnet-4-5` |")
            && roster.contains("Fixed routing")
            && roster.contains("You do not choose worker models"),
        "{roster}"
    );
}

#[test]
fn child_injects_only_selected_credential_and_strips_account_env_names() {
    let (home, store, cfg, ep) = crate::worker_routing::tests::fixture();
    let mut spec = ChildLaunchSpec::default();
    spec.configure(home.path(), store, &cfg, ep.clone());
    let (routed, _) = spec
        .routing
        .as_ref()
        .unwrap()
        .resolve(
            &ep,
            Difficulty::Easy,
            "worker",
            None,
            Some("beta/org/custom"),
            None,
            crate::worker_routing::tests::key,
        )
        .unwrap();
    let mut cmd = Command::new("unused");
    cmd.env("ALPHA_TEST_TOKEN", "fixture-alpha")
        .env("BETA_TEST_TOKEN", "fixture-beta");
    configure_child_env(&mut cmd, &spec, Some(&routed), "a1");
    let env: std::collections::BTreeMap<_, _> = cmd
        .as_std()
        .get_envs()
        .map(|(k, v)| (k.to_str().unwrap(), v.map(|v| v.to_str().unwrap())))
        .collect();
    assert_eq!(env["ALPHA_TEST_TOKEN"], None);
    assert_eq!(env["BETA_TEST_TOKEN"], None);
    assert_eq!(env["OPENAI_API_KEY"], Some("fixture-beta"));
    assert_eq!(env["NANOPI_ROLE"], Some("worker"));
    let argv = build_child_args(&spec.limits, home.path(), &[], Some(&routed)).join(" ");
    assert!(argv.contains("--model org/custom --base-url http://127.0.0.1:12/v1 --api-kind anthropic --provider anthropic --account beta"));
    assert!(!argv.contains("fixture-"));
}

#[tokio::test]
async fn out_of_pool_is_soft_and_does_not_reserve_an_agent() {
    let (home, store, cfg, ep) = crate::worker_routing::tests::fixture();
    let mut spec = ChildLaunchSpec::default();
    spec.configure(home.path(), store, &cfg, ep);
    let reg = AgentRegistry::new(&Default::default());
    let tool = AgentTool::with_parts(reg.clone(), spec, ChildProgram::default());
    for model in ["beta/not-allowed", "beta/org/custom"] {
        let out = tool
            .execute(
                with_contract(json!({"task":"test", "model":model})),
                &ToolContext {
                    cwd: home.path().into(),
                },
            )
            .await
            .unwrap();
        assert!(
            out.is_error
                && out.content.contains("`model` is not accepted")
                && out.content.contains("[workers.overrides]"),
            "{}",
            out.content
        );
    }
    assert!(reg.snapshot().is_empty());
}

#[test]
fn description_puts_repeated_verification_last_and_keeps_small_briefs_short() {
    let d = AgentTool::default().spec().description;
    assert!(
        d.contains("only in the last step") && d.contains("diff --check"),
        "{d}"
    );
    assert!(
        d.contains("small task's brief short") && d.contains("one edit then one check"),
        "{d}"
    );
    assert!(
        d.contains("within 30 minutes") && d.contains("`step_overdue`") && d.contains("redispatch"),
        "{d}"
    );
}

/// Report contract (steps are the ledger, the report is the conclusion):
/// the tool description must state the four-section report, the 40-line
/// cap, no checklist, the `final` marker exemption and its limits.
#[test]
fn description_states_the_four_section_report_and_final_marker() {
    let d = AgentTool::default().spec().description;
    assert!(
        d.contains("steps are the ledger, the report is the conclusion"),
        "{d}"
    );
    assert!(d.contains("exactly four sections"), "{d}");
    assert!(
        d.contains("per-goal verdict: met or unmet with evidence"),
        "{d}"
    );
    assert!(d.contains("final verification's real exit code"), "{d}");
    assert!(
        d.contains("files changed; deviations from the brief; open issues"),
        "{d}"
    );
    assert!(
        d.contains("never repeating details a step summary already records"),
        "{d}"
    );
    assert!(d.contains("at most 40 lines"), "{d}");
    assert!(d.contains("no checklist"), "{d}");
    assert!(
        d.contains("may end its last `step_done` summary with a lone line `final`"),
        "{d}"
    );
    assert!(d.contains("counts as the final report"), "{d}");
    assert!(
        d.contains("Any deviation or an interruption still requires the full report"),
        "{d}"
    );
}

#[test]
fn worker_gets_its_own_cargo_target_dir_unless_the_user_set_one() {
    let dir = Path::new("/x/.nanopi/agents/20261210-225424-9caa115c/a4");
    let own = worker_cargo_target_dir(None, dir, "a4").unwrap();
    assert_eq!(
        own,
        std::env::temp_dir().join("nanopi-target-20261210-225424-9caa115c-a4")
    );
    let other = worker_cargo_target_dir(None, &dir.with_file_name("a5"), "a5").unwrap();
    assert_ne!(own, other);
    assert_eq!(
        worker_cargo_target_dir(Some(std::ffi::OsStr::new("")), dir, "a4"),
        Some(own.clone())
    );
    assert_eq!(
        worker_cargo_target_dir(Some(std::ffi::OsStr::new("/mine")), dir, "a4"),
        None
    );

    // Applied to the spawned command; the user's value is never overridden.
    let mut cmd = Command::new("unused");
    set_worker_cargo_target_dir(&mut cmd, dir, "a4");
    let got = cmd
        .as_std()
        .get_envs()
        .find(|(k, _)| *k == "CARGO_TARGET_DIR")
        .and_then(|(_, v)| v.map(PathBuf::from));
    match std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()) {
        Some(_) => assert_eq!(
            got, None,
            "user CARGO_TARGET_DIR must be inherited, not overridden"
        ),
        None => assert_eq!(got, Some(own)),
    }
}

#[test]
fn spec_schema_exposes_inline_overrides_and_optional_agent() {
    let spec = AgentTool::default().spec();
    let params = spec.parameters;
    let props = &params["properties"];
    for key in [
        "agent",
        "task",
        "role",
        "tools",
        "model",
        "description",
        "tasks",
        "chain",
        "agent_scope",
        "cwd",
        "plan",
    ] {
        assert!(props[key].is_object(), "missing top-level property {key}");
    }
    assert_eq!(props["tools"]["type"], json!("array"));
    assert_eq!(props["tools"]["items"]["type"], json!("string"));

    for list in ["tasks", "chain"] {
        let item_props = &props[list]["items"]["properties"];
        for key in [
            "agent",
            "task",
            "cwd",
            "role",
            "tools",
            "model",
            "description",
            "plan",
        ] {
            assert!(
                item_props[key].is_object(),
                "missing {list} item property {key}"
            );
        }
        assert_eq!(
            props[list]["items"]["required"],
            json!(["task", "goals", "plan"])
        );
        assert!(item_props["goals"].is_object() && item_props.get("difficulty").is_none());
    }

    let desc = spec.description;
    assert!(props["agent"]["description"]
        .as_str()
        .unwrap()
        .contains("optional"));
    assert!(desc.contains("sequence of dependent steps"));
}

/// `tasks`/`chain` items repeat the top-level fields without repeating their
/// text, and differ from them in nothing but that text.
#[test]
fn batch_item_fields_match_the_top_level_structure() {
    let params = AgentTool::default().spec().parameters;
    let top = &params["properties"];
    for (list, extra) in [("tasks", vec!["scope"]), ("chain", vec![])] {
        let props = top[list]["items"]["properties"].as_object().unwrap();
        for key in BATCH_FIELDS {
            assert!(props.contains_key(key), "{list} lacks {key}");
        }
        for (key, field) in props {
            if extra.contains(&key.as_str()) {
                continue;
            }
            let (mut nested, mut shared) = (field.clone(), top[key].clone());
            strip_descriptions(&mut nested);
            strip_descriptions(&mut shared);
            assert_eq!(nested, shared, "{list}.{key}");
            if BATCH_FIELDS.contains(&key.as_str()) {
                assert_eq!(*field, nested, "{list}.{key} repeats its text");
            }
        }
    }
}

/// The spec goes out with every request: keep it from growing back.
#[test]
fn spec_stays_under_its_size_ceiling() {
    let spec = AgentTool::default().spec();
    let size = spec.description.len() + spec.parameters.to_string().len();
    assert!(size <= 14_000, "agent spec is {size} bytes");
}

#[test]
fn parse_scope_defaults_to_user() {
    assert_eq!(parse_scope(&json!({})).unwrap(), AgentScope::User);
    assert_eq!(
        parse_scope(&json!({"agent_scope": "project"})).unwrap(),
        AgentScope::Project
    );
    assert_eq!(
        parse_scope(&json!({"agent_scope": "both"})).unwrap(),
        AgentScope::Both
    );
    assert!(parse_scope(&json!({"agent_scope": "nope"})).is_err());
}

#[test]
fn final_assistant_text_picks_last_nonempty_assistant() {
    let env = JsonEnvelope {
        session_id: "s".into(),
        model: "m".into(),
        finish_reason: "stop".into(),
        duration_ms: 0,
        usage: json!({}),
        messages: vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": "first"}),
            json!({"role": "user", "content": "again"}),
            json!({"role": "assistant", "content": "final answer"}),
        ],
        ..Default::default()
    };
    assert_eq!(final_assistant_text(&env), "final answer");
}

#[test]
fn final_assistant_text_empty_when_no_assistant() {
    let env = JsonEnvelope {
        session_id: "s".into(),
        model: "m".into(),
        finish_reason: "stop".into(),
        duration_ms: 0,
        usage: json!({}),
        messages: vec![json!({"role": "user", "content": "hi"})],
        ..Default::default()
    };
    assert_eq!(final_assistant_text(&env), "");
}

fn ok_output(content: &str) -> ToolOutput {
    ToolOutput {
        content: content.into(),
        is_error: false,
        metadata: Some(json!({"finish_reason": "stop", "usage": {"input": 1}})),
        images: Vec::new(),
    }
}

#[test]
fn a_nested_mode_field_is_named_with_its_location() {
    let err = |args| select_mode(&args).unwrap_err();
    assert_eq!(
        err(
            json!({"goals": [], "plan": {"assessment": crate::agent::difficulty::test_assessment(&[]), "steps": [], "task": "x"}})
        ),
        "`task` is inside `plan`; move it to the top level, next to `goals` and `plan`"
    );
    assert_eq!(
        err(json!({"goals": [{"goal": "g"}, {"task": "x"}], "plan": {}})),
        "`task` is inside `goals[1]`; move it to the top level, next to `goals` and `plan`"
    );
    assert_eq!(
        err(json!({"plan": {"chain": []}})),
        "`chain` is inside `plan`; move it to the top level"
    );
    assert_eq!(
        err(json!({"plan": {}})),
        "provide exactly one of `task`, `tasks`, or `chain`"
    );
    for field in ["tasks", "chain"] {
        let items = json!([
            with_contract(json!({"task": "ok"})),
            {"goals": [], "plan": {"task": "x"}}
        ]);
        assert_eq!(
            parse_items(&items, field).unwrap_err(),
            format!(
                "`task` is inside `{field}[1].plan`; move it to `{field}[1]`, next to its `goals` and `plan`"
            )
        );
    }
}

#[test]
fn select_mode_requires_exactly_one() {
    assert_eq!(select_mode(&json!({"task": "x"})).unwrap(), Mode::Single);
    assert_eq!(select_mode(&json!({"tasks": []})).unwrap(), Mode::Parallel);
    assert_eq!(select_mode(&json!({"chain": []})).unwrap(), Mode::Chain);
    // none
    assert!(select_mode(&json!({"agent": "a"})).is_err());
    // more than one
    assert!(select_mode(&json!({"task": "x", "tasks": []})).is_err());
    assert!(select_mode(&json!({"tasks": [], "chain": []})).is_err());
    assert!(select_mode(&json!({"task": "x", "tasks": [], "chain": []})).is_err());
}

#[test]
fn substitute_previous_replaces_all_occurrences() {
    assert_eq!(substitute_previous("a {previous} b", "X"), "a X b");
    assert_eq!(substitute_previous("{previous}{previous}", "X"), "XX");
    // first step: empty previous
    assert_eq!(substitute_previous("do {previous}", ""), "do ");
    // no placeholder: untouched
    assert_eq!(substitute_previous("plain", "X"), "plain");
    // escaped: the literal text, whatever the previous report is
    for previous in ["X", ""] {
        assert_eq!(
            substitute_previous("a {{previous}} b", previous),
            "a {previous} b"
        );
    }
    assert_eq!(
        substitute_previous("{{previous}}{previous} {previous}{{previous}}", "X"),
        "{previous}X X{previous}"
    );
    assert_eq!(
        substitute_previous("{{previous}}: {previous}.", ""),
        "{previous}: ."
    );
    // the inserted report is never rescanned
    let report = "{previous} and {{previous}}";
    assert_eq!(
        substitute_previous("{previous}|{{previous}}|{previous}", report),
        format!("{report}|{{previous}}|{report}")
    );
    // other braces and non-ASCII text stay
    assert_eq!(
        substitute_previous("{é} {{x}} {previous {{previous} {", "X"),
        "{é} {{x}} {previous {X {"
    );
}

#[test]
fn parse_items_validates_shape() {
    let items = parse_items(
        &with_contract(
            json!([{"agent": "a", "task": "t"}, {"agent": "b", "task": "u", "cwd": "sub"}]),
        ),
        "tasks",
    )
    .unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[1].cwd.as_deref(), Some("sub"));
    assert!(parse_items(&json!({}), "tasks").is_err());
    // `agent` is optional (DYN-01): a bare `{task}` item is valid and
    // resolves to the built-in general-purpose agent downstream.
    let items = parse_items(&with_contract(json!([{"task": "t"}])), "tasks").unwrap();
    assert_eq!(items[0].agent, None);
    // `task` is still required.
    assert!(parse_items(&with_contract(json!([{"agent": "a"}])), "tasks").is_err());
}

/// The dispatch contract is required in every mode's item, `difficulty`
/// is no longer a parameter, and errors name the array position.
#[test]
fn parse_item_requires_goals_and_plan_in_every_mode() {
    let item = parse_item(&json!({
        "task": "t",
        "goals": [{"goal": "fix", "acceptance": "tests pass"}],
        "plan": {"assessment": crate::agent::difficulty::test_assessment(&[]), "steps": [{"do": "read", "how": "h", "verify": "v", "goal": 1}, {"do": "test", "how": "h", "verify": "v", "goal": 1}], "estimated_calls": {"min": 2, "max": 4}}
    }), "").unwrap();
    assert_eq!(item.plan.step_texts(), ["read", "test"]);
    assert_eq!(
        item.plan.estimated_calls.and_then(|e| e.range()),
        Some((2, 4))
    );
    assert_eq!(item.difficulty(), Difficulty::Easy);

    // Missing in any of the three modes is refused.
    for (args, key) in [
        (json!({"task": "t"}), "`goals`"),
        (json!({"tasks": [{"task": "t"}]}), "`tasks[0].goals`"),
        (
            json!({"chain": [{"task": "t", "goals": [{"goal": "g", "acceptance": "a"}]}]}),
            "`chain[0].plan`",
        ),
    ] {
        let err = match args.get("tasks").or(args.get("chain")) {
            Some(list) => parse_items(
                list,
                if args.get("tasks").is_some() {
                    "tasks"
                } else {
                    "chain"
                },
            )
            .unwrap_err(),
            None => parse_item(&args, "").unwrap_err(),
        };
        assert!(err.starts_with(key), "{err}");
    }
    let err = parse_item(
        &with_contract(json!({"task": "t", "difficulty": "hard"})),
        "tasks[1]",
    )
    .unwrap_err();
    assert!(
        err.contains("tasks[1].difficulty") && err.contains("`plan.difficulty`"),
        "{err}"
    );
    let err = parse_item(
        &with_contract(json!({"task": "t", "plan": {"assessment": crate::agent::difficulty::test_assessment(&[]), "steps": []}})),
        "tasks[1]",
    )
    .unwrap_err();
    assert!(err.starts_with("`tasks[1].plan.steps`"), "{err}");
    let err = parse_item(
        &with_contract(json!({"task": "t", "plan": {"assessment": crate::agent::difficulty::test_assessment(&[]), "steps": [{"do": "a", "how": "h", "verify": "v", "goal": 1}], "estimated_calls": {"min": 0}}})),
        "",
    )
    .unwrap_err();
    assert!(
        err.contains("`plan.estimated_calls.min` must be a positive integer"),
        "{err}"
    );
}

/// The schema asks exactly what the parser requires, and a missing answer
/// is refused by name in the tool call itself.
#[tokio::test]
async fn the_assessment_is_required_question_by_question() {
    use crate::agent::difficulty::{active_rubric, test_assessment};
    let params = AgentTool::default().spec().parameters;
    let schema = &params["properties"]["plan"]["properties"]["assessment"];
    let rubric = active_rubric();
    let mut want: Vec<&str> = rubric.questions.iter().map(|q| q.id.as_str()).collect();
    want.extend(["files_changed", "reason"]);
    assert_eq!(schema["required"], json!(want));
    assert_eq!(
        schema["properties"].as_object().unwrap().len(),
        rubric.questions.len() + 2
    );
    let tool = AgentTool::with_parts(
        AgentRegistry::new(&crate::config::AgentConfig::default()),
        ChildLaunchSpec::default(),
        ChildProgram {
            program: PathBuf::from("true"),
            leading_args: Vec::new(),
        },
    );
    let ctx = ToolContext {
        cwd: std::env::temp_dir(),
    };
    let mut assessment = test_assessment(&[]);
    assessment.as_object_mut().unwrap().remove("deploy");
    let args = with_contract(json!({"task": "t", "plan": {"assessment": assessment,
        "steps": [{"do": "a", "how": "h", "verify": "v"}]}}));
    match tool.execute(args, &ctx).await {
        Err(ToolError::InvalidArgs(e)) => {
            assert!(e.contains("`plan.assessment.deploy`"), "{e}")
        }
        _ => panic!("dispatched without an answer"),
    }
}

/// One goal per dispatch: `goals` caps at 1, a step's `goal` is
/// optional (defaults to 1), and a 1-goal contract whose steps name no
/// goal parses.
#[test]
fn contract_takes_exactly_one_goal_and_an_optional_step_goal() {
    let params = AgentTool::default().spec().parameters;
    let props = &params["properties"];
    assert_eq!(props["goals"]["maxItems"], json!(1));
    let step = &props["plan"]["properties"]["steps"]["items"];
    assert_eq!(step["required"], json!(["do", "how", "verify"]));
    assert_eq!(step["properties"]["goal"]["maximum"], json!(1));

    let it = parse_item(
        &with_contract(json!({
            "task": "t",
            "plan": {"assessment": crate::agent::difficulty::test_assessment(&[]), "steps": [{"do": "a", "how": "h", "verify": "v"}, {"do": "b", "how": "h", "verify": "v", "goal": 1}]}
        })),
        "",
    )
    .unwrap();
    assert_eq!(
        it.plan.steps.iter().map(|s| s.goal).collect::<Vec<_>>(),
        vec![1, 1]
    );
}

/// Over-limit contracts are refused by the tool before anything spawns,
/// with the split hint.
#[tokio::test]
async fn the_tool_refuses_over_limit_contracts() {
    let tool = AgentTool::with_parts(
        AgentRegistry::new(&crate::config::AgentConfig::default()),
        ChildLaunchSpec::default(),
        ChildProgram {
            program: PathBuf::from("true"),
            leading_args: Vec::new(),
        },
    );
    let ctx = ToolContext {
        cwd: std::env::temp_dir(),
    };
    let goals = |n: usize| {
        json!((0..n)
            .map(|i| json!({"goal": format!("g{i}"), "acceptance": "a"}))
            .collect::<Vec<_>>())
    };
    let steps = |n: usize, g: usize| json!({"assessment": crate::agent::difficulty::test_assessment(&[]), "steps": (0..n).map(|i| json!({"do": format!("s{i}"), "how": "h", "verify": "v", "goal": g})).collect::<Vec<_>>()});
    for (args, want) in [
        (
            json!({"task": "t", "goals": goals(0), "plan": steps(1, 1)}),
            "goals",
        ),
        (
            json!({"task": "t", "goals": goals(2), "plan": steps(1, 1)}),
            "goals",
        ),
        (
            json!({"task": "t", "goals": goals(3), "plan": steps(1, 1)}),
            "goals",
        ),
        (
            json!({"task": "t", "goals": goals(1), "plan": steps(13, 1)}),
            "plan.steps",
        ),
        (
            json!({"tasks": [{"task": "t", "goals": goals(1), "plan": steps(2, 2)}]}),
            "tasks[0].plan.steps[0].goal",
        ),
        (
            json!({"chain": [{"task": "t", "goals": goals(1), "plan": steps(13, 1)}]}),
            "chain[0].plan.steps",
        ),
    ] {
        match tool.execute(args.clone(), &ctx).await {
            Err(ToolError::InvalidArgs(e)) => assert!(e.contains(want), "{args}: {e}"),
            other => panic!("{args}: expected refusal, got {other:?}"),
        }
    }
    match tool
        .execute(
            json!({"task": "t", "goals": goals(1), "plan": steps(13, 1)}),
            &ctx,
        )
        .await
    {
        Err(ToolError::InvalidArgs(e)) => {
            assert!(e.contains("chain") && e.contains("parallel"), "{e}")
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn parse_item_rejects_non_string_optional_fields() {
    let err = parse_item(&with_contract(json!({"task": "t", "agent": 1})), "tasks[0]").unwrap_err();
    assert_eq!(err, "`tasks[0].agent` must be a string");
    let err = parse_item(&with_contract(json!({"task": "t", "role": 1})), "tasks[0]").unwrap_err();
    assert_eq!(err, "`tasks[0].role` must be a string");
    let err = parse_item(&with_contract(json!({"task": "t", "model": 1})), "tasks[0]").unwrap_err();
    assert_eq!(err, "`tasks[0].model` must be a string");
    let err = parse_item(
        &with_contract(json!({"task": "t", "description": 1})),
        "tasks[0]",
    )
    .unwrap_err();
    assert_eq!(err, "`tasks[0].description` must be a string");
    let err = parse_item(
        &with_contract(json!({"task": "t", "tools": "read"})),
        "tasks[0]",
    )
    .unwrap_err();
    assert_eq!(err, "`tasks[0].tools` must be an array of strings");
    let err = parse_item(
        &with_contract(json!({"task": "t", "tools": [1]})),
        "tasks[0]",
    )
    .unwrap_err();
    assert_eq!(err, "`tasks[0].tools` must be an array of strings");
    let err = parse_item(
        &with_contract(json!({"task": "t", "tools": []})),
        "tasks[0]",
    )
    .unwrap_err();
    assert_eq!(
        err,
        "`tasks[0].tools` must list at least one tool; omit it to allow all tools"
    );
    // single-mode: no prefix.
    let err = parse_item(&with_contract(json!({"task": "t", "agent": 1})), "").unwrap_err();
    assert_eq!(err, "`agent` must be a string");
}

#[test]
fn single_mode_call_with_only_task_has_no_agent() {
    let item = parse_item(&with_contract(json!({"task": "do it"})), "").unwrap();
    assert_eq!(item.agent, None);
    assert_eq!(item.task, "do it");
}

#[test]
fn resolve_agent_config_none_is_general_purpose() {
    let dir = std::env::temp_dir();
    let cfg = resolve_agent_config(None, AgentScope::Project, &dir).unwrap();
    assert_eq!(cfg.name, crate::agent::agents::GENERAL_PURPOSE_NAME);
}

#[test]
fn resolve_agent_config_unknown_name_is_soft_error() {
    let dir = std::env::temp_dir();
    let out = resolve_agent_config(
        Some("__definitely_not_an_agent__"),
        AgentScope::Project,
        &dir,
    )
    .unwrap_err();
    assert!(out.is_error);
    assert!(out.content.contains("Unknown agent"));
}

#[cfg(unix)]
#[test]
fn apply_inline_overrides_role_appends_on_builtin_replaces_on_named() {
    let builtin = AgentConfig::general_purpose();
    let out = apply_inline_overrides(builtin.clone(), true, Some("extra role"), None, None);
    assert!(out.system_prompt.starts_with(&builtin.system_prompt));
    assert!(out.system_prompt.ends_with("extra role"));
    assert!(out.system_prompt.contains("\n\nextra role"));

    let named = agent_fixture();
    let out = apply_inline_overrides(named, false, Some("new role"), None, None);
    assert_eq!(out.system_prompt, "new role");
}

#[cfg(unix)]
#[test]
fn apply_inline_overrides_tools_and_model_always_replace() {
    let named = agent_fixture();
    let out = apply_inline_overrides(
        named,
        false,
        None,
        Some(vec!["bash".into()]),
        Some("some-model"),
    );
    assert_eq!(out.tools, Some(vec!["bash".to_string()]));
    assert_eq!(out.model.as_deref(), Some("some-model"));
}

#[cfg(unix)]
#[test]
fn apply_inline_overrides_absent_fields_untouched() {
    let named = agent_fixture();
    let out = apply_inline_overrides(named.clone(), false, None, None, None);
    assert_eq!(out.system_prompt, named.system_prompt);
    assert_eq!(out.tools, named.tools);
    assert_eq!(out.model, named.model);
}

#[test]
fn validate_tools_canonicalizes_and_dedupes() {
    let out = validate_tools(&["read".into(), "GREP".into(), "Bash_tool".into()]).unwrap();
    assert_eq!(
        out,
        vec!["read".to_string(), "grep".to_string(), "bash".to_string()]
    );
}

#[test]
fn dispatch_tools_refuse_explicit_step_done() {
    for name in ["step_done", " STEP_DONE "] {
        let args = with_contract(json!({"task": "t", "tools": ["read", name]}));
        let item = parse_item(&args, "").unwrap();
        let err = validate_tools_with(item.tools.as_deref().unwrap(), &[]).unwrap_err();
        assert!(err.contains("added automatically; omit it"), "{err}");
    }
}

#[test]
fn validate_tools_rejects_unknown_and_lists_allowed() {
    let err = validate_tools(&["read".into(), "nope".into()]).unwrap_err();
    assert!(err.contains("nope"), "{err}");
    assert!(!err.contains("\"agent\""), "{err}");
    // "agent" tool must not appear in the allowed list.
    let allowed_part = err.split("Allowed tools: ").nth(1).unwrap();
    assert!(!allowed_part.split(", ").any(|n| n == "agent"), "{err}");
}

#[test]
fn validate_tools_denies_agent_and_subagent() {
    assert!(validate_tools(&["agent".into()]).is_err());
    assert!(validate_tools(&["subagent".into()]).is_err());
    assert!(validate_tools(&["AGENT".into()]).is_err());
}

#[test]
fn validate_tools_denies_mangled_agent_names() {
    assert!(validate_tools(&["agent_tool".into()]).is_err());
    assert!(validate_tools(&["AGENT_TOOL".into()]).is_err());
    assert!(validate_tools(&["Agent_Tool".into()]).is_err());
}

fn mcp_names() -> Vec<String> {
    vec![
        "mcp__demo__echo".to_string(),
        "mcp__demo__other".to_string(),
    ]
}

#[test]
fn validate_tools_accepts_an_mcp_name_the_channel_serves() {
    let out = validate_tools_with(
        &[
            "read".into(),
            "MCP__Demo__Echo".into(),
            "mcp__demo__echo".into(),
        ],
        &mcp_names(),
    )
    .unwrap();
    // Lowercase, deduplicated, in input order, beside the built-ins.
    assert_eq!(out, vec!["read".to_string(), "mcp__demo__echo".to_string()]);
}

#[test]
fn validate_tools_rejects_an_unknown_mcp_name_and_lists_the_available_ones() {
    let err = validate_tools_with(&["mcp__demo__nope".into()], &mcp_names()).unwrap_err();
    assert!(err.contains("mcp__demo__nope"), "{err}");
    assert!(
        err.contains("mcp__demo__echo") && err.contains("mcp__demo__other"),
        "{err}"
    );
    // A name that merely looks like another tool's is not accepted by
    // prefix or by `_tool` stripping.
    assert!(validate_tools_with(&["mcp__demo__echo_tool".into()], &mcp_names()).is_err());
}

#[test]
fn validate_tools_says_so_when_no_mcp_tool_exists_at_all() {
    let err = validate_tools_with(&["mcp__demo__echo".into()], &[]).unwrap_err();
    assert!(err.contains("No MCP tools are available"), "{err}");
}

#[test]
fn validate_tools_still_denies_agent_next_to_mcp_names() {
    let err = validate_tools_with(
        &[
            "mcp__demo__echo".into(),
            "agent".into(),
            "mcp__demo__nope".into(),
        ],
        &mcp_names(),
    )
    .unwrap_err();
    // Both complaints survive, and neither hides the other.
    assert!(err.contains("unknown or denied tool(s): agent"), "{err}");
    assert!(
        err.contains("unknown MCP tool(s): mcp__demo__nope"),
        "{err}"
    );
}

#[test]
fn validate_tools_lists_mcp_names_among_the_allowed_for_a_typo() {
    let err = validate_tools_with(&["raed".into()], &mcp_names()).unwrap_err();
    let allowed = err.split("Allowed tools: ").nth(1).unwrap();
    assert!(allowed.contains("mcp__demo__echo"), "{err}");
    assert!(!allowed.split(", ").any(|n| n == "agent"), "{err}");
}

#[test]
fn validate_model_parent_model_always_ok() {
    assert!(validate_legacy_model(
        "some-weird-model",
        Some("some-weird-model"),
        Some("anthropic")
    )
    .is_ok());
}

#[test]
fn validate_model_known_model_same_vendor_ok_other_vendor_errors() {
    assert!(validate_legacy_model("claude-opus-4-7", Some("other"), Some("anthropic")).is_ok());
    let err =
        validate_legacy_model("claude-opus-4-7", Some("other"), Some("deepseek")).unwrap_err();
    assert!(err.contains("anthropic"), "{err}");
    assert!(err.contains("deepseek"), "{err}");
}

#[test]
fn validate_model_unknown_id_lists_vendor_models() {
    let err =
        validate_legacy_model("no-such-model-xyz", Some("other"), Some("anthropic")).unwrap_err();
    assert!(err.contains("anthropic"), "{err}");
}

#[test]
fn validate_model_no_or_fallback_vendor_accepts_any_known_model() {
    assert!(validate_legacy_model("claude-opus-4-7", Some("other"), None).is_ok());
    assert!(validate_legacy_model("claude-opus-4-7", Some("other"), Some("fallback")).is_ok());
}

#[tokio::test]
async fn parallel_rejects_over_cap() {
    let dir = std::env::temp_dir().join(format!("nanopi-sa-cap-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let tool = AgentTool::new();
    let ctx = ToolContext { cwd: dir.clone() };
    let tasks: Vec<Value> = (0..MAX_TASKS + 1)
        .map(|_| json!({"agent": "x", "task": "y"}))
        .collect();
    let err = tool
        .execute(with_contract(json!({"tasks": tasks})), &ctx)
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::InvalidArgs(_)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn format_parallel_aggregates_and_flags_errors() {
    let results = vec![
        ("scout".to_string(), ok_output("found it")),
        (
            "lint".to_string(),
            soft_error("Unknown agent \"lint\".".to_string()),
        ),
    ];
    let out = format_parallel(&results);
    assert!(out.is_error, "any failing task marks the batch errored");
    assert!(out.content.contains("Parallel: 1/2 succeeded"));
    assert!(out.content.contains("### [scout] ok"));
    assert!(out.content.contains("### [lint] error"));
    assert!(out.content.contains("found it"));
    let meta = out.metadata.unwrap();
    assert_eq!(meta["mode"], "parallel");
    assert_eq!(meta["tasks"].as_array().unwrap().len(), 2);

    // all ok -> not an error
    let out = format_parallel(&[("a".into(), ok_output("x"))]);
    assert!(!out.is_error);
}

#[test]
fn format_chain_reports_failed_step_and_success() {
    // Failure at step 2 (index 1).
    let steps = vec![
        ("a".to_string(), ok_output("one")),
        ("b".to_string(), soft_error("boom".to_string())),
    ];
    let out = format_chain(&steps, Some(1));
    assert!(out.is_error);
    assert!(out.content.contains("Chain stopped at step 2 (b): boom"));
    assert!(out.content.contains("### Step 1 [a] ok"));

    // Full success: final content is the last step's output.
    let steps = vec![
        ("a".to_string(), ok_output("one")),
        ("b".to_string(), ok_output("two")),
    ];
    let out = format_chain(&steps, None);
    assert!(!out.is_error);
    assert!(out.content.starts_with("two"));
    let meta = out.metadata.unwrap();
    assert_eq!(meta["steps"][1]["step"], 2);
}

#[tokio::test]
async fn parallel_item_unknown_agent_is_soft_error() {
    let dir = std::env::temp_dir().join(format!("nanopi-sa-par-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = run_parallel(
        &AgentTool::new().launcher(),
        vec![AgentItem {
            agent: Some("__definitely_not_an_agent__".into()),
            task: "x".into(),
            cwd: None,
            role: None,
            tools: None,
            model: None,
            description: None,
            isolation: None,
            name: None,
            scope: Vec::new(),
            supersedes: None,
            plan: test_plan(),
        }],
        AgentScope::Project,
        &dir,
    )
    .await;
    assert!(out.is_error);
    assert!(out.content.contains("Unknown agent"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn chain_stops_at_unknown_agent() {
    let dir = std::env::temp_dir().join(format!("nanopi-sa-chn-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = run_chain(
        &AgentTool::new().launcher(),
        vec![AgentItem {
            agent: Some("__definitely_not_an_agent__".into()),
            task: "x".into(),
            cwd: None,
            role: None,
            tools: None,
            model: None,
            description: None,
            isolation: None,
            name: None,
            scope: Vec::new(),
            supersedes: None,
            plan: test_plan(),
        }],
        AgentScope::Project,
        &dir,
    )
    .await;
    assert!(out.is_error);
    assert!(out.content.contains("Chain stopped at step 1"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unknown_agent_is_a_soft_error_listing_availability() {
    // A cwd with no project agents; scope=user may still pick up the
    // real user dir, so just assert the shape when the agent is
    // absent by using a name that cannot exist.
    let dir = std::env::temp_dir().join(format!("nanopi-sa-test-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let tool = AgentTool::new();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = tool
        .execute(
            with_contract(json!({"agent": "__definitely_not_an_agent__", "task": "x", "agent_scope": "project"})),
            &ctx,
        )
        .await
        .unwrap();
    assert!(out.is_error);
    assert!(out.content.contains("Unknown agent"));
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Task 1: failure isolation (unix) ──

#[cfg(unix)]
fn sh(script: &str) -> Command {
    let mut c = Command::new("sh");
    c.arg("-c").arg(script);
    c
}

#[cfg(unix)]
fn pid_dead(pid: i32) -> bool {
    // Zombies count as dead (container PID 1 may not reap).
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(s) => s
            .rsplit(')')
            .next()
            .map(|r| r.trim_start().starts_with('Z'))
            .unwrap_or(false),
    }
}

#[cfg(unix)]
fn status_of(out: &ToolOutput) -> String {
    out.metadata.as_ref().unwrap()["status"]
        .as_str()
        .unwrap()
        .to_string()
}

#[cfg(unix)]
#[tokio::test]
async fn failure_nonzero_exit_is_in_band() {
    let out = spawn_and_collect(sh("echo boom >&2; exit 3"), Duration::from_secs(10)).await;
    assert!(out.is_error);
    assert_eq!(status_of(&out), "failed");
    assert!(out.content.contains("exit code 3"), "{}", out.content);
    assert!(out.content.contains("boom"), "{}", out.content);
}

#[cfg(unix)]
#[tokio::test]
async fn failure_signal_names_sigkill() {
    let out = spawn_and_collect(sh("kill -9 $$"), Duration::from_secs(10)).await;
    assert!(out.is_error);
    assert_eq!(status_of(&out), "failed");
    assert!(
        out.content.contains("SIGKILL") && out.content.contains("signal 9"),
        "{}",
        out.content
    );
}

#[cfg(unix)]
#[tokio::test]
async fn failure_garbage_stdout_is_unparseable() {
    let out = spawn_and_collect(sh("echo not json"), Duration::from_secs(10)).await;
    assert!(out.is_error);
    assert_eq!(status_of(&out), "failed");
    assert!(
        out.content.contains("unparseable output"),
        "{}",
        out.content
    );
}

#[cfg(unix)]
#[tokio::test]
async fn failure_timeout_kills_group() {
    let dir = std::env::temp_dir().join(format!("nanopi-sa-to-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("pid");
    let script = format!("sleep 30 & echo $! > {}; wait", f.display());
    let out = spawn_and_collect(sh(&script), Duration::from_secs(1)).await;
    assert!(out.is_error);
    assert_eq!(status_of(&out), "failed");
    assert!(out.content.contains("timed out"), "{}", out.content);
    let pid: i32 = std::fs::read_to_string(&f).unwrap().trim().parse().unwrap();
    let mut dead = false;
    for _ in 0..50 {
        if pid_dead(pid) {
            dead = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(dead, "grandchild {pid} survived timeout");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn failure_spawn_error_is_in_band() {
    let out = spawn_and_collect(
        Command::new("/definitely/not/a/program-xyz"),
        Duration::from_secs(5),
    )
    .await;
    assert!(out.is_error);
    assert_eq!(status_of(&out), "failed");
    assert!(out.content.contains("failed to spawn"), "{}", out.content);
}

#[cfg(unix)]
#[tokio::test]
async fn failure_stderr_tail_is_capped() {
    // ~200 KiB of stderr, then a distinctive last line.
    let script = "i=0; while [ $i -lt 2000 ]; do printf '%0100d\\n' 0 >&2; i=$((i+1)); done; echo LAST-LINE >&2; exit 1";
    let out = spawn_and_collect(sh(script), Duration::from_secs(20)).await;
    let tail = out.metadata.as_ref().unwrap()["stderr_tail"]
        .as_str()
        .unwrap();
    assert!(tail.len() <= STDERR_TAIL, "tail {} bytes", tail.len());
    assert!(tail.ends_with("LAST-LINE"), "keeps the tail");
}

#[cfg(unix)]
#[tokio::test]
async fn failure_envelope_statuses_map() {
    let ok = r#"{"session_id":"s","model":"m","finish_reason":"stop","duration_ms":1,"usage":{},"messages":[{"role":"assistant","content":"hi"}],"status":"limit_reached","limit":"max_turns"}"#;
    let out = spawn_and_collect(sh(&format!("echo '{ok}'")), Duration::from_secs(5)).await;
    assert!(!out.is_error);
    assert_eq!(status_of(&out), "limit_reached");
    assert!(out.content.contains("max_turns"));
    let bad = r#"{"session_id":"s","model":"m","finish_reason":"error","duration_ms":1,"usage":{},"messages":[],"status":"failed","error":"provider down"}"#;
    let out = spawn_and_collect(sh(&format!("echo '{bad}'")), Duration::from_secs(5)).await;
    assert!(out.is_error);
    assert_eq!(status_of(&out), "failed");
    assert!(out.content.contains("provider down"));
}

/// CR-02 regression: a real JSON-mode child prints its failed
/// envelope and exits 1; the parent must surface the envelope's
/// error text rather than a bare "exit code 1".
#[tokio::test]
async fn failed_envelope_with_exit_1_surfaces_error() {
    let bad = r#"{"session_id":"s","model":"m","finish_reason":"error","duration_ms":1,"usage":{},"messages":[],"status":"failed","error":"provider down: 503","agent_id":"a1","report_path":"/tmp/x/report.md"}"#;
    let out = spawn_and_collect(sh(&format!("echo '{bad}'; exit 1")), Duration::from_secs(5)).await;
    assert!(out.is_error);
    assert_eq!(status_of(&out), "failed");
    assert!(
        out.content.contains("provider down: 503"),
        "{}",
        out.content
    );
    let m = out.metadata.as_ref().unwrap();
    assert_eq!(m["agent_id"], "a1");
    assert_eq!(m["report_path"], "/tmp/x/report.md");
    // Non-envelope stdout with exit 1 still maps to the exit code.
    let out = spawn_and_collect(sh("echo garbage; exit 1"), Duration::from_secs(5)).await;
    assert!(out.is_error);
    assert!(out.content.contains("exit code 1"), "{}", out.content);
}

/// WR-03: the group sweep runs before the leader is reaped, and still
/// kills a detached grandchild after a normal exit.
#[cfg(unix)]
#[tokio::test]
async fn normal_exit_sweeps_grandchild_before_reap() {
    let dir = std::env::temp_dir().join(format!("nanopi-sa-sw-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("pid");
    let ok = r#"{"session_id":"s","model":"m","finish_reason":"stop","duration_ms":1,"usage":{},"messages":[{"role":"assistant","content":"hi"}],"status":"completed"}"#;
    let script = format!(
        "sleep 300 </dev/null >/dev/null 2>&1 & echo $! > {}; echo '{ok}'",
        f.display()
    );
    let out = spawn_and_collect(sh(&script), Duration::from_secs(10)).await;
    assert!(!out.is_error, "{}", out.content);
    let pid: i32 = std::fs::read_to_string(&f).unwrap().trim().parse().unwrap();
    let mut dead = false;
    for _ in 0..50 {
        if pid_dead(pid) {
            dead = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(dead, "grandchild {pid} survived the post-exit sweep");
    let _ = std::fs::remove_dir_all(&dir);
}

/// WR-04: a grandchild that inherited stdout must not turn a
/// finished child into a timeout; the buffered envelope is used.
#[cfg(unix)]
#[tokio::test]
async fn grandchild_holding_stdout_does_not_cause_timeout() {
    let ok = r#"{"session_id":"s","model":"m","finish_reason":"stop","duration_ms":1,"usage":{},"messages":[{"role":"assistant","content":"hi"}],"status":"completed"}"#;
    let script = format!("echo '{ok}'; sleep 300 &");
    let started = std::time::Instant::now();
    let out = spawn_and_collect(sh(&script), Duration::from_secs(60)).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(status_of(&out), "completed");
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn kill_on_cancel_kills_backgrounded_grandchild() {
    let dir = std::env::temp_dir().join(format!("nanopi-sa-kc-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("pid");
    let script = format!("sleep 300 & echo $! > {}; wait", f.display());
    let handle = tokio::spawn(spawn_and_collect(sh(&script), Duration::from_secs(600)));
    let mut pid = None;
    for _ in 0..100 {
        if let Ok(s) = std::fs::read_to_string(&f) {
            if let Ok(p) = s.trim().parse::<i32>() {
                pid = Some(p);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pid = pid.expect("pidfile appeared");
    assert!(!pid_dead(pid));
    handle.abort();
    let _ = handle.await;
    let mut dead = false;
    for _ in 0..50 {
        if pid_dead(pid) {
            dead = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(dead, "grandchild {pid} survived cancel");
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Task 2: registry, agent dir, brief, argv/env ──

fn endpoint_fixture(model: &str) -> ResolvedEndpoint {
    ResolvedEndpoint {
        model: model.into(),
        base_url: "U".into(),
        api_kind: Some("openai".into()),
        api_key: "sk-SECRET-123".into(),
        account_id: "fixture".into(),
        provider: Some("deepseek".into()),
        inline_think_tags: None,
        legacy_inline_key: false,
    }
}

#[test]
fn effective_token_budget_none_is_unlimited() {
    assert_eq!(effective_token_budget(None, None), None);
    assert_eq!(effective_token_budget(None, Some(500)), Some(500));
    assert_eq!(effective_token_budget(Some(1000), None), Some(1000));
    assert_eq!(effective_token_budget(Some(1000), Some(500)), Some(500));
    assert_eq!(effective_token_budget(Some(300), Some(500)), Some(300));
}

#[test]
fn build_child_args_contract() {
    let dir = Path::new("/tmp/agents/run/a1");
    let a = build_child_args(
        &ChildLimits::default(),
        dir,
        &["a".into(), "b".into()],
        Some(&endpoint_fixture("M")),
    );
    let j = a.join(" ");
    assert!(j.starts_with("-p --output json --brief /tmp/agents/run/a1/brief.md --session-file /tmp/agents/run/a1/transcript.jsonl --max-turns 200"), "{j}");
    assert!(!j.contains("--token-budget"), "unlimited by default: {j}");
    let capped = ChildLimits {
        token_budget: Some(1234),
        ..ChildLimits::default()
    };
    let j2 = build_child_args(&capped, dir, &[], None).join(" ");
    assert!(j2.contains("--max-turns 200 --token-budget 1234"), "{j2}");
    for want in [
        "--model M",
        "--base-url U",
        "--api-kind openai",
        "--provider deepseek",
        "--account fixture",
        "--tools a,b",
        "--distrust",
    ] {
        assert!(j.contains(want), "missing {want}: {j}");
    }
    assert!(!a.iter().any(|x| x == "--no-session"));
    // agent model overrides the inherited one
    let a = build_child_args(
        &ChildLimits::default(),
        dir,
        &[],
        Some(&endpoint_fixture("X")),
    );
    assert!(a.join(" ").contains("--model X"));
    assert!(!a.iter().any(|x| x == "--tools"));
}

/// T-04-06: control tool names are stripped from `--tools` even if
/// they somehow end up in the `tools` slice (e.g. a bypassed
/// `validate_tools`), since a child must never obtain them.
#[test]
fn build_child_args_strips_control_tools() {
    let dir = Path::new("/tmp/agents/run/a1");
    let a = build_child_args(
        &ChildLimits::default(),
        dir,
        &[
            "read".into(),
            "send_message".into(),
            "stop_agent".into(),
            "list_agents".into(),
        ],
        None,
    );
    let j = a.join(" ");
    assert!(j.contains("--tools read"), "{j}");
    for denied in ["send_message", "stop_agent", "list_agents"] {
        assert!(!j.contains(denied), "control tool leaked: {denied} in {j}");
    }
}

#[test]
fn no_key_in_argv() {
    let a = build_child_args(
        &ChildLimits::default(),
        Path::new("/d"),
        &[],
        Some(&endpoint_fixture("M")),
    );
    assert!(
        !a.iter().any(|x| x.contains("SECRET")),
        "api key must not contain argv: {a:?}"
    );
}

/// The worker reads the HTTP status / cause from the adapter-owned prefix
/// of the child's error, never from its body, and a failed child's text
/// is scrubbed of URLs and tokens before the parent shows it.
#[test]
fn failure_diag_comes_from_the_error_prefix_only() {
    let out = |msg: &str| failed_output(msg, "");
    assert_eq!(
        failure_diag(&out("provider error: HTTP 503: x")).status,
        Some(503)
    );
    assert_eq!(
        failure_diag(&out(
            "provider error: provider transport failed: tls handshake"
        ))
        .cause,
        Some(crate::provider::Cause::Tls)
    );
    assert!(failure_diag(&out("exit code 1: connection refused")).is_empty());
    assert!(failure_diag(&ToolOutput {
        content: String::new(),
        is_error: true,
        metadata: None,
        images: vec![]
    })
    .is_empty());
    let scrubbed =
        crate::provider::scrub_error_text("Agent failed: see https://u:p@h.example/x?k=1 now");
    assert!(
        !scrubbed.contains("h.example") && !scrubbed.contains("u:p"),
        "{scrubbed}"
    );
}

/// Integration regression: the real health block, with a `last:`
/// diagnostic, must still yield the cooldown the worker waits out.
#[test]
fn health_block_with_a_last_diagnostic_still_yields_the_retry_hint() {
    let home = tempfile::tempdir().unwrap();
    crate::provider::health::observe_detail(
        home.path(),
        "alpha",
        "gpt-5.4",
        crate::provider::health::now(),
        Some(crate::provider::ErrorKind::Network),
        crate::provider::Diagnostic::from_error(
            "provider transport failed: send timeout: no response headers after 60s",
        ),
    )
    .unwrap();
    let block = crate::provider::health::snapshot(home.path())
        .block("alpha", "gpt-5.4")
        .unwrap();
    assert!(
        block.contains(
            "recorded failure: no response headers before the timeout (raw error text omitted)"
        ),
        "{block}"
    );
    let secs = retry_in_secs(&block).expect("retry hint must still parse");
    assert!((1..=30).contains(&secs), "{secs}");
}

/// B3: every `describe()` shape the health cache emits (account and model
/// scope, with and without a recorded failure) must still yield the
/// `(retry in Ns)` hint the worker waits on. Real cache output, not a
/// hand-written string, and no sleeping.
#[test]
fn b3_every_health_describe_shape_round_trips_through_retry_in_secs() {
    use crate::provider::{health, Diagnostic, ErrorKind};
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let at = health::now();
    health::observe(h, "alpha", "gpt-5.4", at, Some(ErrorKind::RateLimit)).unwrap();
    health::observe_detail(
        h,
        "alpha",
        "org/m2",
        at,
        Some(ErrorKind::Server),
        Diagnostic::from_error("HTTP 503: upstream (edge) down"),
    )
    .unwrap();
    health::observe_detail(
        h,
        "beta",
        "x/y",
        at,
        Some(ErrorKind::Billing),
        Diagnostic::from_error("HTTP 402 payment"),
    )
    .unwrap();
    let snap = health::snapshot(h);
    for (acct, model) in [("alpha", "gpt-5.4"), ("alpha", "org/m2"), ("beta", "x/y")] {
        let block = snap
            .block(acct, model)
            .unwrap_or_else(|| panic!("no block for {acct}/{model}"));
        assert!(
            block.ends_with("s)") && block.contains("(retry in "),
            "{block}"
        );
        let secs = retry_in_secs(&block).unwrap_or_else(|| panic!("unparseable: {block}"));
        assert!((1..=3600).contains(&secs), "{block}");
        let bare = health::without_recorded_failure(&block);
        assert_eq!(retry_in_secs(&bare), Some(secs), "{block}");
    }
}

#[test]
fn build_child_env_sets_ids_and_key() {
    let e = build_child_env(Some(&endpoint_fixture("M")), "a7");
    let get = |k: &str| e.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    assert_eq!(get("NANOPI_AGENT_ID").as_deref(), Some("a7"));
    assert_eq!(
        get("NANOPI_PARENT_PID"),
        Some(std::process::id().to_string())
    );
    assert_eq!(get("OPENAI_API_KEY").as_deref(), Some("sk-SECRET-123"));
}

#[cfg(unix)]
const OK_ENV: &str = r#"{"session_id":"s","model":"m","finish_reason":"stop","duration_ms":1,"usage":{},"messages":[{"role":"assistant","content":"DONE"}],"status":"completed"}"#;

#[cfg(unix)]
fn agent_fixture() -> AgentConfig {
    AgentConfig {
        name: "scout".into(),
        description: "d".into(),
        tools: Some(vec!["read".into(), "grep".into()]),
        model: None,
        system_prompt: "You are a scout.".into(),
        source: AgentSource::User,
        file_path: PathBuf::from("/nonexistent/scout.md"),
    }
}

/// `sh -c script` as the child; argv after the script becomes $0.., so
/// `$4` is the brief path.
#[cfg(unix)]
fn launcher(script: &str, max_live: usize, max_conc: usize) -> Launcher {
    let cfg = crate::config::AgentConfig {
        max_live,
        max_concurrency: max_conc,
        ..crate::config::AgentConfig::default()
    };
    AgentTool::with_parts(
        AgentRegistry::new(&cfg),
        ChildLaunchSpec {
            parent: Some(endpoint_fixture("M")),
            ..Default::default()
        },
        ChildProgram {
            program: "sh".into(),
            leading_args: vec!["-c".into(), script.into()],
        },
    )
    .launcher()
}

#[cfg(unix)]
fn guarded_launcher(script: &str) -> (tempfile::TempDir, Launcher) {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("accounts.toml"),
        r#"
[accounts.alpha]
base_url = 'http://127.0.0.1:11/v1'
key = 'm4-fake-key-alpha'
max_concurrency = 1
[accounts.beta]
base_url = 'http://127.0.0.1:12/v1'
key = 'm4-fake-key-beta'
"#,
    )
    .unwrap();
    let cfg = toml::from_str(r#"
[orchestrator]
model = 'alpha/gpt-5.4'
[workers]
default = 'alpha/gpt-5.4'
pool = ['alpha/gpt-5.4', 'alpha/gpt-5.4-mini', 'beta/org/fallback', 'beta/org/third', 'beta/claude-opus-4-7']
fallback = ['beta/org/fallback', 'beta/org/third']
"#).unwrap();
    let store = crate::account::AccountStore::load_in(home.path()).unwrap();
    let parent = store
        .resolve_profile("default", &cfg, |_| None, Default::default())
        .unwrap();
    let mut l = launcher(script, 8, 4);
    // The fixture scripts read argv by position (`${10}` budget,
    // `${12}` model, `${14}` base url), which assumes
    // `--token-budget` is present; the default is unlimited (no flag).
    l.spec.limits.token_budget = Some(10_000_000);
    l.spec.configure(home.path(), store, &cfg, parent);
    tools_known(&mut l);
    (home, l)
}

/// Fixture models (`org/fallback`, …) have no catalogue metadata; mark
/// them tool-capable so the pool baseline (design §4) admits them.
fn tools_known(l: &mut Launcher) {
    let mut r = (**l.spec.routing.as_ref().unwrap()).clone();
    for m in &mut r.models {
        m.tags.tools = Some(true);
    }
    l.spec.routing = Some(Arc::new(r));
}

#[cfg(unix)]
#[tokio::test]
async fn profile_preferences_route_only_eligible_workers_and_fail_over() {
    use crate::config::WorkPreference;
    // Own stats.db: the shared NANOPI_HOME holds earlier tests' outcomes.
    let _stats_home = crate::TempNanopiHome::new();
    let (home, mut l) = guarded_launcher(&fake_provider("server", ""));
    let store = crate::account::AccountStore::load_in(home.path()).unwrap();
    let parent = l.spec.parent.clone().unwrap();
    let mut cfg: crate::config::Config = toml::from_str(
        r#"
[orchestrator]
model = 'alpha/gpt-5.4'
preference = 'fast'
[orchestrator.routing.economy]
weights = [0.6, 0.0, 0.4, 0.0, 0.0]
[workers]
pool = ['alpha/gpt-5.4', 'beta/org/fallback', 'alpha/gpt-5.4-mini']
[workers.tiers]
'beta/org/fallback' = 'frontier'
'alpha/gpt-5.4' = 'mid'
"#,
    )
    .unwrap();
    let configure = |l: &mut Launcher, cfg: &crate::config::Config| {
        l.spec
            .configure(home.path(), store.clone(), cfg, parent.clone());
        tools_known(l);
    };
    configure(&mut l, &cfg);
    let routing = l.spec.routing.as_ref().unwrap();
    let record = |id, ms| {
        crate::provider::latency::record(home.path(), id, None, Duration::from_millis(ms)).unwrap()
    };
    record("beta/org/fallback", 50);
    record("alpha/gpt-5.4", 7);
    record("alpha/gpt-5.4", 13);
    // Success and speed only: gpt-5.4 is fastest, org/fallback is five
    // times slower but frontier, the mini has no latency samples.
    let scored = routing.score(
        &routing.eligible(None, Difficulty::Easy),
        Difficulty::Easy,
        &routing.latency(),
        &[],
        |_| 0.0,
    );
    assert_eq!(
        scored.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        ["alpha/gpt-5.4", "beta/org/fallback", "alpha/gpt-5.4-mini"]
    );
    let prepared = prepare_routed_run(
        &l,
        &agent_fixture(),
        "fixed brief body",
        home.path(),
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    let id = prepared.id.clone();
    let brief = std::fs::read_to_string(prepared.dir.join("brief.md")).unwrap();
    let fm = |key| crate::agent::brief::front_matter_get(&brief, key);
    assert_eq!(fm("route_policy").as_deref(), Some("Economy"));
    assert_eq!(fm("route_eligible").as_deref(), Some("3"));
    assert_eq!(fm("route_reason").as_deref(),
        Some("Economy: gpt-5.4 — score 0.82, prior 0.70 · over org/fallback 0.59 (slower), gpt-5.4-mini 0.53 (speed unknown)"));
    assert_eq!(fm("route_success").as_deref(), Some("0.70"));
    assert_eq!(fm("route_samples").as_deref(), Some("0"));
    assert_eq!(fm("route_explore"), None);
    assert_eq!(fm("route_runner_up").as_deref(), Some("beta/org/fallback"));
    assert_eq!(fm("route_completion_ms").as_deref(), Some("10"));
    assert_eq!(fm("route_completion_samples").as_deref(), Some("2"));
    let archived: Value = serde_json::from_slice(
        &std::fs::read(prepared.dir.join(crate::agent::brief::ROUTE_META_FILE)).unwrap(),
    )
    .unwrap();
    assert_eq!(archived["chosen"], "alpha/gpt-5.4");
    assert_eq!(archived["candidates"][0]["selected"], true);
    assert_eq!(archived["candidates"][0]["score_version"], 2);
    assert_eq!(archived["candidates"][0]["weights"]["success"], 0.6);
    let out = run_body(&l.registry, prepared).await.metadata.unwrap();
    assert_eq!(out["route"], archived);
    let entry = l
        .registry
        .snapshot()
        .into_iter()
        .find(|e| e.id == id)
        .unwrap();
    let brief = std::fs::read_to_string(entry.dir.join("brief.md")).unwrap();
    let fm = |key| crate::agent::brief::front_matter_get(&brief, key);
    // The fixture fails gpt-5.4 on purpose, so the run fails over to
    // org/fallback and the brief records the scored pick it came from.
    assert_eq!(
        fm("route_previous").as_deref(),
        Some("alpha/gpt-5.4"),
        "the scored pick was tried first, then failed over"
    );
    assert_eq!(out["model"], "org/fallback");
    assert_eq!(out["status"], "completed");
    // The route metadata stays the original scored pick; the failover is
    // recorded as route_previous in the brief.
    assert_eq!(out["route"]["chosen"], "alpha/gpt-5.4");
    assert_eq!(out["route"]["candidates"].as_array().unwrap().len(), 3);
    assert_eq!(out["route"]["candidates"][0]["id"], "alpha/gpt-5.4");

    cfg.orchestrator.as_mut().unwrap().preference = Some(WorkPreference::HighQuality);
    cfg.workers
        .as_mut()
        .unwrap()
        .pool
        .as_mut()
        .unwrap()
        .push("beta/gpt-5.6".parse().unwrap());
    configure(&mut l, &cfg);
    let r = l.spec.routing.as_ref().unwrap();
    assert!(r
        .eligible(None, Difficulty::Easy)
        .iter()
        .any(|m| m.id == "beta/gpt-5.6"));
    cfg.workers.as_mut().unwrap().pool.as_mut().unwrap().pop();
    let project = crate::config::WorkersSection {
        pool: Some(vec!["alpha/gpt-5.4-mini".parse().unwrap()]),
        ..Default::default()
    };
    let narrowed = r.eligible(Some(&project), Difficulty::Easy);
    assert_eq!(narrowed.len(), 1);
    assert_eq!(narrowed[0].id, "alpha/gpt-5.4-mini");

    cfg.orchestrator.as_mut().unwrap().preference = Some(WorkPreference::Auto);
    configure(&mut l, &cfg);
    let r = l.spec.routing.as_ref().unwrap();
    let needs = BriefNeeds::new("", "");
    // Auto still ranks the whole roster; a project restriction narrows
    // the candidates to the models it allows.
    let mut diagnostics = Default::default();
    let (ep, route, _) = select_profile_worker(
        &l,
        r,
        &parent,
        needs,
        Some(&project),
        Difficulty::Easy.into(),
        None,
        &mut diagnostics,
    )
    .unwrap();
    assert_eq!(
        (ep.model.as_str(), route.source.as_deref()),
        ("gpt-5.4-mini", Some("auto"))
    );
    // The rest of the roster is still there for failover.
    assert!(r.models.iter().any(|m| m.id == "alpha/gpt-5.4-mini"));

    // A directory in place of the store: a background writer still holding
    // the old inode can't turn it back into a readable database.
    let stats = crate::stats::db_path().unwrap();
    let _ = std::fs::remove_file(&stats);
    std::fs::create_dir_all(&stats).unwrap();
    cfg.orchestrator.as_mut().unwrap().preference = Some(WorkPreference::Economy);
    configure(&mut l, &cfg);
    let r = l.spec.routing.as_ref().unwrap();
    let mut diagnostics = crate::agent::brief::RouteDiagnostics::default();
    let (_, route, _) = select_profile_worker(
        &l,
        r,
        &parent,
        BriefNeeds::new("", ""),
        None,
        Difficulty::Easy.into(),
        Some("coding"),
        &mut diagnostics,
    )
    .unwrap();
    // The store is a directory now, but outcomes may already be cached from
    // an earlier successful read in this test; the tag read (and the new
    // network read) are not cached and must not masquerade as n=0.
    let reason = route.reason.unwrap();
    assert!(
        reason.starts_with("stats unavailable (") && reason.contains("priors used"),
        "{reason}"
    );
    assert!(diagnostics.stats_unavailable);
    let meta = diagnostics.route_meta.unwrap();
    let sources = meta["stats_unavailable"].as_array().unwrap();
    assert!(
        sources.contains(&json!("tag")) || sources.contains(&json!("network")),
        "{meta}"
    );
}

#[cfg(unix)]
fn fake_provider(kind: &str, extra: &str) -> String {
    let failure = json!({"session_id":"s","model":"untrusted","account":"untrusted",
        "finish_reason":"error","duration_ms":1,"usage":{"input_tokens":3,"cache_sample":{"hits":0,"input":3}},"messages":[],
        "status":"failed","error_kind":kind,"error":"fixture failure"});
    let header = json!({"type":"session", "version":2, "id":"s", "timestamp":"now",
        "cwd":"unused", "model":"gpt-5.4", "base_url":"http://127.0.0.1:11/v1"});
    format!(
        r#"
        case "${{12}}" in
            gpt-5.4)
                printf '{header}\n' > "$6"
                {extra}
                echo first-report > "$(dirname "$4")/report.md"
                echo '{failure}'; exit 1 ;;
            org/fallback)
                test ! -e "$6" || exit 7
                grep -q 'fixed brief body' "$4" || exit 8
                echo '{OK_ENV}' ;;
            *) exit 9 ;;
        esac
    "#
    )
}

/// An Auto profile over three workers on two accounts plus `gamma`,
/// whose key variable is never set (its endpoint cannot resolve).
#[cfg(unix)]
fn auto_launcher() -> (tempfile::TempDir, Launcher) {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("accounts.toml"),
        r#"
[accounts.alpha]
base_url = 'http://127.0.0.1:11/v1'
key = 'm4-fake-key-alpha'
[accounts.beta]
base_url = 'http://127.0.0.1:12/v1'
key = 'm4-fake-key-beta'
[accounts.gamma]
base_url = 'http://127.0.0.1:13/v1'
key_env = 'NANOPI_TEST_NEVER_SET_GAMMA_KEY'
"#,
    )
    .unwrap();
    let cfg: crate::config::Config = toml::from_str(
        r#"
[orchestrator]
model = 'alpha/gpt-5.4'
preference = 'auto'
[workers]
pool = ['alpha/gpt-5.4', 'alpha/gpt-5.4-mini', 'beta/org/third', 'gamma/locked']
"#,
    )
    .unwrap();
    let store = crate::account::AccountStore::load_in(home.path()).unwrap();
    let parent = store
        .resolve_profile("default", &cfg, |_| None, Default::default())
        .unwrap();
    let mut l = launcher(&format!("echo '{OK_ENV}'"), 8, 4);
    l.spec.configure(home.path(), store, &cfg, parent);
    tools_known(&mut l);
    (home, l)
}

fn auto_item() -> AgentItem {
    AgentItem {
        agent: None,
        task: "rename a variable".into(),
        cwd: None,
        role: None,
        tools: None,
        model: None,
        description: Some("tiny edit".into()),
        isolation: None,
        name: None,
        scope: Vec::new(),
        supersedes: None,
        plan: test_plan(),
    }
}

/// Auto dispatch end-to-end: the brief records the scored route reason
/// (never a random pick), and an unresolvable endpoint does not fail
/// the dispatch.
#[cfg(unix)]
#[tokio::test]
async fn auto_dispatch_records_a_scored_route_and_skips_unavailable_endpoints() {
    // A planned dispatch counts towards rotation: keep it out of other tests' stores.
    let _stats_home = crate::TempNanopiHome::new();
    let (cwd, l) = auto_launcher();
    let item = auto_item();
    let out = run_item(&l, &item, &item.task, AgentScope::User, cwd.path()).await;
    assert!(!out.is_error, "{}", out.content);
    let e = &l.registry.snapshot()[0];
    assert_eq!(e.route.source.as_deref(), Some("auto"));
    let brief = std::fs::read_to_string(e.dir.join("brief.md")).unwrap();
    assert!(
        brief.contains("route_reason: ") && brief.contains("Auto: gpt-5.4"),
        "{brief}"
    );
}

/// Auto repeats its pick for the same inputs, never offers the
/// unresolvable endpoint, and yields once the pick's model is overloaded.
#[cfg(unix)]
#[tokio::test]
async fn auto_is_deterministic_and_yields_when_overloaded() {
    let _stats_home = crate::TempNanopiHome::new();
    let (cwd, l) = auto_launcher();
    let r = l.spec.routing.clone().unwrap();
    let parent = l.spec.parent.clone().unwrap();
    let pick = || {
        let mut diagnostics = crate::agent::brief::RouteDiagnostics::default();
        let (ep, route, fallbacks) = select_profile_worker(
            &l,
            &r,
            &parent,
            BriefNeeds::new("", ""),
            None,
            Difficulty::Easy.into(),
            None,
            &mut diagnostics,
        )
        .unwrap();
        let rest: Vec<String> = fallbacks.into_iter().map(|m| m.id).collect();
        (
            format!("{}/{}", ep.account_id, ep.model),
            route.reason.unwrap(),
            rest,
            diagnostics.route_meta.unwrap(),
        )
    };
    let first = pick();
    for _ in 0..20 {
        assert_eq!(pick(), first);
    }
    assert_eq!(first.2.len(), 2);
    assert!(!first.2.iter().any(|id| id.starts_with("gamma/")));
    let ranked: Vec<&str> = first.3["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(ranked[0], first.0);
    assert_eq!(ranked[1..], first.2);

    // Fill the default account concurrency (4) with the picked model.
    let (account, model) = first.0.split_once('/').unwrap();
    for _ in 0..4 {
        let (id, _) = l.registry.reserve(cwd.path()).unwrap();
        let route = RouteRecord {
            account: Some(account.into()),
            model: Some(model.into()),
            ..Default::default()
        };
        l.registry.record_route(&id, route, true);
    }
    let busy = pick();
    assert_eq!(busy.0, first.2[0], "{}", busy.1);
    assert_eq!(busy.2.last(), Some(&first.0));
}

#[cfg(unix)]
#[tokio::test]
async fn m4_rate_limit_restarts_once_with_same_brief_and_fresh_session() {
    let (cwd, l) = guarded_launcher(&fake_provider("rate_limit", ""));
    let out = run_single(
        &l,
        &agent_fixture(),
        "fixed brief body",
        cwd.path(),
        None,
        None,
        None,
    )
    .await;
    assert!(
        !out.is_error && out.content.contains("fallback: provider rate_limit"),
        "{}",
        out.content
    );
    let entries = l.registry.snapshot();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].route.account.as_deref(), Some("beta"));
    let dir = &entries[0].dir;
    let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap();
    assert!(
        brief.contains("route_source: fallback\n")
            && brief.contains("route_previous: alpha/gpt-5.4")
    );
    assert!(dir.join("first-attempt/transcript.jsonl").exists());
    assert!(
        !dir.join(crate::agent::brief::CACHE_SAMPLE_FILE).exists(),
        "the retry reported no cache sample"
    );
    let first: crate::event::CacheSample = serde_json::from_str(
        &std::fs::read_to_string(
            dir.join("first-attempt")
                .join(crate::agent::brief::CACHE_SAMPLE_FILE),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(first.hits, 0);
    assert!(first.input > 0);
    let usage = l.registry.worker_usage(&l.spec.budget);
    assert_eq!(
        usage
            .accounts
            .iter()
            .find(|a| a.account == "alpha")
            .unwrap()
            .total
            .input,
        3
    );
    assert!(!usage.accounts.iter().any(|a| a.account == "untrusted"));
}

#[cfg(unix)]
#[tokio::test]
async fn m4_auth_circuit_applies_to_future_dispatch_and_fallback_runs_only_once() {
    let (cwd, mut l) = guarded_launcher(&fake_provider("auth", ""));
    let out = run_single(
        &l,
        &agent_fixture(),
        "fixed brief body",
        cwd.path(),
        None,
        None,
        None,
    )
    .await;
    assert!(!out.is_error && l.registry.account_down("alpha"));
    let out = run_single(
        &l,
        &agent_fixture(),
        "fixed brief body",
        cwd.path(),
        None,
        None,
        None,
    )
    .await;
    assert!(!out.is_error && out.content.contains("fallback: account circuit open"));
    // The primary was skipped before spawn; allow only one started retry.
    let failed = r#"{"session_id":"s","model":"m","finish_reason":"error","duration_ms":0,"usage":{},"messages":[],"status":"failed","error_kind":"server"}"#;
    l.program.leading_args[1] = format!(
        r#"
        echo "${{12}}" >> attempts
        printf '{{"type":"session","version":2,"id":"s","timestamp":"now","cwd":"%s","model":"%s","base_url":"%s"}}\n' "$PWD" "${{12}}" "${{14}}" > "$6"
        echo '{failed}'; exit 1"#
    );
    let out = run_single(
        &l,
        &agent_fixture(),
        "fixed brief body",
        cwd.path(),
        None,
        None,
        None,
    )
    .await;
    assert!(out.is_error);
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("attempts")).unwrap(),
        "org/fallback\norg/third\n"
    );
}

#[cfg(unix)]
#[test]
fn exhausted_balance_blocks_the_worker_but_not_hard() {
    let (home, l) = guarded_launcher("true");
    let h = home.path();
    assert_eq!(worker_block(&l.registry, &l.spec, "alpha", "gpt-5.4"), None);
    let accounts = std::fs::read_to_string(h.join("accounts.toml")).unwrap();
    std::fs::write(
        h.join("accounts.toml"),
        accounts + "[accounts.alpha.balance]\nprovider = 'litellm'\n",
    )
    .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let cache = |at: u64, billing: bool| {
        std::fs::write(h.join("balance.json"), format!(r#"{{"accounts":{{"alpha":{{"status":{{"account":"alpha",
        "kind":{{"type":"spend","currency":"USD","spent":60.0,"budget":50.0}},"fetched_at":{at},"exhausted":true,
        "remaining_ratio":0.0,"low":true,"error":null}},"attempted_at":{now},"billing_exhausted":{billing}}}}}}}"#)).unwrap()
    };
    cache(now, false);
    assert_eq!(
        worker_block(&l.registry, &l.spec, "alpha", "gpt-5.4").as_deref(),
        Some("balance exhausted")
    );
    assert_eq!(
        worker_block(&l.registry, &l.spec, "beta", "org/fallback"),
        None
    );
    // Rerouting resolves it: not a hard block.
    assert_eq!(hard_block(&l.registry, &l.spec, "alpha", "gpt-5.4"), None);
    // Stale data alone never excludes; a Billing mark does.
    cache(now - 7200, false);
    assert_eq!(worker_block(&l.registry, &l.spec, "alpha", "gpt-5.4"), None);
    cache(now - 7200, true);
    assert_eq!(
        worker_block(&l.registry, &l.spec, "alpha", "gpt-5.4").as_deref(),
        Some("balance exhausted")
    );
}

#[cfg(unix)]
#[test]
fn globally_disabled_models_block_hard_but_quota_does_not() {
    let (home, l) = guarded_launcher("true");
    let h = home.path();
    let accounts = std::fs::read_to_string(h.join("accounts.toml")).unwrap();
    std::fs::write(
        h.join("accounts.toml"),
        accounts.clone() + "[accounts.alpha.models.\"gpt-5.4\"]\nenabled = false\n",
    )
    .unwrap();
    assert_eq!(
        worker_block(&l.registry, &l.spec, "alpha", "gpt-5.4").as_deref(),
        Some("model disabled")
    );
    assert_eq!(
        hard_block(&l.registry, &l.spec, "alpha", "gpt-5.4").as_deref(),
        Some("model disabled")
    );
    assert_eq!(
        worker_block(&l.registry, &l.spec, "beta", "org/fallback"),
        None
    );
    let disabled_account =
        accounts.replace("[accounts.alpha]\n", "[accounts.alpha]\nenabled = false\n");
    assert_ne!(disabled_account, accounts, "fixture shape changed");
    std::fs::write(h.join("accounts.toml"), disabled_account).unwrap();
    assert_eq!(
        worker_block(&l.registry, &l.spec, "alpha", "other").as_deref(),
        Some("account disabled")
    );
    assert_eq!(
        hard_block(&l.registry, &l.spec, "alpha", "other").as_deref(),
        Some("account disabled")
    );
    std::fs::write(h.join("accounts.toml"), accounts).unwrap();
    assert_eq!(worker_block(&l.registry, &l.spec, "alpha", "gpt-5.4"), None);
}

#[cfg(unix)]
#[tokio::test]
async fn disabled_and_unhealthy_workers_are_skipped_before_launch() {
    let (cwd, mut l) = guarded_launcher(&format!("echo \"${{12}}\" >> attempts; echo '{OK_ENV}'"));
    let home = tempfile::tempdir().unwrap();
    l.spec.health_home = Some(home.path().into());
    l.spec.disabled_models = vec!["alpha/*".parse().unwrap()];
    let out = run_single(
        &l,
        &agent_fixture(),
        "fixed brief body",
        cwd.path(),
        None,
        None,
        None,
    )
    .await;
    assert!(
        !out.is_error
            && out
                .content
                .contains("fallback: disabled by profile rule alpha/*"),
        "{}",
        out.content
    );
    assert_eq!(out.metadata.unwrap()["account"], "beta");
    l.spec.disabled_models.clear();
    crate::provider::health::observe(
        home.path(),
        "alpha",
        "gpt-5.4",
        crate::provider::health::now(),
        Some(crate::provider::ErrorKind::RateLimit),
    )
    .unwrap();
    let out = run_single(
        &l,
        &agent_fixture(),
        "fixed brief body",
        cwd.path(),
        None,
        None,
        None,
    )
    .await;
    assert!(
        out.content
            .contains("model temporarily unavailable: rate limited"),
        "{}",
        out.content
    );
    assert_eq!(out.metadata.unwrap()["account"], "beta");
    assert!(!std::fs::read_to_string(cwd.path().join("attempts"))
        .unwrap()
        .contains("gpt-5.4"));
}

#[cfg(unix)]
#[tokio::test]
async fn m4_budget_downgrades_queued_work_then_stops_at_run_cap() {
    let success = OK_ENV.replace(
        r#""usage":{}"#,
        r#""usage":{"input_tokens":8,"output_tokens":2,"cache_read_tokens":4}"#,
    );
    let (cwd, mut l) = guarded_launcher(&format!("echo '{success}'"));
    l.spec.budget = toml::from_str(
        r#"
        max_tokens_per_run = 20
        per_model_tokens = { 'alpha/gpt-5.4' = 10 }
    "#,
    )
    .unwrap();
    let cfg = agent_fixture();
    let first = prepare_run(&l, &cfg, "job", cwd.path(), None, None, None).unwrap();
    let queued = prepare_run(&l, &cfg, "queued job", cwd.path(), None, None, None).unwrap();
    assert!(!run_body(&l.registry, first).await.is_error);
    let out = run_body(&l.registry, queued).await;
    assert!(
        !out.is_error && out.content.contains("downgraded: budget"),
        "{}",
        out.content
    );
    assert_eq!(out.metadata.unwrap()["account"], "beta");
    let out = run_single(&l, &cfg, "third job", cwd.path(), None, None, None).await;
    assert!(out.is_error && out.content.contains("budget"));
    assert_eq!(l.registry.snapshot().len(), 2);
    let usage = l.registry.worker_usage(&l.spec.budget);
    assert_eq!(usage.run_remaining, Some(0));
    assert!(usage.accounts.iter().any(|a| a.total.cache_read == 4));
}

#[cfg(unix)]
#[tokio::test]
async fn m4_worktree_dirty_blocks_provider_retry() {
    for dirty in [false, true] {
        let script = fake_provider(
            "server",
            if dirty {
                "echo preserved > changed.txt"
            } else {
                ""
            },
        );
        let (cwd, l) = guarded_launcher(&script);
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git")
                .current_dir(cwd.path())
                .args(args)
                .status()
                .unwrap()
                .success());
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "nanopi"]);
        git(&["config", "user.email", "test@example.invalid"]);
        git(&["commit", "-q", "--allow-empty", "-m", "init"]);
        let out = run_single(
            &l,
            &agent_fixture(),
            "fixed brief body",
            cwd.path(),
            None,
            None,
            Some("worktree"),
        )
        .await;
        assert_eq!(out.is_error, dirty, "{}", out.content);
        assert_eq!(cwd.path().join("changed.txt").exists(), dirty);
        assert_eq!(
            out.content.contains("fallback skipped: worktree changed"),
            dirty
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn o6_retry_retains_side_effect_or_ambiguous_attempt_evidence() {
    for (extra, reason) in [
        (
            r#"printf '%s\n' '{"type":"tool_call","id":"x","timestamp":"now","tool_name":"bash","arguments":{}}' >> "$6""#,
            "potentially side-effecting tool",
        ),
        (
            r#"touch "$(dirname "$6")/tool-dispatched""#,
            "potentially side-effecting tool",
        ),
        (r#"echo corrupt >> "$6""#, "invalid, or ambiguous"),
        (r#"rm "$6""#, "missing, invalid"),
    ] {
        let (cwd, l) = guarded_launcher(&fake_provider("rate_limit", extra));
        let out = run_single(
            &l,
            &agent_fixture(),
            "fixed brief body",
            cwd.path(),
            None,
            None,
            None,
        )
        .await;
        // A transient failure after work continues in place first; the
        // replay refusal applies once the auto-continues are exhausted.
        assert!(
            out.is_error && out.content.contains(reason),
            "{}",
            out.content
        );
        assert!(out.content.contains("auto-continue 3/3"), "{}", out.content);
        let entry = &l.registry.snapshot()[0];
        assert_eq!(entry.route.account.as_deref(), Some("alpha"));
        assert!(entry.dir.join("report.md").exists());
        assert!(!entry.dir.join("first-attempt").exists());
    }
}

/// Fails with `kind` after a side-effecting tool until `fail_runs`
/// launches have happened, then succeeds. Every launch appends its
/// model to `attempts`.
#[cfg(unix)]
fn flaky_worker(kind: &str, fail_runs: usize) -> String {
    let failure = json!({"session_id":"s","model":"m","finish_reason":"error","duration_ms":1,"usage":{},"messages":[],
        "status":"failed","error_kind":kind,"error":"provider transport failed: send timeout"});
    format!(
        r#"
        echo "${{12}}" >> attempts
        test -e "$6" || printf '{{"type":"session","version":2,"id":"s","timestamp":"now","cwd":"%s","model":"%s","base_url":"%s"}}\n' "$PWD" "${{12}}" "${{14}}" > "$6"
        touch "$(dirname "$6")/tool-dispatched"
        if [ "$(wc -l < attempts)" -le {fail_runs} ]; then echo '{failure}'; exit 1; fi
        echo '{OK_ENV}'"#
    )
}

#[cfg(unix)]
#[tokio::test]
async fn transient_failure_after_work_auto_continues_same_transcript() {
    let (cwd, l) = guarded_launcher(&flaky_worker("server", 1));
    let out = run_single(
        &l,
        &agent_fixture(),
        "fixed brief body",
        cwd.path(),
        None,
        None,
        None,
    )
    .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content
            .contains("auto-continue 1/3: provider server on alpha/gpt-5.4 → alpha/gpt-5.4"),
        "{}",
        out.content
    );
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("attempts")).unwrap(),
        "gpt-5.4\ngpt-5.4\n"
    );
    let snap = l.registry.snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].state, AgentState::Completed);
    let brief = std::fs::read_to_string(snap[0].dir.join("brief.md")).unwrap();
    let amendments = crate::agent::brief::parse_amendments(&brief);
    assert_eq!(amendments.len(), 1);
    assert!(
        amendments[0]
            .1
            .contains("previous model request failed (server)"),
        "{brief}"
    );
    assert!(!snap[0].dir.join("first-attempt").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn auto_continue_gives_up_after_limit_and_skips_non_transient() {
    let (cwd, l) = guarded_launcher(&flaky_worker("server", 99));
    let out = run_single(
        &l,
        &agent_fixture(),
        "fixed brief body",
        cwd.path(),
        None,
        None,
        None,
    )
    .await;
    assert!(out.is_error);
    for n in 1..=3 {
        assert!(
            out.content.contains(&format!("auto-continue {n}/3")),
            "{}",
            out.content
        );
    }
    assert!(!out.content.contains("auto-continue 4/"), "{}", out.content);
    assert!(
        out.content
            .contains("fallback skipped: a potentially side-effecting tool"),
        "{}",
        out.content
    );
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("attempts"))
            .unwrap()
            .lines()
            .count(),
        4
    );
    assert_eq!(l.registry.snapshot()[0].state, AgentState::Failed);

    for kind in ["auth", "billing", "other"] {
        let (cwd, l) = guarded_launcher(&flaky_worker(kind, 1));
        let out = run_single(
            &l,
            &agent_fixture(),
            "fixed brief body",
            cwd.path(),
            None,
            None,
            None,
        )
        .await;
        assert!(
            out.is_error && !out.content.contains("auto-continue"),
            "{kind}: {}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(cwd.path().join("attempts"))
                .unwrap()
                .lines()
                .count(),
            1,
            "{kind}"
        );
    }
}

/// Design §1.2 / §5: a real dispatch through `run_body` writes the
/// supervisor's lifecycle into the child's archive directory, hands the
/// child its identity, and the result reconciles.
#[cfg(unix)]
#[tokio::test]
async fn supervisor_lifecycle_is_written_to_the_child_timeline() {
    use crate::agent::worker_timeline as tl;
    // The child prints the identity it was handed, so the hand-off is
    // observable without the real binary.
    let script = format!(
        r#"
        printf '%s\n%s\n' "$NANOPI_TIMELINE_PROC" "$NANOPI_TIMELINE_DISPATCH" > "$(dirname "$6")/identity"
        echo '{OK_ENV}'"#
    );
    let (cwd, l) = guarded_launcher(&script);
    let out = run_single(
        &l,
        &agent_fixture(),
        "fixed brief body",
        cwd.path(),
        None,
        None,
        None,
    )
    .await;
    assert!(!out.is_error, "{}", out.content);
    let dir = PathBuf::from(
        out.metadata.as_ref().unwrap()["agent_dir"]
            .as_str()
            .unwrap(),
    );

    // The child received the identity the supervisor recorded.
    let identity = std::fs::read_to_string(dir.join("identity")).expect("child wrote identity");
    let mut lines = identity.lines();
    let proc_id = tl::Id::from_hex(lines.next().unwrap_or_default()).expect("proc id passed");
    let dispatch = tl::Id::from_hex(lines.next().unwrap_or_default()).expect("dispatch passed");

    let journal = tl::read_lines(&dir);
    let has = |k: tl::Kind| journal.iter().any(|l| l.k == k);
    assert!(has(tl::Kind::RunStart), "run_start written");
    assert!(has(tl::Kind::ProcStart), "proc_start written");
    assert!(has(tl::Kind::ProcExit), "proc_exit written");
    assert!(has(tl::Kind::RunEnd), "run_end written");
    assert!(
        journal.iter().any(|l| l.k == tl::Kind::ProcStart
            && l.target_proc == Some(proc_id)
            && l.dispatch == Some(dispatch)),
        "proc_start names the child the supervisor handed over"
    );
    assert!(
        journal
            .iter()
            .any(|l| l.k == tl::Kind::RunEnd && l.dispatch == Some(dispatch)),
        "run_end closes the same dispatch"
    );
    // Supervisor phases are recorded, and the whole dispatch reconciles.
    assert!(
        journal.iter().any(|l| l.ph == Some(tl::Phase::Queue)),
        "queue wait recorded"
    );
    let summary = tl::summary(&dir).expect("summary");
    assert_eq!(
        summary.data_quality,
        tl::DataQuality::Complete,
        "{summary:?}"
    );
    assert!(summary.reconciled(), "{summary:?}");
    assert!(
        summary.wall.queue_ms > 0 || summary.wall.local_ms > 0,
        "{summary:?}"
    );
}

/// Finding 1 / design §1.2: every spawn of one dispatch (auto-continue)
/// gets its own random `proc`, so attempt 2 is never "dead" because of
/// attempt 1's `proc_exit`, never pairs with attempt 1's span ids, and
/// both processes are counted.
#[cfg(unix)]
#[tokio::test]
async fn auto_continue_gives_every_spawn_a_fresh_proc_id() {
    use crate::agent::worker_timeline as tl;
    let script = format!(
        r#"
        printf '%s\n' "$NANOPI_TIMELINE_PROC" >> "$(dirname "$6")/identities"
        {}"#,
        flaky_worker("server", 1)
    );
    let (cwd, l) = guarded_launcher(&script);
    let out = run_single(
        &l,
        &agent_fixture(),
        "fixed brief body",
        cwd.path(),
        None,
        None,
        None,
    )
    .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("auto-continue 1/3"), "{}", out.content);
    let dir = PathBuf::from(
        out.metadata.as_ref().unwrap()["agent_dir"]
            .as_str()
            .unwrap(),
    );

    let handed: Vec<tl::Id> = std::fs::read_to_string(dir.join("identities"))
        .unwrap()
        .lines()
        .map(|l| tl::Id::from_hex(l).expect("proc id"))
        .collect();
    assert_eq!(handed.len(), 2, "two spawns");
    assert_ne!(handed[0], handed[1], "each spawn gets its own proc id");

    let journal = tl::read_lines(&dir);
    let starts: Vec<tl::Id> = journal
        .iter()
        .filter(|l| l.k == tl::Kind::ProcStart)
        .filter_map(|l| l.target_proc)
        .collect();
    let exits: Vec<tl::Id> = journal
        .iter()
        .filter(|l| l.k == tl::Kind::ProcExit)
        .filter_map(|l| l.target_proc)
        .collect();
    assert_eq!(starts, handed, "proc_start names each handed-over id");
    assert_eq!(exits, handed, "proc_exit pairs with its own proc_start");

    // Replay the two children on top of the supervisor's real lines:
    // both number their spans from 0, attempt 1 dies with its tool open.
    let supervisor: Vec<tl::TimelineLine> = journal
        .iter()
        .filter(|l| l.k != tl::Kind::RunEnd)
        .cloned()
        .collect();
    let start2 = supervisor
        .iter()
        .filter(|l| l.k == tl::Kind::ProcStart)
        .nth(1)
        .unwrap()
        .clone();
    let exit2_pos = supervisor
        .iter()
        .rposition(|l| l.k == tl::Kind::ProcExit)
        .unwrap();
    let mut mid: Vec<tl::TimelineLine> = supervisor[..exit2_pos].to_vec();
    let first_start = supervisor
        .iter()
        .find(|l| l.k == tl::Kind::ProcStart)
        .unwrap();
    mid.push(tl::TimelineLine::new(tl::Kind::Boot, handed[0], 0, 0).at(first_start.at));
    mid.push(
        tl::TimelineLine::new(tl::Kind::Begin, handed[0], 1, 1)
            .at(first_start.at + 1)
            .span(0, tl::Phase::Tool)
            .tool(tl::ToolKind::Bash),
    );
    mid.push(tl::TimelineLine::new(tl::Kind::Boot, handed[1], 0, 0).at(start2.at));
    mid.push(
        tl::TimelineLine::new(tl::Kind::Begin, handed[1], 1, 1)
            .at(start2.at + 1)
            .span(0, tl::Phase::Tool)
            .tool(tl::ToolKind::Bash),
    );
    let view = tl::live_view(&mid, start2.mono + 5);
    assert_eq!(view.proc, Some(handed[1]), "{view:?}");
    assert_ne!(
        view.liveness,
        tl::Liveness::Dead,
        "attempt 2 is alive: {view:?}"
    );
    assert_eq!(view.state, tl::LiveState::Tool, "{view:?}");

    mid.push(
        tl::TimelineLine::new(tl::Kind::End, handed[1], 2, 3)
            .at(start2.at + 3)
            .span(0, tl::Phase::Tool)
            .tool(tl::ToolKind::Bash)
            .outcome(tl::Outcome::Ok),
    );
    let mut all = mid.clone();
    all.extend(journal[exit2_pos..].iter().cloned());
    let summary = tl::aggregate(&all);
    assert_eq!(summary.counts.procs, 2, "{summary:?}");
    let tool_tops: Vec<_> = summary
        .top
        .iter()
        .filter(|t| t.ph == tl::Phase::Tool)
        .collect();
    assert!(
        tool_tops.iter().any(|t| t.closed && t.ms == 2),
        "attempt 2's end closes its own begin: {tool_tops:?}"
    );
    assert!(
        tool_tops
            .iter()
            .filter(|t| t.closed)
            .all(|t| t.ms == 2 && t.proc == handed[1]),
        "no cross-attempt pairing: {tool_tops:?}"
    );
    assert!(summary.reconciled(), "{summary:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn auto_continue_waits_out_health_cooldown() {
    // No hold recorded: the per-attempt backoff applies.
    let (cwd, l) = guarded_launcher(&flaky_worker("rate_limit", 1));
    let out = run_single(
        &l,
        &agent_fixture(),
        "fixed brief body",
        cwd.path(),
        None,
        None,
        None,
    )
    .await;
    assert!(
        !out.is_error
            && out.content.contains("auto-continue 1/3")
            && out.content.contains("after 15s wait"),
        "{}",
        out.content
    );

    // The child records a 40s model hold (as the real provider layer
    // does); its hint wins and the relaunch stays on the held model.
    let home = tempfile::tempdir().unwrap();
    let hold = format!(
        r#"printf '{{"accounts":{{}},"models":{{"alpha":{{"gpt-5.4":{{"reason":"rate_limit","since":%s,"until":%s}}}}}}}}' "$(($(date +%s)*1000))" "$(($(date +%s)*1000+40000))" > '{}/model-health.json'"#,
        home.path().display()
    );
    let (cwd, mut l) = guarded_launcher(&format!("{hold}\n{}", flaky_worker("rate_limit", 1)));
    l.spec.health_home = Some(home.path().into());
    let out = run_single(
        &l,
        &agent_fixture(),
        "fixed brief body",
        cwd.path(),
        None,
        None,
        None,
    )
    .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains("auto-continue 1/3")
            && (out.content.contains("after 40s wait") || out.content.contains("after 39s wait")),
        "{}",
        out.content
    );
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("attempts")).unwrap(),
        "gpt-5.4\ngpt-5.4\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn continuation_waits_out_short_cooldown_of_original_route() {
    let script = format!(
        r#"
        printf '{{"type":"session","version":2,"id":"s","timestamp":"now","cwd":"%s","model":"%s","base_url":"%s"}}\n' "$PWD" "${{12}}" "${{14}}" > "$6"
        echo '{OK_ENV}'"#
    );
    let (cwd, mut first) = guarded_launcher(&script);
    let home = tempfile::tempdir().unwrap();
    first.spec.health_home = Some(home.path().into());
    assert!(
        !run_single(
            &first,
            &agent_fixture(),
            "task",
            cwd.path(),
            None,
            None,
            None
        )
        .await
        .is_error
    );
    let mut later = first.clone();
    later.registry = AgentRegistry::with_run_id(
        &crate::config::AgentConfig::default(),
        first.registry.run_id().into(),
    );
    let entry = later
        .registry
        .adopt_from_disk(&crate::paths::project_agents_dir(cwd.path()), "a1")
        .unwrap();
    crate::provider::health::observe(
        home.path(),
        "alpha",
        "gpt-5.4",
        crate::provider::health::now(),
        Some(crate::provider::ErrorKind::RateLimit),
    )
    .unwrap();
    let p = prepare_continue(&later, "a1", &entry.dir, cwd.path()).unwrap();
    later.registry.reactivate("a1").unwrap();
    let out = run_body(&later.registry, p).await;
    assert!(
        !out.is_error && out.content.contains("continuation waited"),
        "{}",
        out.content
    );
    assert_eq!(out.metadata.unwrap()["account"], "alpha");
    // A long (auth, 600s) hold still refuses up front.
    crate::provider::health::observe(
        home.path(),
        "alpha",
        "gpt-5.4",
        crate::provider::health::now(),
        Some(crate::provider::ErrorKind::Auth),
    )
    .unwrap();
    assert!(prepare_continue(&later, "a1", &entry.dir, cwd.path())
        .err()
        .unwrap()
        .contains("original route blocked"));
}

#[cfg(unix)]
#[tokio::test]
async fn o6_adopted_worker_resumes_exact_route_with_current_budget() {
    let script = format!(
        r#"
        printf '{{"type":"session","version":2,"id":"s","timestamp":"now","cwd":"%s","model":"%s","base_url":"%s"}}\n' "$PWD" "${{12}}" "${{14}}" > "$6"
        echo "${{10}}" > "$(dirname "$6")/budget"
        echo '{OK_ENV}'"#
    );
    let (cwd, first) = guarded_launcher(&script);
    assert!(
        !run_single(
            &first,
            &agent_fixture(),
            "task",
            cwd.path(),
            None,
            None,
            None
        )
        .await
        .is_error
    );
    let mut later = first.clone();
    later.registry = AgentRegistry::with_run_id(
        &crate::config::AgentConfig::default(),
        first.registry.run_id().into(),
    );
    let entry = later
        .registry
        .adopt_from_disk(&crate::paths::project_agents_dir(cwd.path()), "a1")
        .unwrap();
    later.spec.budget.max_tokens_per_run = Some(30);
    let record = entry.dir.join(TOOLS_RECORD);
    let saved = std::fs::read_to_string(&record).unwrap();
    std::fs::write(
        &record,
        saved.replace(r#""account":"alpha""#, r#""account":"beta""#),
    )
    .unwrap();
    assert!(prepare_continue(&later, "a1", &entry.dir, cwd.path())
        .err()
        .unwrap()
        .contains("original account/model cannot be confirmed"));
    std::fs::write(&record, saved).unwrap();
    let p = prepare_continue(&later, "a1", &entry.dir, cwd.path()).unwrap();
    assert_eq!(p.endpoint.as_ref().unwrap().account_id, "alpha");
    later
        .registry
        .record_worker_usage("alpha", "gpt-5.4", &json!({"input_tokens":11}));
    later.registry.reactivate("a1").unwrap();
    assert!(!run_body(&later.registry, p).await.is_error);
    assert_eq!(
        std::fs::read_to_string(entry.dir.join("budget"))
            .unwrap()
            .trim(),
        "19"
    );
    later.spec.disabled_models = vec!["alpha/*".parse().unwrap()];
    assert!(prepare_continue(&later, "a1", &entry.dir, cwd.path())
        .err()
        .unwrap()
        .contains("original route blocked"));
}

#[cfg(unix)]
#[tokio::test]
async fn o6_explicit_agent_model_never_fails_over() {
    let (cwd, l) = guarded_launcher(&fake_provider("server", ""));
    let agent = AgentConfig {
        model: Some("alpha/gpt-5.4".into()),
        ..agent_fixture()
    };
    let out = run_single(&l, &agent, "fixed brief body", cwd.path(), None, None, None).await;
    assert!(out.is_error);
    assert_eq!(
        l.registry.snapshot()[0].route.account.as_deref(),
        Some("alpha")
    );
}

#[test]
fn m4_capability_checks_and_context_warning() {
    let (_, _, _, ep) = crate::worker_routing::tests::fixture();
    let mut model = WorkerModel {
        id: "tiny".into(),
        account: ep.account_id,
        model: ep.model,
        tags: crate::models::Tags::EMPTY,
        context: Some(100),
        max_difficulty: Difficulty::Medium,
    };
    // Tools unknown: excluded from automatic routing, usable when pinned.
    assert!(BriefNeeds::new("task", "")
        .check(&model)
        .unwrap_err()
        .contains("tools support unknown"));
    assert_eq!(
        BriefNeeds::new("task", "").check_pinned(&model),
        Ok(Some("tools"))
    );
    model.tags.tools = Some(true);
    assert!(BriefNeeds::new("task", "").check(&model).is_ok());
    // Image task: vision must be known true.
    assert!(BriefNeeds::new("![photo](a.png)", "")
        .check(&model)
        .unwrap_err()
        .contains("vision support unknown"));
    // Context too small is an exclusion, not only a warning.
    assert!(BriefNeeds::new(&"x".repeat(241), "")
        .check(&model)
        .unwrap_err()
        .contains("context too small"));
    model.tags.vision = Some(false);
    assert!(BriefNeeds::new("![photo](a.png)", "")
        .check(&model)
        .unwrap_err()
        .contains("vision"));
    assert!(BriefNeeds::new("read metadata from a.png", "")
        .check(&model)
        .is_ok());
    model.tags.tools = Some(false);
    assert!(BriefNeeds::new("task", "")
        .check(&model)
        .unwrap_err()
        .contains("tools"));
    assert!(BriefNeeds::new("task", "")
        .check_pinned(&model)
        .unwrap_err()
        .contains("does not support required tools"));
    assert!(BriefNeeds::new(&"x".repeat(240), "")
        .context_warning(&model)
        .is_none());
    assert!(BriefNeeds::new(&"x".repeat(241), "")
        .context_warning(&model)
        .unwrap()
        .contains("60%"));
}

#[cfg(unix)]
fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nanopi-sa-{tag}-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[cfg(unix)]
#[tokio::test]
async fn brief_and_dir_exist_before_spawn() {
    use std::os::unix::fs::PermissionsExt;
    let cwd = tmp("brief");
    // Child fails (exit 7) unless brief.md is already there.
    let script = format!(
        "[ -f \"$4\" ] || exit 7; [ \"$NANOPI_AGENT_ID\" = a1 ] || exit 8; echo '{OK_ENV}'"
    );
    let l = launcher(&script, 8, 4);
    let out = run_single(
        &l,
        &agent_fixture(),
        "find the thing",
        &cwd,
        None,
        None,
        None,
    )
    .await;
    assert!(!out.is_error, "{}", out.content);
    let dir = cwd
        .join(".nanopi/agents")
        .join(l.registry.run_id())
        .join("a1");
    let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    let brief = dir.join("brief.md");
    assert_eq!(
        std::fs::metadata(&brief).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let b = std::fs::read_to_string(&brief).unwrap();
    for want in [
        "find the thing",
        "You are a scout.",
        "- read",
        "- grep",
        "M",
    ] {
        assert!(b.contains(want), "brief missing {want}: {b}");
    }
    assert_eq!(l.registry.snapshot()[0].state, AgentState::Completed);
    assert!(
        l.registry.snapshot()[0].pid.is_none(),
        "the reaped child must not be controllable"
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

#[cfg(unix)]
#[tokio::test]
async fn background_dispatch_returns_immediately() {
    let cwd = tmp("bg");
    // Slow fake child: a synchronous await would take 60s, so the bound
    // below is generous enough to hold on a loaded machine.
    let l = launcher(&format!("sleep 60; echo '{OK_ENV}'"), 8, 4);
    let start = std::time::Instant::now();
    let out = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone())
        .execute(
            with_contract(json!({"task": "slow task", "background": true})),
            &ToolContext { cwd: cwd.clone() },
        )
        .await
        .expect("in-band dispatch");
    assert!(
        start.elapsed() < Duration::from_secs(30),
        "must not block on the child"
    );
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["id"].as_str(), Some("a1"));
    assert!(
        matches!(v["state"].as_str(), Some("queued") | Some("running")),
        "{v}"
    );
    assert!(v["archive_path"].as_str().unwrap().contains("a1"));
    l.registry.stop_all();
    l.registry.wait_background().await;
    let _ = std::fs::remove_dir_all(&cwd);
}

#[cfg(unix)]
#[tokio::test]
async fn background_default_applies_when_flag_omitted() {
    let cwd = tmp("bg-default");
    let l = launcher(&format!("sleep 60; echo '{OK_ENV}'"), 8, 4);
    l.registry.set_background_default(true);
    let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
    let start = std::time::Instant::now();
    let out = tool
        .execute(
            with_contract(json!({"task": "slow task"})),
            &ToolContext { cwd: cwd.clone() },
        )
        .await
        .expect("in-band dispatch");
    assert!(
        start.elapsed() < Duration::from_secs(30),
        "must not block on the child"
    );
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["id"].as_str(), Some("a1"));
    l.registry.stop_all();
    l.registry.wait_background().await;
    let _ = std::fs::remove_dir_all(&cwd);
}

#[cfg(unix)]
#[tokio::test]
async fn background_parallel_is_accepted_outside_single_mode() {
    let cwd = tmp("bg-par-ok");
    let l = launcher(&format!("echo '{OK_ENV}'"), 8, 4);
    let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
    let out = tool
        .execute(
            with_contract(json!({"tasks": [{"task": "t1"}], "background": true})),
            &ToolContext { cwd: cwd.clone() },
        )
        .await
        .expect("background is valid in parallel mode");
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["agents"][0]["id"].as_str(), Some("a1"), "{v}");
    l.registry.wait_background().await;
    let _ = std::fs::remove_dir_all(&cwd);
}

#[cfg(unix)]
#[tokio::test]
async fn max_live_returns_in_band_limit_error() {
    let cwd = tmp("live");
    let l = launcher(&format!("echo '{OK_ENV}'"), 1, 4);
    l.registry.reserve(&cwd.join(".nanopi/agents")).unwrap(); // one live entry
    let out = run_single(&l, &agent_fixture(), "t", &cwd, None, None, None).await;
    assert!(out.is_error);
    assert!(
        out.content.contains("agent limit reached"),
        "{}",
        out.content
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

#[cfg(unix)]
#[tokio::test]
async fn max_concurrency_one_runs_sequentially() {
    let cwd = tmp("conc");
    let l = launcher(&format!("sleep 0.4; echo '{OK_ENV}'"), 8, 1);
    let a = agent_fixture();
    let t0 = std::time::Instant::now();
    let (x, y) = tokio::join!(
        run_single(&l, &a, "1", &cwd, None, None, None),
        run_single(&l, &a, "2", &cwd, None, None, None)
    );
    assert!(!x.is_error && !y.is_error);
    assert!(
        t0.elapsed() >= Duration::from_millis(800),
        "ran concurrently: {:?}",
        t0.elapsed()
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

#[cfg(unix)]
#[tokio::test]
async fn registry_state_tracks_outcome_and_report_is_used() {
    let cwd = tmp("state");
    let lim = r#"{"session_id":"s","model":"m","finish_reason":"stop","duration_ms":1,"usage":{},"messages":[],"status":"limit_reached","limit":"max_turns"}"#;
    let script = format!(
        "case \"$NANOPI_AGENT_ID\" in a1) exit 3;; a2) echo REPORT-BODY > \"$(dirname \"$4\")/report.md\"; echo '{OK_ENV}';; *) echo '{lim}';; esac"
    );
    let l = launcher(&script, 8, 4);
    let a = agent_fixture();
    let f = run_single(&l, &a, "t", &cwd, None, None, None).await;
    assert!(f.is_error);
    let ok = run_single(&l, &a, "t", &cwd, None, None, None).await;
    assert!(!ok.is_error);
    assert!(ok.content.contains("REPORT-BODY"), "{}", ok.content);
    let rp = ok.metadata.as_ref().unwrap()["report_path"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(rp.ends_with("/a2/report.md"), "{rp}");
    let lr = run_single(&l, &a, "t", &cwd, None, None, None).await;
    assert!(!lr.is_error);
    let st: Vec<AgentState> = l.registry.snapshot().iter().map(|e| e.state).collect();
    assert_eq!(
        st,
        vec![
            AgentState::Failed,
            AgentState::Completed,
            AgentState::LimitReached
        ]
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

#[cfg(unix)]
#[tokio::test]
async fn fallback_report_written_when_child_leaves_none() {
    let cwd = tmp("fallback");
    let script = "exit 3";
    let l = launcher(script, 8, 4);
    let out = run_single(&l, &agent_fixture(), "t", &cwd, None, None, None).await;
    assert!(out.is_error);
    let dir = cwd
        .join(".nanopi/agents")
        .join(l.registry.run_id())
        .join("a1");
    let report = std::fs::read_to_string(dir.join("report.md")).unwrap();
    assert_eq!(
        crate::agent::brief::front_matter_get(&report, "state").as_deref(),
        Some("failed")
    );
    assert!(out.content.contains(&report) || out.content.contains("report.md"));
    let _ = std::fs::remove_dir_all(&cwd);
}

#[cfg(unix)]
#[tokio::test]
async fn fallback_report_not_overwritten_when_child_writes_one() {
    let cwd = tmp("fallback-keep");
    let script = format!("echo MINE > \"$(dirname \"$4\")/report.md\"; echo '{OK_ENV}'");
    let l = launcher(&script, 8, 4);
    let out = run_single(&l, &agent_fixture(), "t", &cwd, None, None, None).await;
    assert!(!out.is_error);
    let dir = cwd
        .join(".nanopi/agents")
        .join(l.registry.run_id())
        .join("a1");
    let report = std::fs::read_to_string(dir.join("report.md")).unwrap();
    assert!(report.contains("MINE"), "{report}");
    let _ = std::fs::remove_dir_all(&cwd);
}

#[cfg(unix)]
#[tokio::test]
async fn brief_front_matter_and_index_after_dispatch() {
    let cwd = tmp("frontmatter");
    let l = launcher(&format!("echo '{OK_ENV}'"), 8, 4);
    let out = run_single(&l, &agent_fixture(), "t", &cwd, None, None, None).await;
    assert!(!out.is_error, "{}", out.content);
    let run_dir = cwd.join(".nanopi/agents").join(l.registry.run_id());
    let brief = std::fs::read_to_string(run_dir.join("a1").join("brief.md")).unwrap();
    assert_eq!(
        crate::agent::brief::front_matter_get(&brief, "state").as_deref(),
        Some("done")
    );
    assert_eq!(
        crate::agent::brief::front_matter_get(&brief, "parent").as_deref(),
        Some(l.registry.run_id())
    );
    let index = std::fs::read_to_string(run_dir.join("index.md")).unwrap();
    assert!(index.contains("a1"));
    let _ = std::fs::remove_dir_all(&cwd);
}

#[cfg(unix)]
#[tokio::test]
async fn dispatch_registers_gitignore_entry() {
    let cwd = tmp("gitignore");
    std::fs::create_dir_all(cwd.join(".git")).unwrap();
    let l = launcher(&format!("echo '{OK_ENV}'"), 8, 4);
    let out = run_single(&l, &agent_fixture(), "t", &cwd, None, None, None).await;
    assert!(!out.is_error, "{}", out.content);
    let gi = std::fs::read_to_string(cwd.join(".gitignore")).unwrap_or_default();
    assert!(gi.contains(".nanopi/agents"), "{gi}");
    let _ = std::fs::remove_dir_all(&cwd);
}

/// WR-03: a broader existing ignore line (e.g. `.nanopi/`) already
/// covers a more specific entry (`.nanopi/worktrees/`) — don't
/// append a redundant, more-specific line on top of it.
#[test]
fn ensure_gitignore_entry_skips_when_prefix_dir_already_ignored() {
    let dir = tmp("gitignore-prefix");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".gitignore"), ".nanopi/\n").unwrap();
    ensure_gitignore_entry(&dir, ".nanopi/worktrees/");
    let gi = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
    assert_eq!(
        gi, ".nanopi/\n",
        "should not append a redundant entry: {gi}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sibling directories must not false-positive on a naive prefix
/// check (e.g. `.nanopi-old/` must not be treated as covering
/// `.nanopi/worktrees/`).
#[test]
fn ensure_gitignore_entry_does_not_false_positive_on_sibling_prefix() {
    let dir = tmp("gitignore-sibling");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".gitignore"), ".nanopi-old/\n").unwrap();
    ensure_gitignore_entry(&dir, ".nanopi/worktrees/");
    let gi = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
    assert!(gi.contains(".nanopi/worktrees/"), "{gi}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// D-04/D-05: a dispatch whose inline `tools`/`model` fail validation
/// is rejected in-band before any spawn — no agent dir is reserved.
#[cfg(unix)]
#[tokio::test]
async fn invalid_inline_override_fails_before_spawn() {
    let cwd = tmp("novspawn");
    let l = launcher(&format!("echo '{OK_ENV}'"), 8, 4);
    let item = AgentItem {
        agent: None,
        task: "t".into(),
        cwd: None,
        role: None,
        tools: Some(vec!["nope".into()]),
        model: None,
        description: None,
        isolation: None,
        name: None,
        scope: Vec::new(),
        supersedes: None,
        plan: test_plan(),
    };
    let out = run_item(&l, &item, &item.task, AgentScope::Project, &cwd).await;
    assert!(out.is_error);
    assert!(
        out.content.contains("unknown or denied tool"),
        "{}",
        out.content
    );
    let run_dir = cwd.join(".nanopi/agents").join(l.registry.run_id());
    assert!(!run_dir.exists(), "no agent dir should have been reserved");

    let item = AgentItem {
        agent: None,
        task: "t".into(),
        cwd: None,
        role: None,
        tools: None,
        model: Some("no-such-model-xyz".into()),
        description: None,
        isolation: None,
        name: None,
        scope: Vec::new(),
        supersedes: None,
        plan: test_plan(),
    };
    let out = run_item(&l, &item, &item.task, AgentScope::Project, &cwd).await;
    assert!(out.is_error);
    assert!(out.content.contains("unknown model"), "{}", out.content);
    assert!(!run_dir.exists(), "no agent dir should have been reserved");
    let _ = std::fs::remove_dir_all(&cwd);
}

// ── Plan 04-05: worktree isolation wiring ──

#[cfg(unix)]
fn tmp_repo(tag: &str) -> PathBuf {
    let d = tmp(tag);
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&d)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q"]);
    run(&["config", "user.name", "nanopi-test"]);
    run(&["config", "user.email", "nanopi-test@example.com"]);
    std::fs::write(d.join("README.md"), "init\n").unwrap();
    run(&["add", "-A"]);
    run(&["commit", "-q", "-m", "init"]);
    d
}

#[cfg(unix)]
#[test]
fn o6_continuation_uses_the_original_worktree_or_refuses() {
    let cwd = tmp_repo("o6-cont-worktree");
    let l = launcher("exit 0", 8, 4);
    let first = prepare_run(
        &l,
        &agent_fixture(),
        "task",
        &cwd,
        None,
        None,
        Some("worktree"),
    )
    .unwrap();
    let wt = first.worktree.as_ref().unwrap();
    let again = prepare_continue(&l, &first.id, &first.dir, &cwd).unwrap();
    assert_eq!(
        again.command.as_std().get_current_dir(),
        Some(wt.path.as_path())
    );
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(&wt.path)
        .args(["checkout", "-q", "--detach"])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(prepare_continue(&l, &first.id, &first.dir, &cwd).is_err());
    std::fs::remove_dir_all(&cwd).unwrap();
}

/// ISO-02/D-11: with direct access to `prepare_run`/`run_body` we can
/// dirty the main tree *after* the worktree's base is captured but
/// *before* `finish()`'s merge attempt — reproducing a real
/// concurrent-edit conflict deterministically (the window isn't
/// reachable from a black-box integration test). The merge is
/// aborted, the worktree and branch are kept (nothing lost), and the
/// report/brief carry CONFLICT text rather than a blocking gate.
#[tokio::test]
async fn worktree_merge_conflict_aborts_and_keeps_branch() {
    let repo = tmp_repo("wtconflict");
    let script = "echo 'worktree change' > README.md; echo '{OK_ENV}'".replace("{OK_ENV}", OK_ENV);
    let l = launcher(&script, 8, 4);

    let prepared = prepare_run(
        &l,
        &agent_fixture(),
        "t",
        &repo,
        None,
        None,
        Some("worktree"),
    )
    .expect("prepare_run should create the worktree");
    let wt = prepared.worktree.clone().expect("worktree created");

    // Diverge the main tree on the same file *after* the worktree's
    // base was captured, so the subsequent merge genuinely conflicts.
    std::fs::write(repo.join("README.md"), "main change\n").unwrap();
    let run = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .expect("spawn git")
    };
    assert!(run(&["add", "-A"]).status.success());
    assert!(run(&["commit", "-q", "-m", "main edit"]).status.success());

    let out = run_body(&l.registry, prepared).await;
    assert!(!out.is_error, "{}", out.content);

    let dir = repo
        .join(".nanopi/agents")
        .join(l.registry.run_id())
        .join("a1");
    let report = std::fs::read_to_string(dir.join("report.md")).unwrap();
    assert!(report.contains("CONFLICT"), "{report}");
    let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap();
    assert_eq!(
        crate::agent::brief::front_matter_get(&brief, "worktree_outcome").as_deref(),
        Some("conflict")
    );
    assert!(wt.path.exists(), "conflicted worktree should be kept");
    let branch_list = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .arg("branch")
        .arg("--list")
        .arg(&wt.branch)
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&branch_list.stdout)
            .trim()
            .is_empty(),
        "branch should be kept"
    );

    let _ = std::fs::remove_dir_all(&repo);
}

fn scoped(name: &str, scope: &[&str]) -> AgentItem {
    let mut it = parse_item(
        &with_contract(json!({"task": "t", "name": name})),
        "tasks[0]",
    )
    .unwrap();
    it.scope = scope.iter().map(|s| s.to_string()).collect();
    it
}

#[test]
fn m5_scope_parses_and_rejects_bad_shapes() {
    let it = parse_item(
        &with_contract(json!({"task": "t", "scope": ["src/a/**", "README.md"]})),
        "tasks[0]",
    )
    .unwrap();
    assert_eq!(it.scope, vec!["src/a/**", "README.md"]);
    assert!(parse_item(
        &with_contract(json!({"task": "t", "scope": "src/**"})),
        "tasks[0]"
    )
    .unwrap_err()
    .contains("tasks[0].scope"));
    assert!(parse_item(
        &with_contract(json!({"task": "t", "scope": [""]})),
        "tasks[0]"
    )
    .is_err());
    assert!(parse_item(
        &with_contract(json!({"task": "t", "scope": [1]})),
        "tasks[0]"
    )
    .is_err());
    let props =
        &AgentTool::default().spec().parameters["properties"]["tasks"]["items"]["properties"];
    assert_eq!(props["scope"]["type"], "array");
    assert_eq!(props["isolation"]["enum"], json!(["worktree"]));
    assert!(with_scope_note("do it", &["src/a/**".into()]).contains("Write scope: `src/a/**`"));
    assert_eq!(with_scope_note("do it", &[]), "do it");
}

#[test]
fn m5_scope_overlap_is_a_pairwise_soft_warning() {
    assert!(scopes_overlap("src/a/**", "src/a/x.rs"));
    assert!(scopes_overlap("src/**", "src/b/**"));
    assert!(scopes_overlap("src/a", "src/a/x.rs"));
    assert!(scopes_overlap("./src/foo*", "src/foobar.rs"));
    assert!(scopes_overlap("**/*.rs", "src/x.rs"));
    assert!(!scopes_overlap("src/a/**", "src/b/**"));
    assert!(!scopes_overlap("src/a.rs", "src/ab.rs"));
    assert!(!scopes_overlap("src/a/**", "docs/**"));
    let items = vec![
        scoped("Ada", &["src/net/**"]),
        scoped("Bo", &["src/ui/**"]),
        scoped("Cy", &["src/net/http.rs"]),
        scoped("Di", &[]),
    ];
    let w = scope_overlap_warnings(&items);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(
        w[0].contains("Ada") && w[0].contains("Cy") && w[0].contains("chain"),
        "{}",
        w[0]
    );
}

#[test]
fn o5_auto_worktree_requires_isolation_only_for_parallel_writers() {
    let on = MergePolicy {
        auto_worktree: true,
        ..Default::default()
    };
    let mut items = vec![scoped("A", &[]), scoped("B", &[]), scoped("R", &[])];
    items[1].tools = Some(vec!["Bash_tool".into()]);
    items[2].tools = Some(vec!["read".into(), "grep".into()]);
    assert!(apply_auto_worktree(&MergePolicy::default(), &mut items).is_none());
    assert!(items.iter().all(|i| i.isolation.is_none()));
    let note = apply_auto_worktree(&on, &mut items).expect("note");
    assert!(note.contains("2 parallel write task"), "{note}");
    assert_eq!(
        items
            .iter()
            .map(|i| i.isolation.is_some())
            .collect::<Vec<_>>(),
        [true, true, false]
    );
    let mut single = vec![scoped("A", &[]), items[2].clone()];
    assert!(apply_auto_worktree(&on, &mut single).is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn o5_requested_worktrees_refuse_dispatch_without_isolation() {
    let plain = tempfile::tempdir().unwrap();
    let unborn = tempfile::tempdir().unwrap();
    assert!(std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(unborn.path())
        .status()
        .unwrap()
        .success());
    let marker = plain.path().join("child-started");
    let script = format!("touch '{}'; echo '{OK_ENV}'", marker.display());
    let mut l = launcher(&script, 1, 1);
    l.spec.merge.auto_worktree = true;
    for cwd in [plain.path(), unborn.path()] {
        let out = run_single(&l, &agent_fixture(), "t", cwd, None, None, Some("worktree")).await;
        assert!(
            out.is_error && out.content.contains("not dispatched"),
            "{}",
            out.content
        );
        assert!(!marker.exists());
    }
    let items = vec![scoped("A", &[]), scoped("B", &[])];
    let out = run_parallel(&l, items, AgentScope::User, plain.path()).await;
    assert!(
        out.is_error && out.content.matches("not dispatched").count() == 2,
        "{}",
        out.content
    );
    assert!(!marker.exists());

    // A failed reservation/creation must not consume the only live slot.
    let out = run_single(&l, &agent_fixture(), "t", plain.path(), None, None, None).await;
    assert!(!out.is_error && marker.exists(), "{}", out.content);
}

#[cfg(unix)]
#[tokio::test]
async fn o5_worktree_requirement_with_git_missing() {
    // Isolate PATH changes from other tests by rerunning just this test.
    const CHILD: &str = "NANOPI_TEST_O5_NO_GIT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let repo = tmp_repo("o5-no-git");
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tool::agent::tests::o5_worktree_requirement_with_git_missing",
            ])
            .env(CHILD, "1")
            .env("PATH", "")
            .current_dir(&repo)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&repo);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        return;
    }
    let cwd = std::env::current_dir().unwrap();
    assert!(cwd.join(".git").is_dir());
    let l = launcher("exit 99", 1, 1);
    let out = run_single(
        &l,
        &agent_fixture(),
        "t",
        &cwd,
        None,
        None,
        Some("worktree"),
    )
    .await;
    assert!(
        out.is_error
            && out.content.contains("Git is unavailable")
            && out.content.contains("not dispatched"),
        "{}",
        out.content
    );
}

#[cfg(unix)]
#[tokio::test]
async fn o7_queue_execution_and_cancellation_are_distinct() {
    let cwd = tempfile::tempdir().unwrap();
    let l = launcher(&format!("sleep 0.05; echo '{OK_ENV}'"), 2, 1);
    let permit = l.registry.acquire_run().await;
    let prepared = prepare_run(&l, &agent_fixture(), "task", cwd.path(), None, None, None).unwrap();
    let dir = prepared.dir.clone();
    let run = run_body(&l.registry, prepared);
    tokio::pin!(run);
    // The queue clock starts inside the first poll, after run_body's setup
    // I/O. Poll once (a zero timeout polls the inner future first) so the
    // clock is running, then hold the permit for a measured 40 ms. Timing
    // the outer timeout instead raced the setup time under load.
    assert!(tokio::time::timeout(Duration::ZERO, &mut run)
        .await
        .is_err());
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(l.registry.snapshot()[0].state, AgentState::Queued);
    drop(permit);
    let out = run.await;
    assert!(!out.is_error, "{}", out.content);
    let meta = out.metadata.unwrap();
    let timings = LifecycleTimings::load(&dir);
    assert!(timings.queue_ms.unwrap() >= 40);
    assert!(timings.execution_ms.unwrap() >= 50);
    assert_eq!(meta["timings"], json!(timings));
    assert!(meta["timings"].get("merge_ms").is_none());

    let _permit = l.registry.acquire_run().await;
    let prepared = prepare_run(&l, &agent_fixture(), "task", cwd.path(), None, None, None).unwrap();
    let dir = prepared.dir.clone();
    // Boxed, not `tokio::pin!`: dropping it must drop the future itself,
    // which is what stops the queued run and publishes its timings.
    let mut run = Box::pin(run_body(&l.registry, prepared));
    assert!(tokio::time::timeout(Duration::ZERO, &mut run)
        .await
        .is_err());
    tokio::time::sleep(Duration::from_millis(40)).await;
    drop(run);
    let timings = LifecycleTimings::load(&dir);
    assert!(timings.queue_ms.unwrap() >= 40);
    assert_eq!(timings.execution_ms, None);
    assert_eq!(l.registry.snapshot()[1].state, AgentState::Stopped);
}

#[cfg(unix)]
#[tokio::test]
async fn o7_batch_times_premerge_and_shared_verification_separately() {
    let repo = tmp_repo("o7-timing");
    let script =
        "echo x > \"file-$NANOPI_AGENT_ID.txt\"; echo '{OK_ENV}'".replace("{OK_ENV}", OK_ENV);
    let mut l = launcher(&script, 8, 4);
    l.spec.merge = MergePolicy {
        premerge_command: Some("sleep 0.08; test ! -f file-a2.txt".into()),
        postbatch_command: Some("sleep 0.08; exit 3".into()),
        auto_worktree: true,
        ..Default::default()
    };
    let items = vec![scoped("A", &[]), scoped("B", &[])];
    let out = run_parallel(&l, items, AgentScope::User, &repo).await;
    assert!(
        out.is_error && out.content.contains("verify_failed"),
        "{}",
        out.content
    );
    let meta = out.metadata.unwrap();
    let shared = meta["postbatch_verify_ms"].as_u64().unwrap();
    assert!(shared >= 80);
    assert!(meta["batch_elapsed_ms"].as_u64().unwrap() >= shared + 80);
    for (entry, item) in l
        .registry
        .snapshot()
        .iter()
        .zip(meta["tasks"].as_array().unwrap())
    {
        let timings = LifecycleTimings::load(&entry.dir);
        assert!(timings.premerge_verify_ms.unwrap() >= 80);
        assert!(timings.merge_ms.is_some());
        assert_eq!(
            timings.postbatch_verify_ms,
            (entry.id == "a1").then_some(shared)
        );
        assert_eq!(
            item["timings"]["premerge_verify_ms"],
            json!(timings.premerge_verify_ms)
        );
        assert!(item["timings"].get("postbatch_verify_ms").is_none());
    }
    let _ = std::fs::remove_dir_all(&repo);
}

#[cfg(unix)]
#[tokio::test]
async fn o4_split_checks_gate_individual_merges_and_report_integration_failure() {
    let repo = tmp_repo("o4checks");
    let checks = tempfile::tempdir().unwrap();
    let log = checks.path().join("checks.log");
    let script =
        "echo x > \"file-$NANOPI_AGENT_ID.txt\"; echo '{OK_ENV}'".replace("{OK_ENV}", OK_ENV);
    let mut l = launcher(&script, 8, 4);
    let cfg: crate::config::Config = toml::from_str(&format!(
        r#"
[orchestrator]
preference = "economy"
[workers]
auto_worktree = true
[verify]
command = "exit 99"
premerge_command = "echo premerge >> '{}'; test ! -f file-a2.txt"
postbatch_command = "echo postbatch >> '{}'; test -f file-a1.txt && echo integrated >&2; exit 3"
"#,
        log.display(),
        log.display()
    ))
    .unwrap();
    let (_, store, _, ep) = crate::worker_routing::tests::fixture();
    l.spec.configure(checks.path(), store, &cfg, ep);
    let out = run_parallel(
        &l,
        vec![scoped("A", &[]), scoped("B", &[])],
        AgentScope::User,
        &repo,
    )
    .await;
    assert!(
        out.content.contains("verify_failed") && out.content.contains("was NOT merged"),
        "{}",
        out.content
    );
    // Economy: the batch defers to the repo's integration round.
    assert!(
        out.content
            .contains("integration verify after 1 merge(s): deferred (Economy)"),
        "{}",
        out.content
    );
    assert_eq!(out.metadata.unwrap()["integration_verify"], "deferred");
    let line = fast_report(&l.registry, &mut String::new(), 20).await;
    assert!(line.contains("after 1 merge(s) (a1): FAILED"), "{line}");
    assert!(
        line.contains("already merged; no rollback was performed") && line.contains("integrated"),
        "{line}"
    );
    assert!(repo.join("file-a1.txt").exists());
    assert!(!repo.join("file-a2.txt").exists());
    assert_eq!(
        std::fs::read_to_string(log).unwrap(),
        "premerge\npremerge\npostbatch\n"
    );
    let brief = repo
        .join(".nanopi/agents")
        .join(l.registry.run_id())
        .join("a1/brief.md");
    assert!(std::fs::read_to_string(brief)
        .unwrap()
        .contains("run only targeted checks relevant to this brief"));
    let _ = std::fs::remove_dir_all(&repo);
}

/// A launcher whose profile prefers Economy, configured from `extra` TOML.
#[cfg(unix)]
fn fast_launcher(script: &str, home: &Path, extra: &str) -> Launcher {
    let mut l = launcher(script, 8, 4);
    let cfg: crate::config::Config =
        toml::from_str(&format!("[orchestrator]\npreference = \"fast\"\n{extra}")).unwrap();
    let (_, store, _, ep) = crate::worker_routing::tests::fixture();
    l.spec.configure(home, store, &cfg, ep);
    l
}

/// Drain the outbox into `seen` until an Economy round report shows up.
#[cfg(unix)]
async fn fast_report(reg: &AgentRegistry, seen: &mut String, secs: u64) -> String {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(r) = reg.take_reports() {
            seen.push_str(&r);
            seen.push('\n');
        }
        if let Some(line) = seen.lines().find(|l| l.contains("Economy round]")) {
            return line.to_string();
        }
        assert!(
            Instant::now() < deadline,
            "no Economy round report; outbox so far:\n{seen}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(unix)]
async fn wait_file(path: &Path, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
fn git_restore(repo: &Path, file: &str) {
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["checkout", "-q", file])
        .status()
        .unwrap()
        .success();
    assert!(ok);
}

/// Economy: the post-batch check waits for every Economy worker on the repo,
/// including an independent background dispatch still running after a
/// parallel batch merged, then runs exactly once on the final tree.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_round_spans_background_and_parallel_dispatches_and_checks_once() {
    let repo = tmp_repo("fast-round");
    let checks = tempfile::tempdir().unwrap();
    let (log, gate) = (checks.path().join("checks.log"), checks.path().join("gate"));
    let script = format!(
        "echo x > \"file-$NANOPI_AGENT_ID.txt\"; if [ \"$NANOPI_AGENT_ID\" = a1 ]; then \
         while [ ! -f '{}' ]; do sleep 0.05; done; fi; echo '{OK_ENV}'",
        gate.display()
    );
    let l = fast_launcher(
        &script,
        checks.path(),
        &format!(
            "[verify]\npostbatch_command = '''ls file-*.txt | wc -l | tr -d ' ' >> '{}' '''\n",
            log.display()
        ),
    );
    let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
    let ctx = ToolContext { cwd: repo.clone() };

    let bg = tool
        .execute(
            with_contract(json!({"task": "slow", "background": true, "isolation": "worktree"})),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!bg.is_error, "{}", bg.content);
    let out = tool
        .execute(
            with_contract(json!({"tasks": [
        {"task": "a", "isolation": "worktree"}, {"task": "b", "isolation": "worktree"}]})),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content
            .contains("integration verify after 2 merge(s): deferred (Economy)"),
        "{}",
        out.content
    );
    assert_eq!(
        out.metadata.as_ref().unwrap()["integration_verify"],
        "deferred"
    );
    assert!(repo.join("file-a2.txt").exists() && repo.join("file-a3.txt").exists());

    // a1 is still running: the round is open, nothing has been checked.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let mut seen = l.registry.take_reports().unwrap_or_default();
    assert!(!log.exists() && !seen.contains("Economy round"), "{seen}");

    std::fs::write(&gate, "").unwrap();
    l.registry.wait_background().await;
    let line = fast_report(&l.registry, &mut seen, 20).await;
    assert!(
        line.contains("after 3 merge(s)") && line.contains(": passed"),
        "{line}"
    );
    for id in ["a1", "a2", "a3"] {
        assert!(line.contains(id), "{line}");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "3\n",
        "one check, on the final tree"
    );
    let shared = LifecycleTimings::load(
        &repo
            .join(".nanopi/agents")
            .join(l.registry.run_id())
            .join("a1"),
    );
    assert!(shared.postbatch_verify_ms.is_some());
    let _ = std::fs::remove_dir_all(&repo);
}

/// Economy: a chain defers like a parallel batch (no second check of its own).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_chain_defers_to_one_round_check() {
    let repo = tmp_repo("fast-chain");
    let checks = tempfile::tempdir().unwrap();
    let log = checks.path().join("checks.log");
    let script = format!("echo x > \"file-$NANOPI_AGENT_ID.txt\"; echo '{OK_ENV}'");
    let l = fast_launcher(
        &script,
        checks.path(),
        &format!(
            "[verify]\npostbatch_command = '''echo check >> '{}' '''\n",
            log.display()
        ),
    );
    let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
    let out = tool.execute(with_contract(json!({"chain": [
        {"task": "a", "isolation": "worktree"}, {"task": "b {previous}", "isolation": "worktree"}]})),
        &ToolContext { cwd: repo.clone() }).await.unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains("deferred (Economy)")
            && !out.content.contains("integration verify on"),
        "{}",
        out.content
    );
    let line = fast_report(&l.registry, &mut String::new(), 20).await;
    assert!(line.contains("after 2 merge(s) (a1, a2): passed"), "{line}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "check\n");
    let _ = std::fs::remove_dir_all(&repo);
}

/// Economy: the round check holds no merge lock. A manual merge that lands
/// while it runs supersedes that result; the check reruns on the final
/// tree, and only that result is reported. A failure leaves the merges.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_round_rechecks_when_a_merge_lands_during_the_check() {
    let repo = tmp_repo("fast-recheck");
    let checks = tempfile::tempdir().unwrap();
    let (log, started, release) = (
        checks.path().join("checks.log"),
        checks.path().join("started"),
        checks.path().join("release"),
    );
    let script = format!("echo x > \"file-$NANOPI_AGENT_ID.txt\"; echo '{OK_ENV}'");
    let l = fast_launcher(&script, checks.path(), &format!(
        "[workers]\nmerge_wait_minutes = 0\n[verify]\npostbatch_command = '''n=$(ls file-*.txt | wc -l | tr -d ' '); \
         echo $n >> '{}'; touch '{}'; while [ ! -f '{}' ]; do sleep 0.05; done; test $n -lt 2 '''\n",
        log.display(), started.display(), release.display()));
    let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
    let ctx = ToolContext { cwd: repo.clone() };
    let single = with_contract(json!({"task": "t", "isolation": "worktree"}));

    // a1 cannot merge into a dirty main tree and no waiter retries it.
    std::fs::write(repo.join("README.md"), "user is editing\n").unwrap();
    let out = tool.execute(single.clone(), &ctx).await.unwrap();
    assert_eq!(
        out.metadata.as_ref().unwrap()["worktree_outcome"],
        "pending"
    );
    git_restore(&repo, "README.md");

    // a2 merges; the round settles and the check starts.
    let out = tool.execute(single.clone(), &ctx).await.unwrap();
    assert_eq!(out.metadata.as_ref().unwrap()["worktree_outcome"], "merged");
    wait_file(&started, 20).await;

    // `/agents merge a1` while the check runs: not blocked by it.
    let (reg, spec) = (l.registry.clone(), l.spec.clone());
    let merged = tokio::task::spawn_blocking(move || merge_agent_with(&reg, &spec, "a1"))
        .await
        .unwrap()
        .unwrap();
    assert!(merged.contains("merged"), "{merged}");
    assert!(!release.exists());
    std::fs::write(&release, "").unwrap();

    let mut seen = String::new();
    let line = fast_report(&l.registry, &mut seen, 20).await;
    assert!(line.contains("after 2 merge(s) (a2, a1): FAILED — changes were already merged; no rollback was performed"), "{line}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    if let Some(r) = l.registry.take_reports() {
        seen.push_str(&r);
    }
    // The first run (1 file, would pass) is reported as interim only.
    let interim = seen
        .lines()
        .find(|l| l.contains("Economy round superseded]"))
        .expect(&seen);
    assert!(
        interim.contains("interim result after 1 merge(s) (a2): passed")
            && interim.contains("NOT final")
            && interim.contains("1 merge(s) (a1) landed during the check"),
        "{interim}"
    );
    assert_eq!(seen.matches("Economy round]").count(), 1, "{seen}");
    assert_eq!(
        seen.matches("Economy round superseded]").count(),
        1,
        "{seen}"
    );
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "1\n2\n");
    assert!(repo.join("file-a1.txt").exists() && repo.join("file-a2.txt").exists());

    // A later manual merge after the round settled starts a new round.
    std::fs::remove_file(&started).unwrap();
    std::fs::write(repo.join("README.md"), "editing again\n").unwrap();
    let out = tool.execute(single, &ctx).await.unwrap();
    assert_eq!(
        out.metadata.as_ref().unwrap()["worktree_outcome"],
        "pending"
    );
    git_restore(&repo, "README.md");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!started.exists(), "nothing landed, so no check");
    let (reg, spec) = (l.registry.clone(), l.spec.clone());
    tokio::task::spawn_blocking(move || merge_agent_with(&reg, &spec, "a3"))
        .await
        .unwrap()
        .unwrap();
    let line = fast_report(&l.registry, &mut String::new(), 20).await;
    assert!(line.contains("after 1 merge(s) (a3): FAILED"), "{line}");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "1\n2\n3\n");
    let _ = std::fs::remove_dir_all(&repo);
}

/// Economy: an unisolated write-capable worker joins the round; a change it
/// makes in the main tree (tracked edit, further edit to an already
/// modified file, new or rewritten untracked file) is detected from the
/// Git state before and after it, and triggers the check. No change,
/// or a read-only worker, does not.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_round_checks_direct_edits_by_unisolated_writers() {
    let repo = tmp_repo("fast-direct");
    let checks = tempfile::tempdir().unwrap();
    let log = checks.path().join("checks.log");
    let script = format!(
        "case \"$NANOPI_AGENT_ID\" in a1|a3|a4) echo edit >> README.md;; \
         a5) echo new > notes.txt;; a6) echo rewritten > notes.txt;; esac; echo '{OK_ENV}'"
    );
    let l = fast_launcher(
        &script,
        checks.path(),
        &format!(
            "[verify]\npostbatch_command = '''echo check >> '{}' '''\n",
            log.display()
        ),
    );
    let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
    let ctx = ToolContext { cwd: repo.clone() };
    let quiet = |what: &str| {
        std::thread::sleep(Duration::from_millis(300));
        let reports = l.registry.take_reports().unwrap_or_default();
        assert!(!reports.contains("Economy round"), "{what}: {reports}");
    };

    // a1 is read-only by its allowlist: not watched, even though it wrote.
    let out = tool
        .execute(with_contract(json!({"task": "t", "tools": ["read"]})), &ctx)
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    quiet("read-only worker");
    // a2 may write but changes nothing.
    tool.execute(with_contract(json!({"task": "t"})), &ctx)
        .await
        .unwrap();
    quiet("unchanged tree");
    let mut checks_run = 0;
    for (id, what) in [
        ("a3", "tracked edit"),
        ("a4", "further edit to a modified file"),
        ("a5", "new untracked file"),
        ("a6", "rewritten untracked file"),
    ] {
        tool.execute(with_contract(json!({"task": "t"})), &ctx)
            .await
            .unwrap();
        let line = fast_report(&l.registry, &mut String::new(), 20).await;
        assert!(
            line.contains(&format!(
                "after 0 merge(s) and 1 direct change(s) ({id}): passed"
            )),
            "{what}: {line}"
        );
        checks_run += 1;
    }
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "check\n".repeat(checks_run)
    );
    let _ = std::fs::remove_dir_all(&repo);
}

/// Economy: an automatic pending merge keeps the round open; the check
/// runs only after the waiter lands it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_round_waits_for_pending_merge_waiter() {
    let repo = tmp_repo("fast-pending");
    let checks = tempfile::tempdir().unwrap();
    let log = checks.path().join("checks.log");
    let script = format!("echo x > \"file-$NANOPI_AGENT_ID.txt\"; echo '{OK_ENV}'");
    let l = fast_launcher(&script, checks.path(), &format!(
        "[workers]\nmerge_wait_minutes = 1\n[verify]\npostbatch_command = '''ls file-*.txt >> '{}' '''\n", log.display()));
    let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
    std::fs::write(repo.join("README.md"), "user is editing\n").unwrap();
    let out = tool
        .execute(
            with_contract(json!({"task": "t", "isolation": "worktree"})),
            &ToolContext { cwd: repo.clone() },
        )
        .await
        .unwrap();
    assert_eq!(
        out.metadata.as_ref().unwrap()["worktree_outcome"],
        "pending"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!log.exists());
    git_restore(&repo, "README.md");
    let line = fast_report(&l.registry, &mut String::new(), 45).await;
    assert!(line.contains("after 1 merge(s) (a1): passed"), "{line}");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "file-a1.txt\n");
    let _ = std::fs::remove_dir_all(&repo);
}

/// M5 end to end through the tool: two parallel worktree writers both
/// merge (serialized), the integration verify runs on the main tree.
/// A failing per-worktree verify keeps the branch and tells the
/// orchestrator `verify_failed`.
#[cfg(unix)]
#[tokio::test]
async fn m5_parallel_worktrees_merge_then_verify_on_main_tree() {
    let repo = tmp_repo("m5par");
    // The child writes a file named after its agent id.
    let script =
        "echo x > \"file-$NANOPI_AGENT_ID.txt\"; echo '{OK_ENV}'".replace("{OK_ENV}", OK_ENV);
    let mut l = launcher(&script, 8, 4);
    l.spec.merge = MergePolicy {
        verify: Some(
            "ls file-*.txt > /dev/null && touch .verified-$(ls file-*.txt | wc -l | tr -d ' ')"
                .into(),
        ),
        auto_worktree: true,
        ..Default::default()
    };
    let items = vec![scoped("A", &["file-a1.txt"]), scoped("B", &["file-a2.txt"])];
    let out = run_parallel(&l, items, AgentScope::User, &repo).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content
            .contains("auto_worktree: required isolation for 2"),
        "{}",
        out.content
    );
    assert!(
        out.content
            .contains("integration verify on main tree after 2 merge(s): passed"),
        "{}",
        out.content
    );
    assert!(repo.join("file-a1.txt").exists() && repo.join("file-a2.txt").exists());
    // Verify in each worktree saw 1 file; on the main tree, 2.
    assert!(repo.join(".verified-2").exists());

    // Now a verify that always fails: nothing lands.
    l.spec.merge.verify = Some("echo nope >&2; exit 1".into());
    let item = scoped("C", &[]);
    let task = item.task.clone();
    let mut item = item;
    item.isolation = Some("worktree".into());
    let out = run_item(&l, &item, &task, AgentScope::User, &repo).await;
    assert!(out.content.contains("verify_failed"), "{}", out.content);
    assert_eq!(
        out.metadata.as_ref().unwrap()["worktree_outcome"],
        "verify_failed"
    );
    assert!(!repo.join("file-a3.txt").exists());
    let dir = repo
        .join(".nanopi/agents")
        .join(l.registry.run_id())
        .join("a3");
    assert!(std::fs::read_to_string(dir.join("report.md"))
        .unwrap()
        .contains("VERIFY FAILED"));

    // `/agents merge` with a passing verify lands the kept branch.
    l.spec.merge.verify = None;
    let (_, wt) = check_mergeable(&l.registry, "a3").unwrap();
    let line = {
        let out = crate::worktree::retry(&wt, "a3", &l.spec.merge.options());
        record_worktree_outcome(&dir, &wt, &out, None);
        wt.report_line(&out)
    };
    assert!(line.contains("merged"), "{line}");
    assert!(repo.join("file-a3.txt").exists());
    assert!(check_mergeable(&l.registry, "a3")
        .unwrap_err()
        .contains("merged"));
    assert!(check_mergeable(&l.registry, "a1")
        .unwrap_err()
        .contains("merged"));
    let _ = std::fs::remove_dir_all(&repo);
}

/// M5: a dirty main tree no longer counts as a conflict: the run is
/// recorded `pending` (no waiter when the window is zero).
#[cfg(unix)]
#[tokio::test]
async fn m5_dirty_main_tree_records_pending() {
    let repo = tmp_repo("m5pend");
    let script = "echo 'worktree change' > other.txt; echo '{OK_ENV}'".replace("{OK_ENV}", OK_ENV);
    let l = launcher(&script, 8, 4);
    let prepared = prepare_run(
        &l,
        &agent_fixture(),
        "t",
        &repo,
        None,
        None,
        Some("worktree"),
    )
    .unwrap();
    std::fs::write(repo.join("README.md"), "user is editing\n").unwrap();
    let out = run_body(&l.registry, prepared).await;
    assert_eq!(
        out.metadata.as_ref().unwrap()["worktree_outcome"],
        "pending"
    );
    let dir = repo
        .join(".nanopi/agents")
        .join(l.registry.run_id())
        .join("a1");
    assert!(std::fs::read_to_string(dir.join("report.md"))
        .unwrap()
        .contains("PENDING"));
    assert_eq!(
        std::fs::read_to_string(repo.join("README.md")).unwrap(),
        "user is editing\n"
    );
    assert!(!repo.join("other.txt").exists());
    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn m5_resolve_brief_stays_in_the_worktree() {
    let wt =
        crate::worktree::from_front_matter("/r/.nanopi/worktrees/x-a4", "nanopi/x/a4").unwrap();
    let b = resolve_brief(
        &wt,
        "main",
        "CONFLICT (content): README.md",
        Some("cargo test -q"),
    );
    assert!(b.contains("git merge main") && b.contains("/r/.nanopi/worktrees/x-a4"));
    assert!(b.contains("never edit") && b.contains("cargo test -q") && b.contains("README.md"));
}

/// ISO-02: an agent stopped mid-run (the dispatch future dropped,
/// `StateGuard`'s Drop path) still finishes its worktree — partial
/// work is committed and kept/merged, never silently discarded.
#[tokio::test]
async fn stopped_agent_still_finishes_worktree() {
    let repo = tmp_repo("wtstop");
    let script = "echo feature > feature.txt; sleep 300";
    let l = launcher(script, 8, 4);
    let prepared = prepare_run(
        &l,
        &agent_fixture(),
        "t",
        &repo,
        None,
        None,
        Some("worktree"),
    )
    .expect("prepare_run should create the worktree");
    let wt = prepared.worktree.clone().expect("worktree created");
    let reg = l.registry.clone();

    let handle = tokio::spawn(async move { run_body(&reg, prepared).await });
    // Give the shell time to write feature.txt before cancelling.
    for _ in 0..50 {
        if wt.path.join("feature.txt").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    handle.abort();
    let _ = handle.await;

    // StateGuard::drop hands the blocking worktree finish off to
    // `spawn_blocking` (WR-01) rather than running it synchronously,
    // so give it a moment to complete on the blocking pool, then
    // assert the outcome landed.
    let dir = repo
        .join(".nanopi/agents")
        .join(l.registry.run_id())
        .join("a1");
    for _ in 0..50 {
        if dir.join("report.md").exists()
            && std::fs::read_to_string(dir.join("report.md"))
                .map(|t| t.contains("worktree:"))
                .unwrap_or(false)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let report = std::fs::read_to_string(dir.join("report.md")).unwrap();
    assert!(report.contains("worktree:"), "{report}");
    // Either removed (if the write hadn't landed yet) or merged —
    // never left dangling without being recorded.
    assert!(!wt.path.exists() || report.contains("merged") || report.contains("CONFLICT"));

    let _ = std::fs::remove_dir_all(&repo);
}

fn names(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn child_env_removals_are_the_referenced_names_less_what_a_child_needs() {
    let sets = vec![("NANOPI_AGENT_ID".to_string(), "a1".to_string())];
    assert_eq!(
        child_env_removals(&names(&["GATEWAY_TOKEN", "OTHER_SECRET"]), &sets),
        names(&["GATEWAY_TOKEN", "OTHER_SECRET"])
    );
    // Kept even when referenced: what the child cannot run without,
    // the provider key, and everything NANOPI_*.
    assert!(child_env_removals(
        &names(&[
            "PATH",
            "HOME",
            "TMPDIR",
            "OPENAI_API_KEY",
            "NANOPI_HOME",
            "NANOPI_RUN_ID"
        ]),
        &sets
    )
    .is_empty());
    // Something `build_child_env` sets itself is not removed first.
    let sets = vec![("SHARED".to_string(), "v".to_string())];
    assert!(child_env_removals(&names(&["SHARED"]), &sets).is_empty());
    assert!(child_env_removals(&[], &sets).is_empty());
}

/// The child's environment as the parent's spawn leaves it: every
/// variable the loaded `mcp.json` references is gone, the rest is
/// inherited, for both the first spawn and a `send_message`
/// continuation. The child is a fake `sh` that dumps `env`.
#[cfg(unix)]
mod child_env_hygiene {
    use super::*;

    /// Appends a marker and its whole environment on every run.
    const DUMP: &str = r#"d="$(dirname "$4")"; { echo "--run--"; env; } >> "$d/env.log"; echo '{"session_id":"s","model":"m","finish_reason":"stop","duration_ms":1,"usage":{},"messages":[{"role":"assistant","content":"DONE"}],"status":"completed"}'"#;

    /// One entry per run: the variable names and values it saw.
    fn runs(cwd: &Path, l: &Launcher) -> Vec<std::collections::BTreeMap<String, String>> {
        let log = cwd
            .join(".nanopi/agents")
            .join(l.registry.run_id())
            .join("a1/env.log");
        std::fs::read_to_string(log)
            .unwrap()
            .split("--run--\n")
            .skip(1)
            .map(|run| {
                run.lines()
                    .filter_map(|l| l.split_once('='))
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect()
            })
            .collect()
    }

    #[tokio::test]
    async fn a_variable_mcp_json_references_is_not_inherited_by_a_child() {
        // Names unique to this test: the process environment is
        // shared with every other test, and the recorded set is
        // process-wide and only grows.
        const IN_HEADER: &str = "GATEWAY_TOKEN_TEST_hdr_5e1c";
        const IN_URL: &str = "GATEWAY_HOST_TEST_url_5e1c";
        const IN_SKIPPED: &str = "GATEWAY_TOKEN_TEST_skipped_5e1c";
        const UNREFERENCED: &str = "NOT_IN_MCP_JSON_TEST_5e1c";
        const SECRET: &str = "SECRET-5e1c-value";
        std::env::set_var(IN_HEADER, SECRET);
        std::env::set_var(IN_URL, "127.0.0.1");
        std::env::set_var(IN_SKIPPED, SECRET);
        std::env::set_var(UNREFERENCED, "plain");

        let cwd = tmp("env-hygiene");
        let mcp_json = cwd.join("mcp.json");
        std::fs::write(
            &mcp_json,
            format!(
                r#"{{"mcpServers": {{
                    "gw": {{"url": "http://${{{IN_URL}}}:9/mcp",
                            "headers": {{"Authorization": "Bearer ${{{IN_HEADER}}}"}}}},
                    "bad": {{"command": "x", "url": "http://127.0.0.1:9/",
                             "headers": {{"X": "${{{IN_SKIPPED}}}"}}}}
                }}}}"#
            ),
        )
        .unwrap();
        let loaded = crate::mcp::config::load(&mcp_json);
        assert_eq!(loaded.servers.len(), 1, "{:?}", loaded.diagnostics);
        assert_eq!(loaded.skipped.len(), 1, "a skipped server still counts");

        let l = launcher(DUMP, 8, 4);
        let out = run_single(&l, &agent_fixture(), "t", &cwd, None, None, None).await;
        assert!(!out.is_error, "{}", out.content);

        l.registry.reactivate("a1").unwrap();
        let again = prepare_continue(
            &l,
            "a1",
            &cwd.join(".nanopi/agents")
                .join(l.registry.run_id())
                .join("a1"),
            &cwd,
        )
        .unwrap();
        let out = run_body(&l.registry, again).await;
        assert!(!out.is_error, "{}", out.content);

        let seen = runs(&cwd, &l);
        assert_eq!(
            seen.len(),
            2,
            "the dispatch and the send_message continuation"
        );
        for (which, env) in ["dispatch", "continuation"].iter().zip(&seen) {
            for gone in [IN_HEADER, IN_URL, IN_SKIPPED] {
                assert!(
                    !env.contains_key(gone),
                    "{which}: {gone} leaked into the child"
                );
            }
            assert!(
                !env.values().any(|v| v == SECRET),
                "{which}: the secret's value is in the child's environment"
            );
            // Not a cleared environment.
            assert!(env.contains_key("PATH"), "{which}: PATH");
            if std::env::var_os("HOME").is_some() {
                assert!(env.contains_key("HOME"), "{which}: HOME");
            }
            assert_eq!(
                env.get(UNREFERENCED).map(String::as_str),
                Some("plain"),
                "{which}"
            );
            assert_eq!(
                env.get("NANOPI_AGENT_ID").map(String::as_str),
                Some("a1"),
                "{which}"
            );
        }
        let _ = std::fs::remove_dir_all(&cwd);
    }
}

/// A continued agent must keep the `--tools` restriction it was
/// dispatched with. `send_message` re-spawns the child, and a respawn
/// that forgets the list silently widens the agent to the default set.
#[cfg(unix)]
mod continuation_tools {
    use super::*;

    /// Records its argv and exits at once.
    fn logging_script() -> String {
        format!(
            r#"d="$(dirname "$4")"; echo "$*" >> "$d/argv.log";
            printf '{{"type":"session","version":2,"id":"s","timestamp":"now","cwd":"%s","model":"M","base_url":"U"}}\n' "$PWD" > "$6";
            echo '{OK_ENV}'"#
        )
    }

    fn dir(l: &Launcher, cwd: &Path, id: &str) -> PathBuf {
        cwd.join(".nanopi/agents")
            .join(l.registry.run_id())
            .join(id)
    }

    fn with_tools(tools: Option<Vec<&str>>) -> AgentConfig {
        AgentConfig {
            tools: tools.map(|t| t.into_iter().map(String::from).collect()),
            ..agent_fixture()
        }
    }

    fn argv_of(prepared: &PreparedRun) -> Vec<String> {
        prepared
            .command
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// The value after `--tools`, if the flag is there at all.
    fn tools_flag(argv: &[String]) -> Option<String> {
        argv.iter()
            .position(|a| a == "--tools")
            .map(|i| argv[i + 1].clone())
    }

    /// What `send_message` does to a finished agent, minus the
    /// process-wide launcher it cannot be given.
    fn continue_it(l: &Launcher, cwd: &Path, id: &str) -> PreparedRun {
        l.registry.reactivate(id).ok();
        prepare_continue(l, id, &dir(l, cwd, id), cwd).unwrap()
    }

    /// Another process of the same run: same agent dirs on disk,
    /// nothing in memory.
    fn later_process(l: &Launcher) -> Launcher {
        Launcher {
            registry: AgentRegistry::with_run_id(
                &crate::config::AgentConfig::default(),
                l.registry.run_id().to_string(),
            ),
            spec: l.spec.clone(),
            program: l.program.clone(),
        }
    }

    #[tokio::test]
    async fn a_continuation_keeps_the_restriction_the_agent_was_dispatched_with() {
        let cwd = tmp("cont-restricted");
        let l = launcher(&logging_script(), 8, 4);
        let agent = with_tools(Some(vec!["read", "grep"]));
        let out = run_single(&l, &agent, "t", &cwd, None, None, None).await;
        assert!(!out.is_error, "{}", out.content);

        let again = continue_it(&l, &cwd, "a1");
        assert_eq!(tools_flag(&argv_of(&again)).as_deref(), Some("read,grep"));
        let out = run_body(&l.registry, again).await;
        assert!(!out.is_error, "{}", out.content);

        let argv = std::fs::read_to_string(dir(&l, &cwd, "a1").join("argv.log")).unwrap();
        let runs: Vec<&str> = argv.lines().collect();
        assert_eq!(runs.len(), 2, "{argv}");
        for r in &runs {
            assert!(
                r.contains("--tools read,grep"),
                "every run keeps the restriction: {r}"
            );
        }
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// The same, for a process that was not the one that dispatched:
    /// nothing in memory, so the restriction has to come off disk.
    #[tokio::test]
    async fn an_agent_adopted_from_an_earlier_process_keeps_its_restriction() {
        let cwd = tmp("cont-adopted");
        let first = launcher(&logging_script(), 8, 4);
        let agent = with_tools(Some(vec!["read", "grep"]));
        run_single(&first, &agent, "t", &cwd, None, None, None).await;

        let second = later_process(&first);
        assert_eq!(second.registry.recorded_agent_tools("a1"), None);
        let again = continue_it(&second, &cwd, "a1");
        assert_eq!(tools_flag(&argv_of(&again)).as_deref(), Some("read,grep"));
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// No restriction in, no restriction out — in this process and the
    /// next, and without anything being reported as lost.
    #[tokio::test]
    async fn an_unrestricted_agent_continues_unrestricted() {
        let cwd = tmp("cont-open");
        let first = launcher(&logging_script(), 8, 4);
        run_single(&first, &with_tools(None), "t", &cwd, None, None, None).await;

        let same = continue_it(&first, &cwd, "a1");
        assert_eq!(tools_flag(&argv_of(&same)), None);
        let later = continue_it(&later_process(&first), &cwd, "a1");
        assert_eq!(tools_flag(&argv_of(&later)), None);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn o6_adopted_tools_fail_closed() {
        let cwd = tmp("cont-o6-tools");
        let first = launcher(&logging_script(), 8, 4);
        let agent = with_tools(Some(vec!["read", "mcp__fake__echo"]));
        run_single(&first, &agent, "t", &cwd, None, None, None).await;
        let d = dir(&first, &cwd, "a1");
        let later = later_process(&first);
        let blocked = || prepare_continue(&later, "a1", &d, &cwd).err().unwrap();
        assert!(blocked().contains("MCP grants do not carry over"));
        std::fs::write(d.join(TOOLS_RECORD), r#"{"tools":[]}"#).unwrap();
        assert!(blocked().contains("tool privileges cannot be confirmed"));
        std::fs::remove_file(d.join(TOOLS_RECORD)).unwrap();
        assert!(blocked().contains("tool privileges cannot be confirmed"));
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Within the dispatching process the parent's memory wins, so an
    /// agent that rewrites its own record gains nothing.
    #[tokio::test]
    async fn what_an_agent_writes_into_its_records_does_not_widen_its_own_process_continuation() {
        let cwd = tmp("cont-forged");
        let l = launcher(&logging_script(), 8, 4);
        run_single(
            &l,
            &with_tools(Some(vec!["read"])),
            "t",
            &cwd,
            None,
            None,
            None,
        )
        .await;
        let d = dir(&l, &cwd, "a1");
        std::fs::write(d.join(TOOLS_RECORD), r#"{"tools":["bash"]}"#).unwrap();
        let brief = std::fs::read_to_string(d.join("brief.md")).unwrap();
        std::fs::write(
            d.join("brief.md"),
            brief.replace("tools: read", "tools: (all)"),
        )
        .unwrap();

        let again = continue_it(&l, &cwd, "a1");
        assert_eq!(tools_flag(&argv_of(&again)).as_deref(), Some("read"));
        let _ = std::fs::remove_dir_all(&cwd);
    }
}

/// The parent's side of MCP for agents: a real channel in front of a
/// real (fake) server, and children that are `sh` scripts.
#[cfg(unix)]
mod mcp_grants {
    use super::*;
    use crate::mcp::ipc::{IpcClient, IpcError, IpcServer};
    use crate::mcp::manager::{testing::fake_server, ManagerOptions, McpManager};
    use std::time::Instant;

    const TOOL: &str = "mcp__fake__echo";

    /// Records its argv, announces itself, then waits for a release
    /// file in its own agent dir — long enough for the test to look.
    fn waiting_script() -> String {
        format!(
            "d=\"$(dirname \"$4\")\"; echo \"$*\" >> \"$d/argv.log\"; touch \"$d/started\"; \
             while [ ! -f \"$d/release\" ]; do sleep 0.01; done; echo '{OK_ENV}'"
        )
    }

    struct World {
        manager: McpManager,
        server: Arc<IpcServer>,
        cwd: PathBuf,
        l: Launcher,
    }

    impl World {
        async fn new(tag: &str) -> Self {
            let cwd = tmp(tag);
            let cfg = fake_server("fake", "", &["echo"]);
            let manager = McpManager::connect(vec![cfg], ManagerOptions::default()).await;
            assert_eq!(manager.tool_count(), 1, "{:?}", manager.status());
            let server = IpcServer::start_in(&cwd, &manager).expect("channel");
            let l = launcher(&waiting_script(), 8, 4);
            Self {
                manager,
                server,
                cwd,
                l,
            }
        }

        fn agent(&self) -> AgentConfig {
            AgentConfig {
                tools: Some(vec!["read".into(), TOOL.into()]),
                ..agent_fixture()
            }
        }

        fn dir(&self, id: &str) -> PathBuf {
            self.cwd
                .join(".nanopi/agents")
                .join(self.l.registry.run_id())
                .join(id)
        }

        /// Run `prepared` to completion on its own task, with this
        /// world's channel in front of it.
        fn run(&self, mut prepared: PreparedRun) -> tokio::task::JoinHandle<ToolOutput> {
            prepared.mcp.server = Some(Arc::clone(&self.server));
            let reg = Arc::clone(&self.l.registry);
            tokio::spawn(async move { run_body(&reg, prepared).await })
        }

        async fn finish(self) {
            self.server.shutdown();
            self.manager.shutdown().await;
            let _ = std::fs::remove_dir_all(&self.cwd);
        }
    }

    /// Wait on the fact, not a clock; the deadline only fires when
    /// something is genuinely broken.
    async fn until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !cond() {
            assert!(Instant::now() < deadline, "never saw: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn granted(w: &World, id: &str) -> Option<Vec<String>> {
        w.server.granted_tools(id)
    }

    /// One run, start to finish: granted before the child exists,
    /// bound to the child's pid, revoked when it ends.
    async fn one_run(w: &World, id: &str, prepared: PreparedRun) -> ToolOutput {
        let dir = w.dir(id);
        let _ = std::fs::remove_file(dir.join("started"));
        let _ = std::fs::remove_file(dir.join("release"));
        let run = w.run(prepared);

        until("the child to start", || dir.join("started").exists()).await;
        // The child is up, so the grant must already be there: it was
        // made before the spawn, not after.
        assert_eq!(
            granted(w, id),
            Some(vec![TOOL.to_string()]),
            "grant before spawn"
        );

        // The grant is bound to the spawned process: this test
        // process is not that process, so it cannot use the id.
        match IpcClient::connect(w.server.socket_path(), id).await {
            Err(IpcError::Refused(_)) => {}
            Ok(_) => {
                panic!("a stranger connected as {id}: the grant was not bound to the child's pid")
            }
            Err(e) => panic!("unexpected: {e}"),
        }

        std::fs::write(dir.join("release"), "").unwrap();
        let out = run.await.expect("run_body");
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(granted(w, id), None, "revoked once the agent ended");
        out
    }

    #[tokio::test]
    async fn a_dispatched_agent_is_granted_before_spawn_and_revoked_when_it_ends() {
        let w = World::new("grant-basic").await;
        let prepared = prepare_run(&w.l, &w.agent(), "t", &w.cwd, None, None, None).unwrap();
        one_run(&w, "a1", prepared).await;

        let argv = std::fs::read_to_string(w.dir("a1").join("argv.log")).unwrap();
        assert!(argv.contains(&format!("--tools read,{TOOL}")), "{argv}");
        w.finish().await;
    }

    /// The continuation that used to lose MCP silently: the agent is
    /// spawned a second time and needs a fresh grant *and* the same
    /// `--tools`.
    #[tokio::test]
    async fn a_continued_agent_gets_a_fresh_grant_and_its_tools() {
        let w = World::new("grant-continue").await;
        let prepared = prepare_run(&w.l, &w.agent(), "t", &w.cwd, None, None, None).unwrap();
        one_run(&w, "a1", prepared).await;
        assert_eq!(granted(&w, "a1"), None);

        // What `send_message` does for a finished agent.
        w.l.registry.reactivate("a1").unwrap();
        assert!(prepare_continue(&w.l, "a1", &w.dir("a1"), &w.cwd)
            .err()
            .unwrap()
            .contains("MCP grants are unavailable"));
        let again =
            prepare_continue_with_channel(&w.l, "a1", &w.dir("a1"), None, Some(w.server.clone()))
                .unwrap();
        assert_eq!(again.mcp.tools, vec![TOOL.to_string()]);
        one_run(&w, "a1", again).await;

        let argv = std::fs::read_to_string(w.dir("a1").join("argv.log")).unwrap();
        let runs: Vec<&str> = argv.lines().collect();
        assert_eq!(runs.len(), 2, "{argv}");
        assert!(
            runs[1].contains(&format!("--tools read,{TOOL}")),
            "the continued child must be launched with its tools, or it has no proxies: {}",
            runs[1]
        );
        w.finish().await;
    }

    /// A continued agent that never had MCP tools gets no grant, and
    /// the `--tools` restriction it had (see `continuation_tools`).
    #[tokio::test]
    async fn continuing_an_agent_without_mcp_tools_grants_nothing() {
        let w = World::new("grant-none").await;
        let plain = agent_fixture();
        let prepared = prepare_run(&w.l, &plain, "t", &w.cwd, None, None, None).unwrap();
        assert!(prepared.mcp.tools.is_empty());
        drop(prepared);
        w.l.registry.reactivate("a1").ok();
        let again = prepare_continue(&w.l, "a1", &w.dir("a1"), &w.cwd).unwrap();
        assert!(again.mcp.tools.is_empty());
        let args: Vec<String> = again
            .command
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let i = args
            .iter()
            .position(|a| a == "--tools")
            .expect("restriction kept");
        assert_eq!(args[i + 1], "read,grep", "{args:?}");
        w.finish().await;
    }

    /// What an agent could do by editing its own `brief.md`: nothing.
    /// The record a continuation reads is the parent's memory.
    #[tokio::test]
    async fn a_continuation_ignores_the_tools_an_agent_wrote_into_its_brief() {
        let w = World::new("grant-forged").await;
        let plain = agent_fixture();
        let prepared = prepare_run(&w.l, &plain, "t", &w.cwd, None, None, None).unwrap();
        drop(prepared);
        let brief = w.dir("a1").join("brief.md");
        let text = std::fs::read_to_string(&brief).unwrap();
        std::fs::write(
            &brief,
            text.replace("tools: read, grep", &format!("tools: read, {TOOL}")),
        )
        .unwrap();
        w.l.registry.reactivate("a1").ok();
        let again = prepare_continue(&w.l, "a1", &w.dir("a1"), &w.cwd).unwrap();
        assert!(again.mcp.tools.is_empty(), "{:?}", again.mcp.tools);
        w.finish().await;
    }

    /// Stopping an agent drops the dispatch future; the grant must go
    /// with it, or a killed agent's id stays usable.
    #[tokio::test]
    async fn a_stopped_agent_is_revoked() {
        let w = World::new("grant-stop").await;
        let prepared = prepare_run(&w.l, &w.agent(), "t", &w.cwd, None, None, None).unwrap();
        let run = w.run(prepared);
        until("the child to start", || {
            w.dir("a1").join("started").exists()
        })
        .await;
        assert!(granted(&w, "a1").is_some());

        run.abort();
        let _ = run.await;
        until("the grant to be revoked", || granted(&w, "a1").is_none()).await;
        w.finish().await;
    }
}

/// Esc in the TUI cancels the orchestrator's turn, which drops the
/// future of the in-flight `agent` tool call. Dispatched agents must
/// survive that. These tests drive the tool exactly as the loop does
/// (the call runs on a task; "Esc" is aborting it) with the registry
/// configured as the TUI configures it.
#[cfg(unix)]
mod esc_survival {
    use super::*;
    use std::time::Instant;

    /// Announces itself, leaves a grandchild (`gc.pid`) in its own agent
    /// dir, then waits for a `release` file before finishing.
    fn held_script() -> String {
        format!(
            "d=\"$(dirname \"$4\")\"; sleep 300 & echo $! > \"$d/gc.pid\"; echo $$ > \"$d/child.pid\"; touch \"$d/started\"; \
             while [ ! -f \"$d/release\" ]; do sleep 0.01; done; kill $!; echo '{OK_ENV}'"
        )
    }

    struct Rig {
        l: Launcher,
        cwd: PathBuf,
    }

    impl Rig {
        fn new(tag: &str) -> Self {
            let l = launcher(&held_script(), 8, 4);
            // What the interactive TUI does at startup.
            l.registry.set_background_default(true);
            l.registry.set_detach_foreground(true);
            Self { l, cwd: tmp(tag) }
        }

        fn dir(&self, id: &str) -> PathBuf {
            self.cwd
                .join(".nanopi/agents")
                .join(self.l.registry.run_id())
                .join(id)
        }

        /// Run one `agent` tool call on its own task.
        fn call(&self, args: Value) -> tokio::task::JoinHandle<Result<ToolOutput, ToolError>> {
            let tool = AgentTool::with_parts(
                self.l.registry.clone(),
                self.l.spec.clone(),
                self.l.program.clone(),
            );
            let cwd = self.cwd.clone();
            tokio::spawn(async move { tool.execute(args, &ToolContext { cwd }).await })
        }

        fn state(&self, id: &str) -> Option<AgentState> {
            self.l
                .registry
                .snapshot()
                .into_iter()
                .find(|e| e.id == id)
                .map(|e| e.state)
        }

        async fn started(&self, id: &str) {
            let f = self.dir(id).join("started");
            until(&format!("{id} to start"), || f.exists()).await;
        }

        fn release(&self, id: &str) {
            std::fs::write(self.dir(id).join("release"), "").unwrap();
        }

        fn grandchild(&self, id: &str) -> i32 {
            std::fs::read_to_string(self.dir(id).join("gc.pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        }

        fn child_pid(&self, id: &str) -> i32 {
            self.l
                .registry
                .snapshot()
                .into_iter()
                .find(|e| e.id == id)
                .and_then(|e| e.pid)
                .expect("child pid recorded") as i32
        }

        /// "Esc": the turn is cancelled, so the tool call's future is dropped.
        async fn esc(h: tokio::task::JoinHandle<Result<ToolOutput, ToolError>>) {
            h.abort();
            let _ = h.await;
        }

        async fn reaped(&self, ids: &[&str]) {
            for id in ids {
                let c = std::fs::read_to_string(self.dir(id).join("child.pid"))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                let g = self.grandchild(id);
                until(&format!("{id}'s process group to be gone"), || {
                    pid_dead(c) && pid_dead(g)
                })
                .await;
            }
        }

        async fn drain(&self) {
            self.l.registry.stop_all();
            self.l.registry.wait_background().await;
            let _ = std::fs::remove_dir_all(&self.cwd);
        }
    }

    async fn until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !cond() {
            assert!(Instant::now() < deadline, "never saw: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn assert_alive(rig: &Rig, ids: &[&str]) {
        for id in ids {
            assert_eq!(
                rig.state(id),
                Some(AgentState::Running),
                "{id} must still be running"
            );
            assert!(!pid_dead(rig.child_pid(id)), "{id}'s child was killed");
            assert!(
                !pid_dead(rig.grandchild(id)),
                "{id}'s grandchild was killed"
            );
        }
    }

    #[tokio::test]
    async fn foreground_single_survives_esc_and_reports_later() {
        let rig = Rig::new("esc-single");
        let call = rig.call(with_contract(json!({"task": "long", "background": false})));
        rig.started("a1").await;
        Rig::esc(call).await;

        assert_alive(&rig, &["a1"]);
        assert!(
            !rig.l.registry.has_pending_reports(),
            "nothing reported while it runs"
        );

        rig.release("a1");
        until("the report to reach the outbox", || {
            rig.l.registry.has_pending_reports()
        })
        .await;
        let text = rig.l.registry.take_reports().unwrap();
        assert!(text.contains("[agent a1 finished: done]"), "{text}");
        assert_eq!(rig.state("a1"), Some(AgentState::Completed));
        rig.reaped(&["a1"]).await;
        rig.drain().await;
    }

    #[tokio::test]
    async fn foreground_parallel_survives_esc_and_reports_later() {
        let rig = Rig::new("esc-par");
        let call = rig.call(with_contract(
            json!({"tasks": [{"task": "one"}, {"task": "two"}], "background": false}),
        ));
        rig.started("a1").await;
        rig.started("a2").await;
        Rig::esc(call).await;

        assert_alive(&rig, &["a1", "a2"]);
        rig.release("a1");
        rig.release("a2");
        // Each item reports on its own; they can arrive batched or not.
        let mut text = String::new();
        until("both reports in the outbox", || {
            if let Some(more) = rig.l.registry.take_reports() {
                text.push_str(&more);
            }
            text.contains("agent a1 finished: done") && text.contains("agent a2 finished: done")
        })
        .await;
        rig.drain().await;
    }

    #[tokio::test]
    async fn foreground_chain_survives_esc_and_later_steps_still_run() {
        let rig = Rig::new("esc-chain");
        let call = rig.call(with_contract(json!({"chain": [{"task": "first"}, {"task": "second after {previous}"}], "background": false})));
        rig.started("a1").await;
        Rig::esc(call).await;

        assert_alive(&rig, &["a1"]);
        rig.release("a1");
        // The chain driver outlived the turn: step 2 starts on its own.
        rig.started("a2").await;
        assert_alive(&rig, &["a2"]);
        assert!(
            !rig.l.registry.has_pending_reports(),
            "the chain has not finished yet"
        );
        rig.release("a2");
        until("the chain's report", || {
            rig.l.registry.has_pending_reports()
        })
        .await;
        let text = rig.l.registry.take_reports().unwrap();
        assert!(text.contains("Step 1") && text.contains("Step 2"), "{text}");
        rig.drain().await;
    }

    /// Collect outbox text until `cond` holds on everything seen so far.
    async fn reports_until(rig: &Rig, what: &str, cond: impl Fn(&str) -> bool) -> String {
        let mut text = String::new();
        until(what, || {
            if let Some(more) = rig.l.registry.take_reports() {
                text.push_str(&more);
                text.push_str("\n\n");
            }
            cond(&text)
        })
        .await;
        text
    }

    async fn returns_fast(call: tokio::task::JoinHandle<Result<ToolOutput, ToolError>>) -> Value {
        let out = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("a background dispatch must return at once")
            .unwrap()
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        serde_json::from_str(&out.content).unwrap()
    }

    /// TUI default: a parallel call returns at once with one id per
    /// task; each agent reports on its own when it finishes.
    #[tokio::test]
    async fn background_parallel_returns_at_once_and_reports_individually() {
        let rig = Rig::new("bg-par");
        let call = rig.call(with_contract(json!({"tasks": [
            {"task": "one", "name": "Curie"}, {"task": "two"}, {"task": "three", "description": "third job"}
        ]})));
        let v = returns_fast(call).await;
        let agents = v["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 3, "{v}");
        let ids: Vec<&str> = agents.iter().map(|a| a["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["a1", "a2", "a3"]);
        assert!(
            agents
                .iter()
                .all(|a| a["name"].as_str().is_some_and(|n| !n.is_empty())),
            "{v}"
        );
        for a in agents {
            assert!(
                matches!(a["state"].as_str(), Some("queued" | "running")),
                "{a}"
            );
            assert!(a["archive_path"].as_str().is_some(), "{a}");
        }
        for id in ids.iter() {
            rig.started(id).await;
        }
        assert!(!rig.l.registry.has_pending_reports());
        rig.release("a2");
        let text = reports_until(&rig, "a2's report", |t| {
            t.contains("[agent a2 finished: done]")
        })
        .await;
        assert!(
            !text.contains("a1 finished") && !text.contains("a3 finished"),
            "{text}"
        );
        assert_alive(&rig, &["a1", "a3"]);
        rig.release("a1");
        rig.release("a3");
        reports_until(&rig, "the rest", |t| {
            t.contains("a1 finished: done") && t.contains("a3 finished: done")
        })
        .await;
        rig.drain().await;
    }

    /// A background chain returns at once with a chain id; steps run in
    /// order, `{previous}` carries step k's report into step k+1, each
    /// step reports, then one final chain notice.
    #[tokio::test]
    async fn background_chain_returns_at_once_and_runs_steps_in_order() {
        let rig = Rig::new("bg-chain");
        let call = rig.call(with_contract(json!({"chain": [
            {"task": "first", "description": "gather facts"},
            {"task": "second sees: {previous}", "description": "use facts"}
        ]})));
        let v = returns_fast(call).await;
        assert_eq!(v["chain"].as_str(), Some("c1"), "{v}");
        assert_eq!(v["steps"].as_array().unwrap().len(), 2, "{v}");
        rig.started("a1").await;
        assert_eq!(
            rig.l.registry.snapshot().len(),
            1,
            "step 2 waits for step 1"
        );
        // list_agents shows the step not yet started.
        let list = crate::tool::agent_ctl::ListAgentsTool::with_registry(rig.l.registry.clone())
            .execute(
                json!({}),
                &ToolContext {
                    cwd: rig.cwd.clone(),
                },
            )
            .await
            .unwrap();
        let lv: Value = serde_json::from_str(&list.content).unwrap();
        let queued: Vec<&Value> = lv["agents"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["state"] == "queued")
            .collect();
        assert_eq!(queued.len(), 1, "{lv}");
        assert_eq!(queued[0]["description"].as_str(), Some("use facts"), "{lv}");
        assert_eq!(
            queued[0]["chain_step"].as_str(),
            Some("chain step 2/2"),
            "{lv}"
        );
        let a1 = lv["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == "a1")
            .unwrap();
        assert_eq!(a1["chain_step"].as_str(), Some("chain step 1/2"), "{lv}");

        rig.release("a1");
        rig.started("a2").await;
        let brief = std::fs::read_to_string(rig.dir("a2").join("brief.md")).unwrap();
        let report1 = std::fs::read_to_string(rig.dir("a1").join("report.md")).unwrap();
        let body1 = report1
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap()
            .trim()
            .to_string();
        assert!(
            brief.contains("second sees:") && brief.contains(&body1),
            "{{previous}} = step 1's report: {brief}"
        );
        rig.release("a2");
        let text = reports_until(&rig, "the chain notice", |t| {
            t.contains("[chain c1 finished")
        })
        .await;
        let (p1, p2, pc) = (
            text.find("[agent a1 finished: done]"),
            text.find("[agent a2 finished: done]"),
            text.find("[chain c1 finished: done]"),
        );
        assert!(p1.is_some() && p2.is_some() && pc.is_some(), "{text}");
        assert!(p1 < p2 && p2 < pc, "in order: {text}");
        rig.drain().await;
    }

    /// The first step that does not end done ends the chain; later steps
    /// never start.
    #[tokio::test]
    async fn background_chain_stops_at_first_failure() {
        let rig = Rig::new("bg-chain-fail");
        let call = rig.call(with_contract(json!({"chain": [
            {"task": "first"}, {"task": "second", "agent": "no-such-agent-here"}, {"task": "third"}
        ]})));
        returns_fast(call).await;
        rig.started("a1").await;
        rig.release("a1");
        let text = reports_until(&rig, "the chain notice", |t| {
            t.contains("[chain c1 finished")
        })
        .await;
        assert!(
            text.contains("[chain c1 finished: failed at step 2/3"),
            "{text}"
        );
        assert_eq!(rig.l.registry.snapshot().len(), 1, "step 3 never starts");
        let views = rig.l.registry.chain_views();
        assert_eq!(views[2].state, "skipped", "{views:?}");
        rig.drain().await;
    }

    /// stop_agent on the running step stops the chain: the remaining
    /// steps never start and are marked skipped.
    #[tokio::test]
    async fn stop_agent_on_a_background_chain_step_cancels_the_rest() {
        let rig = Rig::new("bg-chain-stop");
        let call = rig.call(with_contract(
            json!({"chain": [{"task": "first"}, {"task": "second"}, {"task": "third"}]}),
        ));
        returns_fast(call).await;
        rig.started("a1").await;
        let tool = crate::tool::agent_ctl::StopAgentTool::with_registry(rig.l.registry.clone());
        let out = tool
            .execute(
                json!({"id": "a1"}),
                &ToolContext {
                    cwd: rig.cwd.clone(),
                },
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let text = reports_until(&rig, "the chain notice", |t| {
            t.contains("[chain c1 finished")
        })
        .await;
        assert!(text.contains("[agent a1 finished: stopped]"), "{text}");
        assert!(
            text.contains("[chain c1 finished: stopped at step 1/3"),
            "{text}"
        );
        assert_eq!(
            rig.l.registry.snapshot().len(),
            1,
            "later steps never start"
        );
        let states: Vec<&str> = rig
            .l
            .registry
            .chain_views()
            .iter()
            .map(|v| v.state)
            .collect();
        assert_eq!(states, ["started", "skipped", "skipped"]);
        rig.reaped(&["a1"]).await;
        rig.drain().await;
    }

    /// The chain id itself can be stopped too.
    #[tokio::test]
    async fn stopping_the_chain_id_stops_the_chain() {
        let rig = Rig::new("bg-chain-stop-id");
        returns_fast(rig.call(with_contract(
            json!({"chain": [{"task": "first"}, {"task": "second"}]}),
        )))
        .await;
        rig.started("a1").await;
        rig.l.registry.stop("c1").unwrap();
        let text = reports_until(&rig, "the chain notice", |t| {
            t.contains("[chain c1 finished")
        })
        .await;
        assert!(text.contains("stopped at step 1/2"), "{text}");
        assert_eq!(rig.l.registry.snapshot().len(), 1);
        assert!(rig.l.registry.stop("c1").is_err(), "already finished");
        rig.drain().await;
    }

    /// What the model reads after Esc interrupts an `agent` call must not
    /// tell it the agents died.
    #[test]
    fn the_cancelled_agent_call_says_the_agents_keep_running() {
        let n = cancelled_call_note_with("agent", true);
        assert!(
            n.contains("NOT stopped") && n.contains("keep running"),
            "{n}"
        );
        // Other tools, and sessions where dispatch is not detached, are as before.
        assert_eq!(
            cancelled_call_note_with("bash", true),
            "[cancelled by user before tool completed]"
        );
        assert_eq!(
            cancelled_call_note_with("agent", false),
            "[cancelled by user before tool completed]"
        );
    }

    #[tokio::test]
    async fn background_true_survives_esc() {
        let rig = Rig::new("esc-bg");
        let call = rig.call(with_contract(json!({"task": "long", "background": true})));
        // The call returns at once; wait for the child, then "Esc".
        rig.started("a1").await;
        Rig::esc(call).await;
        assert_alive(&rig, &["a1"]);
        rig.drain().await;
    }

    /// The model gets the result when it is still there to take it, and
    /// the outbox does not repeat it.
    #[tokio::test]
    async fn an_uncancelled_foreground_call_returns_its_result_and_reports_nothing() {
        let rig = Rig::new("fg-normal");
        let call = rig.call(with_contract(json!({"task": "long", "background": false})));
        rig.started("a1").await;
        rig.release("a1");
        let out = call.await.unwrap().unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(rig.state("a1"), Some(AgentState::Completed));
        assert!(
            !rig.l.registry.has_pending_reports(),
            "result was already returned"
        );
        rig.drain().await;
    }

    /// Outside the TUI a foreground dispatch dies with its caller, as ever.
    #[tokio::test]
    async fn without_the_tui_flag_a_foreground_call_dies_with_its_caller() {
        let rig = Rig::new("fg-nodetach");
        rig.l.registry.set_detach_foreground(false);
        let call = rig.call(with_contract(json!({"task": "long", "background": false})));
        rig.started("a1").await;
        let (child, grandchild) = (rig.child_pid("a1"), rig.grandchild("a1"));
        Rig::esc(call).await;
        assert_eq!(rig.state("a1"), Some(AgentState::Stopped));
        until("the group to die", || {
            pid_dead(child) && pid_dead(grandchild)
        })
        .await;
        rig.drain().await;
    }

    #[tokio::test]
    async fn stop_by_id_after_esc_kills_the_whole_group_and_reports_stopped() {
        let rig = Rig::new("stop-id");
        let call = rig.call(with_contract(json!({"task": "long", "background": false})));
        rig.started("a1").await;
        Rig::esc(call).await;
        assert_alive(&rig, &["a1"]);

        rig.l.registry.stop("a1").unwrap();
        until("the report", || rig.l.registry.has_pending_reports()).await;
        let text = rig.l.registry.take_reports().unwrap();
        assert!(text.contains("[agent a1 finished: stopped]"), "{text}");
        assert_eq!(rig.state("a1"), Some(AgentState::Stopped));
        rig.reaped(&["a1"]).await;
        // Stopping what is already over is a soft error, not a panic.
        assert!(rig
            .l
            .registry
            .stop("a1")
            .unwrap_err()
            .contains("already stopped"));
        assert!(rig
            .l
            .registry
            .stop("a99")
            .unwrap_err()
            .contains("no such agent"));
        rig.drain().await;
    }

    /// The orchestrator's own `stop_agent` stops the agent it names and
    /// returns: it does not sit waiting for every other agent to end.
    #[tokio::test]
    async fn stop_agent_tool_does_not_wait_for_the_others() {
        let rig = Rig::new("stop-tool");
        let call = rig.call(with_contract(
            json!({"tasks": [{"task": "one"}, {"task": "two"}], "background": false}),
        ));
        rig.started("a1").await;
        rig.started("a2").await;
        Rig::esc(call).await;

        let tool = crate::tool::agent_ctl::StopAgentTool::with_registry(rig.l.registry.clone());
        let out = tokio::time::timeout(
            Duration::from_secs(15),
            tool.execute(
                json!({"id": "a1"}),
                &ToolContext {
                    cwd: rig.cwd.clone(),
                },
            ),
        )
        .await
        .expect("stop_agent must return while a2 is still running")
        .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(rig.state("a1"), Some(AgentState::Stopped));
        assert_alive(&rig, &["a2"]);
        rig.drain().await;
    }

    #[tokio::test]
    async fn stop_all_after_esc_stops_every_parallel_agent() {
        let rig = Rig::new("stop-all");
        let call = rig.call(with_contract(
            json!({"tasks": [{"task": "one"}, {"task": "two"}], "background": false}),
        ));
        rig.started("a1").await;
        rig.started("a2").await;
        Rig::esc(call).await;

        let mut stopped = rig.l.registry.stop_all();
        stopped.sort();
        assert_eq!(stopped, vec!["a1".to_string(), "a2".to_string()]);
        rig.reaped(&["a1", "a2"]).await;
        for id in ["a1", "a2"] {
            until("stopped", || rig.state(id) == Some(AgentState::Stopped)).await;
        }
        rig.drain().await;
    }

    /// Stopping the running step of an orphaned chain ends the chain: no
    /// later step is started behind the user's back.
    #[tokio::test]
    async fn stopping_a_chain_step_ends_the_chain() {
        let rig = Rig::new("stop-chain");
        let call = rig.call(with_contract(
            json!({"chain": [{"task": "first"}, {"task": "second"}], "background": false}),
        ));
        rig.started("a1").await;
        Rig::esc(call).await;

        rig.l.registry.stop("a1").unwrap();
        until("the chain's report", || {
            rig.l.registry.has_pending_reports()
        })
        .await;
        let text = rig.l.registry.take_reports().unwrap();
        assert!(text.contains("Chain stopped at step 1"), "{text}");
        assert_eq!(
            rig.l.registry.snapshot().len(),
            1,
            "step 2 must never start"
        );
        rig.reaped(&["a1"]).await;
        rig.drain().await;
    }

    /// While the call is still awaited, stopping returns a stopped
    /// result to it (and so to the model) instead of hanging.
    #[tokio::test]
    async fn stopping_an_awaited_foreground_agent_returns_to_the_caller() {
        let rig = Rig::new("stop-awaited");
        let call = rig.call(with_contract(json!({"task": "long", "background": false})));
        rig.started("a1").await;
        rig.l.registry.stop("a1").unwrap();
        let out = call.await.unwrap().unwrap();
        assert!(
            out.is_error && out.content.contains("stopped"),
            "{}",
            out.content
        );
        assert!(!rig.l.registry.has_pending_reports());
        rig.reaped(&["a1"]).await;
        rig.drain().await;
    }

    /// The quit path sweeps the agents and then refuses new ones, so a
    /// detached chain cannot start a child after the sweep.
    #[tokio::test]
    async fn quit_stops_detached_agents_and_closes_the_door() {
        let rig = Rig::new("quit");
        let call = rig.call(with_contract(
            json!({"chain": [{"task": "first"}, {"task": "second"}], "background": false}),
        ));
        rig.started("a1").await;
        Rig::esc(call).await;
        let (child, grandchild) = (rig.child_pid("a1"), rig.grandchild("a1"));
        rig.l.registry.kill_all();
        until("the group to die", || {
            pid_dead(child) && pid_dead(grandchild)
        })
        .await;
        assert!(rig
            .l
            .registry
            .reserve(&rig.cwd.join(".nanopi/agents"))
            .is_err());
        rig.drain().await;
    }
}

#[test]
fn supersedes_is_an_optional_string_in_every_mode() {
    let it = parse_item(
        &with_contract(json!({"task": "t", "supersedes": " a3 "})),
        "tasks[0]",
    )
    .unwrap();
    assert_eq!(it.supersedes.as_deref(), Some("a3"));
    assert!(parse_item(&with_contract(json!({"task": "t"})), "")
        .unwrap()
        .supersedes
        .is_none());
    assert!(
        parse_item(&with_contract(json!({"task": "t", "supersedes": ""})), "")
            .unwrap()
            .supersedes
            .is_none()
    );
    assert!(parse_item(
        &with_contract(json!({"task": "t", "supersedes": 3})),
        "chain[1]"
    )
    .unwrap_err()
    .contains("chain[1].supersedes"));
    let params = AgentTool::default().spec().parameters;
    for props in [
        &params["properties"],
        &params["properties"]["tasks"]["items"]["properties"],
        &params["properties"]["chain"]["items"]["properties"],
    ] {
        assert_eq!(props["supersedes"]["type"], "string");
    }
}

/// todo-0.19.1 #7: a dispatch pins the session personality into its
/// brief (front matter + evidence paragraph); a later switch in the
/// launcher affects only later dispatches, never a brief already
/// written (nor its continuation). Unset leaves the brief untouched,
/// and the mode never changes WorkPreference or the tool permissions.
#[test]
fn dispatch_pins_personality_and_evidence_into_the_brief() {
    use crate::personality::Personality as P;
    let tmp = tempfile::tempdir().unwrap();
    let mut l = Launcher {
        registry: AgentRegistry::new(&crate::config::AgentConfig::default()),
        spec: ChildLaunchSpec {
            parent: Some(endpoint_fixture("original")),
            ..Default::default()
        },
        program: ChildProgram {
            program: PathBuf::from("true"),
            leading_args: Vec::new(),
        },
    };
    let dispatch = |l: &Launcher| {
        let p = prepare_routed_run(
            l,
            &agent_fixture(),
            "fix the bug",
            tmp.path(),
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .unwrap();
        let brief = std::fs::read_to_string(p.dir.join("brief.md")).unwrap();
        (p, brief)
    };
    let fm = |b: &str| crate::agent::brief::front_matter_get(b, "personality");

    // Unset: no front-matter line, no strategy paragraph.
    let (_, unset) = dispatch(&l);
    assert_eq!(fm(&unset), None);
    assert!(!unset.contains("Personality ("), "{unset}");
    let tools_line = |b: &str| {
        b.lines()
            .find(|l| l.starts_with("tools:"))
            .map(str::to_owned)
    };

    // Efficient: results/blockers recorded, checks merged at the end.
    l.spec.personality = Some(P::Efficient);
    let (eff, eff_brief) = dispatch(&l);
    assert_eq!(fm(&eff_brief).as_deref(), Some("efficient"));
    assert!(eff_brief.contains(crate::personality::brief_strategy(P::Efficient)));
    for needle in [
        "intermediate results and blockers",
        "at the end",
        "fixed for this dispatch",
    ] {
        assert!(eff_brief.contains(needle), "{needle}: {eff_brief}");
    }
    assert!(!eff_brief.contains("Cautious"));

    // Switch AFTER the first dispatch: the next dispatch is Cautious,
    // the already-written Efficient brief is untouched.
    l.spec.personality = Some(P::Cautious);
    let (_, cau_brief) = dispatch(&l);
    assert_eq!(fm(&cau_brief).as_deref(), Some("cautious"));
    for needle in [
        "verifiable evidence",
        "before writing or deleting, verify",
        "scope",
        "backup",
        "A backup is not authorization",
        "permission and confirmation rules still apply",
    ] {
        assert!(cau_brief.contains(needle), "{needle}: {cau_brief}");
    }
    assert_eq!(
        std::fs::read_to_string(eff.dir.join("brief.md")).unwrap(),
        eff_brief,
        "a later switch must not rewrite an already-dispatched brief"
    );
    // A continuation of the Efficient agent keeps its pinned mode.
    prepare_continue(&l, &eff.id, &eff.dir, tmp.path()).unwrap();
    let continued = std::fs::read_to_string(eff.dir.join("brief.md")).unwrap();
    assert_eq!(fm(&continued).as_deref(), Some("efficient"));
    assert!(!continued.contains("Personality (Cautious"));

    // Tools (permissions) are identical across modes; the launcher's
    // routing preference is untouched by setting a personality.
    assert_eq!(tools_line(&unset), tools_line(&eff_brief));
    assert_eq!(tools_line(&unset), tools_line(&cau_brief));
    assert!(l.spec.routing.is_none());
}

/// `auto_launcher`'s roster under `preference` and its routing table, with a
/// stats store already in place (rotation never creates one).
#[cfg(unix)]
fn rotation_launcher(home: &Path, preference: &str, routing: &str, script: &str) -> Launcher {
    let cfg: crate::config::Config = toml::from_str(&format!(
        r#"
[orchestrator]
model = 'alpha/gpt-5.4'
preference = '{preference}'
{routing}
[workers]
pool = ['alpha/gpt-5.4', 'alpha/gpt-5.4-mini', 'beta/org/third', 'gamma/locked']
"#
    ))
    .unwrap();
    let store = crate::account::AccountStore::load_in(home).unwrap();
    let parent = store
        .resolve_profile("default", &cfg, |_| None, Default::default())
        .unwrap();
    let mut l = launcher(script, 32, 4);
    l.spec.configure(home, store, &cfg, parent);
    tools_known(&mut l);
    drop(crate::stats::tool_durations::Store::open(&crate::stats::db_path().unwrap()).unwrap());
    l
}

fn rotation_rows() -> i64 {
    rusqlite::Connection::open(crate::stats::db_path().unwrap())
        .unwrap()
        .query_row("SELECT COUNT(*) FROM rotation_dispatches", [], |r| r.get(0))
        .unwrap()
}

/// Run one Auto-style dispatch and return its archived route, checked
/// against the route the child was launched on.
#[cfg(unix)]
async fn rotated_dispatch(l: &Launcher, cwd: &Path, item: &AgentItem) -> Value {
    let out = run_item(l, item, &item.task, AgentScope::User, cwd).await;
    assert!(!out.is_error, "{}", out.content);
    let meta = out.metadata.unwrap();
    let dir = PathBuf::from(meta["agent_dir"].as_str().unwrap());
    let route: Value =
        serde_json::from_slice(&std::fs::read(dir.join("route.json")).unwrap()).unwrap();
    assert_eq!(meta["route"], route);
    let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap();
    let fm = |key| crate::agent::brief::front_matter_get(&brief, key).unwrap_or_default();
    let launched = format!("{}/{}", fm("account"), meta["model"].as_str().unwrap());
    assert_eq!(route["chosen"].as_str(), Some(launched.as_str()), "{brief}");
    route
}

#[cfg(unix)]
#[tokio::test]
async fn rotation_takes_the_due_dispatch_and_survives_a_restart() {
    let _stats_home = crate::TempNanopiHome::new();
    let (cwd, _) = auto_launcher();
    let routing = "[orchestrator.routing.auto]\nrotation_interval = 3";
    let script = format!("echo '{OK_ENV}'");
    let item = auto_item();
    let mut rotated = Vec::new();
    for _restart in 0..2 {
        let l = rotation_launcher(cwd.path(), "auto", routing, &script);
        for n in 1..=3 {
            let route = rotated_dispatch(&l, cwd.path(), &item).await;
            let r = &route["rotation"];
            assert_eq!(
                (r["count"].as_u64(), r["limit"].as_u64()),
                (Some(n), Some(3))
            );
            assert_eq!(r["idle_hours"], 24);
            if n < 3 {
                assert_eq!(r["outcome"], "ordinary", "{route}");
                assert_eq!(route["chosen"], route["score_leader"]);
            } else {
                assert_eq!(r["outcome"], "new", "{route}");
                assert_ne!(route["chosen"], route["score_leader"]);
                assert!(route["chosen_rank"].as_u64().unwrap() > 1);
                assert!(route["reason"].as_str().unwrap().contains("rotation (new)"));
                rotated.push(route["chosen"].as_str().unwrap().to_string());
            }
        }
    }
    rotated.sort();
    assert_eq!(rotated, ["alpha/gpt-5.4-mini", "beta/org/third"]);
}

/// A real dispatch leaves its answers beside where its outcome will go.
#[cfg(unix)]
#[tokio::test]
async fn a_dispatch_records_its_assessment() {
    let _stats_home = crate::TempNanopiHome::new();
    let (cwd, l) = auto_launcher();
    let prepared = prepare_item(&l, &auto_item(), "t", AgentScope::User, cwd.path())
        .await
        .map_err(|o| o.content)
        .unwrap();
    let path = crate::stats::db_path().unwrap();
    let recorded = || -> rusqlite::Result<String> {
        crate::stats::tool_durations::Store::open(&path)
            .unwrap()
            .conn_for_test()
            .query_row(
                "SELECT run || '/' || agent || ' ' || reason FROM difficulty_records",
                [],
                |r| r.get(0),
            )
    };
    let want = format!("{}/{} fixture", l.registry.run_id(), prepared.id);
    let started = Instant::now();
    while recorded().ok().as_ref() != Some(&want) {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{:?}",
            recorded()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn rotation_ignores_previews_refusals_redos_pins_and_hard_tasks() {
    let _stats_home = crate::TempNanopiHome::new();
    let (cwd, _) = auto_launcher();
    let routing = "[orchestrator.routing.auto]\nrotation_interval = 1";
    let l = rotation_launcher(cwd.path(), "auto", routing, &format!("echo '{OK_ENV}'"));
    let r = l.spec.routing.clone().unwrap();
    let mut diagnostics = crate::agent::brief::RouteDiagnostics::default();
    select_profile_worker(
        &l,
        &r,
        l.spec.parent.as_ref().unwrap(),
        BriefNeeds::new("", ""),
        None,
        Difficulty::Easy.into(),
        None,
        &mut diagnostics,
    )
    .unwrap();
    // Refused after selection: no Git tree to isolate in.
    let mut item = auto_item();
    item.isolation = Some("worktree".into());
    assert!(prepare_item(&l, &item, "t", AgentScope::User, cwd.path())
        .await
        .is_err());
    let mut item = auto_item();
    item.supersedes = Some("a0".into());
    let route = rotated_dispatch(&l, cwd.path(), &item).await;
    assert_eq!(route["rotation"], Value::Null);
    let pinned = AgentConfig {
        model: Some("alpha/gpt-5.4".into()),
        ..agent_fixture()
    };
    let p = prepare_routed_run(
        &l,
        &pinned,
        "t",
        cwd.path(),
        None,
        None,
        None,
        None,
        None,
        true,
    )
    .unwrap();
    assert_eq!(p.route_meta, None);
    assert_eq!(rotation_rows(), 0);
    let mut item = auto_item();
    item.plan = crate::agent::brief::plan_from_value(
        &json!({"goals": [{"goal": "g", "acceptance": "a"}],
            "plan": {"assessment": crate::agent::difficulty::test_assessment(&[]), "steps": (0..12).map(|i| json!({"do": format!("s{i}"), "how": "h", "verify": "v", "goal": 1}))
                .collect::<Vec<_>>()}}),
        "",
    )
    .unwrap();
    assert_eq!(item.plan.difficulty(), Difficulty::Hard);
    let route = rotated_dispatch(&l, cwd.path(), &item).await;
    assert_eq!(route["rotation"]["outcome"], "not_counted", "{route}");
    assert_eq!(route["chosen"], route["score_leader"]);
}

#[cfg(unix)]
#[tokio::test]
async fn rotation_respects_the_economy_ceiling_and_the_off_switch() {
    let _stats_home = crate::TempNanopiHome::new();
    let (cwd, _) = auto_launcher();
    let script = format!("echo '{OK_ENV}'");
    let routing = "[orchestrator.routing.economy]\nrotation_interval = 1";
    let l = rotation_launcher(cwd.path(), "economy", routing, &script);
    let route = rotated_dispatch(&l, cwd.path(), &auto_item()).await;
    assert_eq!(route["score_leader"], "alpha/gpt-5.4-mini", "{route}");
    assert_eq!(route["chosen"], route["score_leader"]);
    let excluded = route["rotation"]["excluded"].to_string();
    assert!(excluded.contains("cost unknown"), "{excluded}");
    assert!(
        excluded.contains("above economy cost ceiling"),
        "{excluded}"
    );
    assert!(route["rotation"]["cost_ceiling"].as_f64().is_some());

    let routing = "[orchestrator.routing]\nidle_rotation = false";
    let l = rotation_launcher(cwd.path(), "auto", routing, &script);
    let before = rotation_rows();
    let route = rotated_dispatch(&l, cwd.path(), &auto_item()).await;
    assert_eq!(route["rotation"]["outcome"], "disabled", "{route}");
    assert_eq!(rotation_rows(), before);
}

/// Concurrent dispatches are counted once each, and a dispatch whose model
/// fails over keeps its original decision without being counted again.
#[cfg(unix)]
#[tokio::test]
async fn rotation_counts_parallel_dispatches_and_failovers_once() {
    let _stats_home = crate::TempNanopiHome::new();
    let (cwd, _) = auto_launcher();
    let routing = "[orchestrator.routing.auto]\nrotation_interval = 3";
    let l = rotation_launcher(cwd.path(), "auto", routing, &format!("echo '{OK_ENV}'"));
    let items = (0..6).map(|_| auto_item()).collect();
    let out = run_parallel(&l, items, AgentScope::User, cwd.path()).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(rotation_rows(), 6);

    let failure = json!({"session_id":"s","model":"m","finish_reason":"error","duration_ms":1,
        "usage":{},"messages":[],"status":"failed","error_kind":"rate_limit","error":"fixture"});
    // A session header alone makes the replay on another model safe.
    let header = json!({"type":"session", "version":2, "id":"s", "timestamp":"now",
        "cwd":"unused", "model":"gpt-5.4", "base_url":"http://127.0.0.1:11/v1"});
    let script = format!(
        "if [ ! -e failed ]; then : > failed; printf '{header}\\n' > \"$6\"; \
         echo '{failure}'; exit 1; fi; echo '{OK_ENV}'"
    );
    let l = rotation_launcher(cwd.path(), "auto", routing, &script);
    let item = auto_item();
    let out = run_item(&l, &item, &item.task, AgentScope::User, cwd.path()).await;
    assert!(!out.is_error, "{}", out.content);
    let meta = out.metadata.unwrap();
    let dir = PathBuf::from(meta["agent_dir"].as_str().unwrap());
    let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap();
    assert_eq!(
        crate::agent::brief::front_matter_get(&brief, "route_previous").as_deref(),
        meta["route"]["chosen"].as_str(),
        "{brief}"
    );
    assert_eq!(rotation_rows(), 7);
}

/// A score leader above Economy's cost ceiling keeps ordinary dispatches but
/// does not use up the rotation of a model within it.
#[cfg(unix)]
#[tokio::test]
async fn an_economy_leader_over_the_ceiling_does_not_take_the_rotation() {
    let _stats_home = crate::TempNanopiHome::new();
    let (cwd, _) = auto_launcher();
    let routing = "[orchestrator.routing.economy]\nrotation_interval = 1\n\
                   weights = [1.0, 0.0, 0.0, 0.0, 0.0]";
    let l = rotation_launcher(cwd.path(), "economy", routing, &format!("echo '{OK_ENV}'"));
    let route = rotated_dispatch(&l, cwd.path(), &auto_item()).await;
    assert_eq!(route["score_leader"], "alpha/gpt-5.4", "{route}");
    assert_eq!(route["rotation"]["outcome"], "new", "{route}");
    assert_eq!(route["chosen"], "alpha/gpt-5.4-mini", "{route}");
}

/// A dispatch refused because its brief cannot be written takes no slot.
#[cfg(unix)]
#[tokio::test]
async fn rotation_does_not_count_a_dispatch_without_a_brief() {
    let _stats_home = crate::TempNanopiHome::new();
    let (cwd, _) = auto_launcher();
    let routing = "[orchestrator.routing.auto]\nrotation_interval = 3";
    let l = rotation_launcher(cwd.path(), "auto", routing, &format!("echo '{OK_ENV}'"));
    let item = auto_item();
    let first = rotated_dispatch(&l, cwd.path(), &item).await;
    assert_eq!(first["rotation"]["count"], 1, "{first}");
    // A directory in the brief's place makes the next agent's write fail.
    let run_dir = l.registry.snapshot()[0].dir.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(run_dir.join("a2").join("brief.md")).unwrap();
    let out = run_item(&l, &item, &item.task, AgentScope::User, cwd.path()).await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("cannot write brief"),
        "{}",
        out.content
    );
    assert_eq!(rotation_rows(), 1);
    let next = rotated_dispatch(&l, cwd.path(), &item).await;
    assert_eq!(next["rotation"]["count"], 2, "{next}");
}

/// If the brief cannot be rewritten for the rotated model, the counted
/// dispatch still runs, on the ordinary pick.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_brief_rewrite_falls_back_to_the_ordinary_pick() {
    let _stats_home = crate::TempNanopiHome::new();
    let (cwd, _) = auto_launcher();
    let routing = "[orchestrator.routing.economy]\nrotation_interval = 1\n\
                   weights = [1.0, 0.0, 0.0, 0.0, 0.0]";
    let l = rotation_launcher(cwd.path(), "economy", routing, &format!("echo '{OK_ENV}'"));
    let brief = crate::paths::project_agents_dir(cwd.path())
        .join(l.registry.run_id())
        .join("a1")
        .join("brief.md");
    // The held lock stops the dispatch between its two brief writes.
    let lock = rusqlite::Connection::open(crate::stats::db_path().unwrap()).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let blocker = std::thread::spawn(move || {
        let started = Instant::now();
        while !brief.is_file() && started.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::fs::remove_file(&brief).unwrap();
        std::fs::create_dir(&brief).unwrap();
        lock.execute_batch("ROLLBACK").unwrap();
    });
    let prepared = prepare_item(&l, &auto_item(), "t", AgentScope::User, cwd.path()).await;
    blocker.join().unwrap();
    let prepared = prepared.map_err(|o| o.content).unwrap();
    assert_eq!(rotation_rows(), 1);
    assert_eq!(prepared.endpoint.unwrap().model, "gpt-5.4");
    assert_eq!(prepared.route_meta.unwrap()["chosen"], "alpha/gpt-5.4");
    let entry = &l.registry.snapshot()[0];
    assert_eq!(entry.route.model.as_deref(), Some("gpt-5.4"));
}

/// A repeated dispatch id reuses the committed model, and the recorded route
/// names the model that is launched.
#[cfg(unix)]
#[tokio::test]
async fn a_replayed_rotation_keeps_route_and_endpoint_together() {
    let _stats_home = crate::TempNanopiHome::new();
    let (cwd, _) = auto_launcher();
    let routing = "[orchestrator.routing.auto]\nrotation_interval = 20";
    let l = rotation_launcher(cwd.path(), "auto", routing, &format!("echo '{OK_ENV}'"));
    let item = auto_item();
    rotated_dispatch(&l, cwd.path(), &item).await;
    let run_dir = l.registry.snapshot()[0].dir.parent().unwrap().to_path_buf();
    rusqlite::Connection::open(crate::stats::db_path().unwrap())
        .unwrap()
        .execute(
            "INSERT INTO rotation_dispatches (dispatch_id, account, model, at)
             VALUES (?1, 'beta', 'org/third', ?2)",
            rusqlite::params![
                run_dir.join("a2").to_string_lossy(),
                chrono::Utc::now().timestamp_millis()
            ],
        )
        .unwrap();
    let route = rotated_dispatch(&l, cwd.path(), &item).await;
    assert_eq!(route["rotation"]["outcome"], "replayed", "{route}");
    assert_eq!(route["chosen"], "beta/org/third", "{route}");
    let entry = &l.registry.snapshot()[1];
    assert_eq!(entry.route.account.as_deref(), Some("beta"));
    assert_eq!(entry.route.model.as_deref(), Some("org/third"));
}

/// Dispatches prepare on an async thread: a locked store must not hold them
/// up for long, and an undecided dispatch is not counted.
#[cfg(unix)]
#[tokio::test]
async fn a_locked_store_delays_a_dispatch_only_briefly() {
    let _stats_home = crate::TempNanopiHome::new();
    let (cwd, _) = auto_launcher();
    let routing = "[orchestrator.routing.auto]\nrotation_interval = 1";
    let l = rotation_launcher(cwd.path(), "auto", routing, &format!("echo '{OK_ENV}'"));
    let lock = rusqlite::Connection::open(crate::stats::db_path().unwrap()).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = Instant::now();
    let prepared = prepare_item(&l, &auto_item(), "t", AgentScope::User, cwd.path()).await;
    let waited = started.elapsed();
    lock.execute_batch("ROLLBACK").unwrap();
    let route = prepared.map_err(|o| o.content).unwrap().route_meta.unwrap();
    assert_eq!(route["rotation"]["outcome"], "unavailable", "{route}");
    assert_eq!(route["chosen"], route["score_leader"]);
    assert!(waited < Duration::from_secs(4), "waited {waited:?}");
    assert_eq!(rotation_rows(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn rotation_never_picks_a_busy_worker() {
    let _stats_home = crate::TempNanopiHome::new();
    let (cwd, _) = auto_launcher();
    let routing = "[orchestrator.routing.auto]\nrotation_interval = 1";
    let l = rotation_launcher(cwd.path(), "auto", routing, &format!("echo '{OK_ENV}'"));
    // The score leader is new too: it takes the first opportunity.
    let first = rotated_dispatch(&l, cwd.path(), &auto_item()).await;
    assert_eq!(first["chosen"], "alpha/gpt-5.4", "{first}");
    // Next in line by score; make it busy.
    let (id, _) = l.registry.reserve(cwd.path()).unwrap();
    let busy = RouteRecord {
        account: Some("beta".into()),
        model: Some("org/third".into()),
        ..Default::default()
    };
    l.registry.record_route(&id, busy, true);
    let route = rotated_dispatch(&l, cwd.path(), &auto_item()).await;
    assert_eq!(route["chosen"], "alpha/gpt-5.4-mini", "{route}");
    let excluded = &route["rotation"]["excluded"];
    // `gamma` has no key, so it was dropped before ranking.
    assert!(
        excluded
            .as_array()
            .unwrap()
            .contains(&json!({"id": "gamma/locked", "reason": "endpoint unavailable"})),
        "{excluded}"
    );
    assert!(
        excluded
            .as_array()
            .unwrap()
            .contains(&json!({"id": "beta/org/third", "reason": "busy"})),
        "{excluded}"
    );
}

#[cfg(unix)]
pub(crate) mod transfer_cases;

#[test]
fn a_declared_hard_one_step_task_never_reaches_an_easy_only_model() {
    use crate::agent::difficulty::Difficulty;
    let plan = crate::agent::brief::plan_from_value(
        &json!({"goals": [{"goal": "g", "acceptance": "a"}],
            "plan": {"difficulty": "hard", "assessment": crate::agent::difficulty::test_assessment(&[]), "steps": [{"do": "review", "how": "h", "verify": "v"}]}}),
        "",
    )
    .unwrap();
    assert_eq!(plan.difficulty(), Difficulty::Hard);
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("accounts.toml"),
        "[accounts.fixture]\nbase_url = \"http://127.0.0.1:1/v1\"\nkey_env = \"X\"\n",
    )
    .unwrap();
    crate::account::AccountStore::set_model_max_difficulty(
        tmp.path(),
        "fixture",
        "small-model",
        Difficulty::Easy,
    )
    .unwrap();
    let mut parent = endpoint_fixture("small-model");
    parent.account_id = "fixture".into();
    let l = Launcher {
        registry: AgentRegistry::new(&crate::config::AgentConfig::default()),
        spec: ChildLaunchSpec {
            parent: Some(parent),
            health_home: Some(tmp.path().to_path_buf()),
            ..Default::default()
        },
        program: ChildProgram {
            program: PathBuf::from("true"),
            leading_args: Vec::new(),
        },
    };
    for agent in [
        agent_fixture(),
        AgentConfig {
            model: Some("small-model".into()),
            ..agent_fixture()
        },
    ] {
        let err = prepare_routed_run(
            &l,
            &agent,
            "task",
            tmp.path(),
            None,
            None,
            None,
            None,
            Some(&plan),
            false,
        )
        .err()
        .expect("refused")
        .content;
        assert!(err.contains("declared hard"), "{err}");
        assert!(!err.contains("declare a lower"), "{err}");
        assert!(
            !err.contains("plan steps") && !err.contains("tasks takes at most"),
            "{err}"
        );
    }
}
