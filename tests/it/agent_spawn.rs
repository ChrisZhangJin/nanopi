//! Integration: the parent supervisor (01-05) spawns the real `nanopi`
//! binary as a child with `build_child_args` / `build_child_env` against a
//! hermetic fake OpenAI endpoint, and the D-03 agent-dir layout lands.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use nanopi::agent::agents::{AgentConfig, AgentSource};
use nanopi::agent_registry::{AgentRegistry, AgentState};
use nanopi::config::AgentConfig as AgentLimits;
use nanopi::tool::agent::{
    build_child_args, build_child_env, run_single, AgentTool, ChildLaunchSpec, ChildProgram,
};
use nanopi::tool::agent_ctl::SendMessageTool;
use nanopi::tool::{Tool, ToolContext};

use crate::common;

/// Point THIS test process's `NANOPI_HOME` at a scratch dir (once per
/// process) and drop `NANOPI_BASE`. The library is linked without
/// `cfg(test)` here, so its `cfg!(test)` write guards are off: an
/// in-process `AgentRegistry` records each finished child's outcome into
/// `stats::db_path()` of the *parent* — the developer's real
/// `~/.nanopi/stats.db` before this existed (rows `fixture/fake-model`
/// whose run ids match these tests' scratch archives). Children get their
/// own home via `env NANOPI_HOME=…`; this covers the parent.
///
/// Returns a shared hold on [`common::env_shared`]: keep it (`let _env = ...`)
/// for the whole test so a test that rewrites the process env (see
/// `profile_tests`) cannot run underneath it.
async fn isolate_parent_home() -> tokio::sync::RwLockReadGuard<'static, ()> {
    let guard = common::env_shared().await;
    isolate_parent_home_once();
    guard
}

fn isolate_parent_home_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let home = std::env::temp_dir().join(format!(
            "nanopi-agent-spawn-parent-home-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&home).unwrap();
        std::env::remove_var("NANOPI_BASE");
        std::env::set_var("NANOPI_HOME", &home);
    });
}

/// `with_contract` from tests/it/common/mod.rs: the minimal goals+plan every
/// dispatch must carry since the goal/step contract (see `parse_item`).
/// Kept here so a fixture that drops the contract fails with a clear
/// panic instead of the tool's "`goals` is required" in-band error.
fn dispatch(args: serde_json::Value) -> serde_json::Value {
    common::with_contract(args)
}

/// Serve the same SSE body to every request (copied from print_mode_e2e).
fn spawn_sse_server(chunks: Vec<String>) -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local_addr").port();
    let mut body = String::new();
    for c in &chunks {
        body.push_str("data: ");
        body.push_str(c);
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut seen = Vec::new();
            let mut byte = [0u8; 1];
            while !seen.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => seen.push(byte[0]),
                }
            }
            let head = String::from_utf8_lossy(&seen).to_ascii_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            let mut req = vec![0u8; len];
            let _ = stream.read_exact(&mut req);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });
    port
}

/// Like [`spawn_sse_server`], but serves a different response to each
/// successive request, so a tool round can be scripted (write call,
/// then the model's final answer). Mirrors `print_mode_e2e.rs`'s helper
/// of the same name.
fn spawn_sse_server_seq(responses: Vec<Vec<String>>) -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local_addr").port();
    let bodies: Vec<String> = responses
        .iter()
        .map(|chunks| {
            let mut body = String::new();
            for c in chunks {
                body.push_str("data: ");
                body.push_str(c);
                body.push_str("\n\n");
            }
            body.push_str("data: [DONE]\n\n");
            body
        })
        .collect();
    std::thread::spawn(move || {
        let mut n = 0usize;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut seen = Vec::new();
            let mut byte = [0u8; 1];
            while !seen.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => seen.push(byte[0]),
                }
            }
            let head = String::from_utf8_lossy(&seen).to_ascii_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            let mut req = vec![0u8; len];
            let _ = stream.read_exact(&mut req);
            let body = &bodies[n.min(bodies.len() - 1)];
            n += 1;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });
    port
}

/// One streamed tool call, in the shape `WireToolCall` expects.
fn tool_call_delta(index: u32, id: &str, name: &str, arguments: &str) -> String {
    format!(
        r#"{{"id":"x","choices":[{{"index":0,"delta":{{"tool_calls":[{{"index":{index},"id":"{id}","type":"function","function":{{"name":"{name}","arguments":{}}}}}]}},"finish_reason":null}}]}}"#,
        serde_json::Value::String(arguments.to_string())
    )
}

fn delta(text: &str) -> String {
    format!(
        r#"{{"id":"x","choices":[{{"index":0,"delta":{{"content":{}}},"finish_reason":null}}]}}"#,
        serde_json::Value::String(text.to_string())
    )
}

fn finish(reason: &str) -> String {
    format!(r#"{{"id":"x","choices":[{{"index":0,"delta":{{}},"finish_reason":"{reason}"}}]}}"#)
}

fn local_launch(port: u16) -> ChildLaunchSpec {
    ChildLaunchSpec {
        parent: Some(nanopi::account::ResolvedEndpoint {
            model: "fake-model".into(),
            base_url: format!("http://127.0.0.1:{port}"),
            api_kind: Some("openai".into()),
            api_key: "not-a-real-key".into(),
            account_id: "fixture".into(),
            provider: None,
            inline_think_tags: None,
            legacy_inline_key: false,
        }),
        limits: nanopi::tool::agent::ChildLimits {
            trust: Some(false),
            timeout: std::time::Duration::from_secs(60),
            ..Default::default()
        },
        // Pin the child's profile. Left unset, `configure_child_env` passes
        // `profile::current()` — read from the *test process's* NANOPI_HOME
        // (the developer's real ~/.nanopi when run without isolation) — to a
        // child whose isolated home has only `default`, and the child exits 2
        // with "NANOPI_PROFILE: no profile `wiz`" before any request.
        profile: Some("default".into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn spawn_real_child() {
    let _env = isolate_parent_home().await;
    let port = spawn_sse_server(vec![delta("- [x] task — CHILD-ANSWER"), finish("stop")]);
    let cwd = std::env::temp_dir().join(format!("nanopi-agent-spawn-{port}"));
    let _ = std::fs::remove_dir_all(&cwd);
    let home = cwd.join("home");
    std::fs::create_dir_all(&home).unwrap();

    let spec = local_launch(port);

    // Contract sanity on the pure builders the launcher uses.
    let argv = build_child_args(&spec.limits, &cwd, &[], spec.parent.as_ref());
    assert!(!argv.iter().any(|a| a.contains("not-a-real-key")));
    let env = build_child_env(spec.parent.as_ref(), "a1");
    assert!(env
        .iter()
        .any(|(k, v)| k == "OPENAI_API_KEY" && v == "not-a-real-key"));

    // Isolate HOME via `env`, then exec the real binary.
    let program = ChildProgram {
        program: PathBuf::from("env"),
        leading_args: vec![
            format!("HOME={}", home.display()),
            format!("NANOPI_HOME={}", home.join(".nanopi").display()),
            common::nanopi_bin().to_string(),
        ],
    };
    let reg = AgentRegistry::new(&AgentLimits::default());
    let tool = AgentTool::with_parts(reg.clone(), spec, program);
    let agent = AgentConfig {
        name: "scout".into(),
        description: "test agent".into(),
        tools: Some(vec!["read".into(), "ls".into()]),
        model: None,
        system_prompt: "You are a scout.".into(),
        source: AgentSource::User,
        file_path: PathBuf::from("/nonexistent/scout.md"),
    };

    let out = run_single(
        &tool.launcher(),
        &agent,
        "SPAWN-TASK",
        &cwd,
        None,
        None,
        None,
    )
    .await;
    assert!(!out.is_error, "child failed: {}", out.content);

    let dir = cwd.join(".nanopi/agents").join(reg.run_id()).join("a1");
    assert!(dir.join("brief.md").is_file(), "brief.md in agent dir");
    assert!(
        dir.join("transcript.jsonl").is_file(),
        "transcript.jsonl in agent dir"
    );
    let report = dir.join("report.md");
    assert!(report.is_file(), "report.md in agent dir");
    let meta = out.metadata.as_ref().unwrap();
    assert_eq!(
        meta["report_path"].as_str().unwrap(),
        report.to_string_lossy()
    );
    assert_eq!(meta["status"], "completed");
    let report_text = std::fs::read_to_string(&report).unwrap();
    assert!(
        out.content.contains(report_text.trim()),
        "result text is report.md"
    );
    let t = std::fs::read_to_string(dir.join("transcript.jsonl")).unwrap();
    assert!(t.contains("SPAWN-TASK"), "{t}");

    let snap = reg.snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].state, AgentState::Completed);
    assert!(
        snap[0].pid.is_none(),
        "a completed worker no longer has a live PID"
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

/// CTL-01/CTL-05: `background: true` returns immediately while the
/// child is still live, then finishes in the background with a
/// report.md and a batched outbox entry once `wait_background` drains.
#[tokio::test]
async fn background_dispatch_does_not_block_caller() {
    let _env = isolate_parent_home().await;
    let port = spawn_sse_server(vec![delta("- [x] task — BG-ANSWER"), finish("stop")]);
    let cwd = std::env::temp_dir().join(format!("nanopi-agent-bg-{port}"));
    let _ = std::fs::remove_dir_all(&cwd);
    let home = cwd.join("home");
    std::fs::create_dir_all(&home).unwrap();

    let spec = local_launch(port);
    let program = ChildProgram {
        program: PathBuf::from("env"),
        leading_args: vec![
            format!("HOME={}", home.display()),
            format!("NANOPI_HOME={}", home.join(".nanopi").display()),
            common::nanopi_bin().to_string(),
        ],
    };
    let reg = AgentRegistry::new(&AgentLimits::default());
    let tool = AgentTool::with_parts(reg.clone(), spec, program);

    let ctx = ToolContext { cwd: cwd.clone() };
    let args = dispatch(serde_json::json!({"task": "BG-TASK", "background": true}));
    let out = tool.execute(args, &ctx).await.expect("in-band dispatch");
    assert!(!out.is_error, "{}", out.content);
    let v: serde_json::Value = serde_json::from_str(&out.content).expect("json envelope");
    let id = v["id"].as_str().expect("id").to_string();
    assert_eq!(id, "a1");
    assert!(
        matches!(v["state"].as_str(), Some("queued") | Some("running")),
        "{v}"
    );
    assert!(v["archive_path"].as_str().unwrap().contains("a1"));

    // The caller gets its turn back immediately: the entry is still
    // non-terminal right after the call returns.
    let snap = reg.snapshot();
    assert_eq!(snap.len(), 1);
    assert!(!snap[0].state.is_terminal(), "must not block until done");

    reg.wait_background().await;

    let snap = reg.snapshot();
    assert!(snap[0].state.is_terminal(), "{:?}", snap[0].state);
    let dir = cwd.join(".nanopi/agents").join(reg.run_id()).join("a1");
    assert!(dir.join("report.md").is_file());

    let batch = reg.take_reports().expect("one pending report");
    assert!(
        batch.contains("[agent a1 finished:"),
        "outbox entry missing: {batch}"
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

static CONTINUATION_SPEC_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The previous attempt's report, archived next to `report.md` by
/// `spawn_continue_background` (`archive_attempt_report`) instead of
/// being merged into the new report.
fn archived_attempt_report(dir: &std::path::Path, reason: &str) -> String {
    let prefix = format!("report-{reason}-");
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("agent dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.to_string_lossy()
                    .rsplit('/')
                    .next()
                    .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".md"))
        })
        .collect();
    assert_eq!(
        found.len(),
        1,
        "exactly one archived {reason} report expected in {}",
        dir.display()
    );
    std::fs::read_to_string(found.pop().unwrap()).expect("read archived report")
}

/// CTL-06/D-05: `send_message` to a finished agent re-runs it under the
/// same id and dir; the previous report.md is archived beside it as
/// `report-continued-<uuid>.md` and report.md carries the new run's
/// report.
#[tokio::test]
async fn continue_finished_agent_same_id() {
    let _env = isolate_parent_home().await;
    let port = spawn_sse_server(vec![delta("- [x] task — FIRST-ANSWER"), finish("stop")]);
    let cwd = std::env::temp_dir().join(format!("nanopi-agent-continue-{port}"));
    let _ = std::fs::remove_dir_all(&cwd);
    let home = cwd.join("home");
    std::fs::create_dir_all(&home).unwrap();

    let spec = local_launch(port);
    let program = ChildProgram {
        program: PathBuf::from("env"),
        leading_args: vec![
            format!("HOME={}", home.display()),
            format!("NANOPI_HOME={}", home.join(".nanopi").display()),
            common::nanopi_bin().to_string(),
        ],
    };
    let reg = AgentRegistry::new(&AgentLimits::default());
    let tool = AgentTool::with_parts(reg.clone(), spec, program);
    let agent = AgentConfig {
        name: "scout".into(),
        description: "test agent".into(),
        tools: Some(vec!["read".into()]),
        model: None,
        system_prompt: "You are a scout.".into(),
        source: AgentSource::User,
        file_path: PathBuf::from("/nonexistent/scout.md"),
    };

    let out = run_single(
        &tool.launcher(),
        &agent,
        "FIRST-TASK",
        &cwd,
        None,
        None,
        None,
    )
    .await;
    assert!(!out.is_error, "first run failed: {}", out.content);
    let dir = cwd.join(".nanopi/agents").join(reg.run_id()).join("a1");
    let first_report = std::fs::read_to_string(dir.join("report.md")).unwrap();
    assert!(!first_report.trim().is_empty());

    let ctl_tool = SendMessageTool::with_registry(reg.clone());
    let ctx = ToolContext { cwd: cwd.clone() };
    let args = serde_json::json!({"id": "a1", "message": "do more on the original route"});
    let _guard = CONTINUATION_SPEC_LOCK.lock().await;
    nanopi::tool::agent::set_launch_spec(local_launch(port));
    nanopi::tool::agent::update_launch_spec(|spec| *spec = local_launch(port));

    let out = ctl_tool.execute(args, &ctx).await.expect("send_message");
    assert!(!out.is_error, "{}", out.content);
    let v: serde_json::Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["delivered"], "continuing");

    reg.wait_background().await;

    let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap();
    assert!(brief.contains("## Amendment 1"), "{brief}");
    assert!(brief.contains("do more on the original route"), "{brief}");

    let final_report = std::fs::read_to_string(dir.join("report.md")).unwrap();
    // The first attempt's report is archived beside the new one rather
    // than merged into it (report.md holds the continuation's own run).
    let archived = archived_attempt_report(&dir, "continued");
    assert!(
        archived.contains(first_report.trim()),
        "previous report lost: {archived}"
    );
    assert!(
        final_report.contains("FIRST-ANSWER"),
        "the continuation's own report must be published at report.md: {final_report}"
    );

    let batch = reg.take_reports().expect("continuation outbox entry");
    assert!(batch.contains("[agent a1 finished:"), "{batch}");

    let _ = std::fs::remove_dir_all(&cwd);
}

// --- CTL-06 gap closure (plan 04-06): continue from an earlier process ---

/// CTL-06/D-05: a finished agent dispatched by an earlier `AgentRegistry`
/// (standing in for an earlier nanopi process) is adopted from disk by a
/// brand-new registry that only shares the run id, and `send_message`
/// continues it exactly like the same-process path: the previous
/// report.md is archived beside the new one, brief.md amended, and the
/// continuation re-invokes the program the original dispatch recorded in
/// `tools.json` (`env HOME=… <nanopi>` here) instead of `current_exe()`,
/// which in a test binary is the test binary itself. A real second LLM
/// round-trip for the adopted id is covered by the two-process
/// `nanopi -p` e2e in `print_mode_e2e.rs`.
#[tokio::test]
async fn continue_finished_agent_from_earlier_process() {
    let _env = isolate_parent_home().await;
    let port = spawn_sse_server(vec![delta("- [x] task — FIRST-ANSWER"), finish("stop")]);
    let cwd = std::env::temp_dir().join(format!("nanopi-agent-earlier-proc-{port}"));
    let _ = std::fs::remove_dir_all(&cwd);
    let home = cwd.join("home");
    std::fs::create_dir_all(&home).unwrap();

    let spec = local_launch(port);
    let program = ChildProgram {
        program: PathBuf::from("env"),
        leading_args: vec![
            format!("HOME={}", home.display()),
            format!("NANOPI_HOME={}", home.join(".nanopi").display()),
            common::nanopi_bin().to_string(),
        ],
    };

    // Registry A: stands in for an earlier nanopi process. It dispatches
    // a1 to completion, then is dropped — nothing from it is referenced
    // afterwards.
    let reg_a = AgentRegistry::new(&AgentLimits::default());
    let run_id = reg_a.run_id().to_string();
    let tool_a = AgentTool::with_parts(reg_a.clone(), spec, program);
    let agent = AgentConfig {
        name: "scout".into(),
        description: "test agent".into(),
        tools: Some(vec!["read".into()]),
        model: None,
        system_prompt: "You are a scout.".into(),
        source: AgentSource::User,
        file_path: PathBuf::from("/nonexistent/scout.md"),
    };
    let out = run_single(
        &tool_a.launcher(),
        &agent,
        "FIRST-TASK",
        &cwd,
        None,
        None,
        None,
    )
    .await;
    assert!(!out.is_error, "first run failed: {}", out.content);
    let dir = cwd.join(".nanopi/agents").join(&run_id).join("a1");
    let first_report = std::fs::read_to_string(dir.join("report.md")).unwrap();
    assert!(!first_report.trim().is_empty());
    drop(tool_a);
    drop(reg_a);

    // Registry B: a fresh process state that only shares the run id.
    let reg_b = AgentRegistry::with_run_id(&AgentLimits::default(), run_id.clone());
    assert!(
        reg_b.snapshot().is_empty(),
        "B must start with no in-memory knowledge of a1"
    );

    let _guard = CONTINUATION_SPEC_LOCK.lock().await;
    nanopi::tool::agent::set_launch_spec(local_launch(port));
    nanopi::tool::agent::update_launch_spec(|spec| *spec = local_launch(port));

    let ctl_tool = SendMessageTool::with_registry(reg_b.clone());
    let ctx = ToolContext { cwd: cwd.clone() };
    let args = serde_json::json!({"id": "a1", "message": "CONTINUE-MSG"});
    let out = ctl_tool.execute(args, &ctx).await.expect("send_message");
    assert!(!out.is_error, "{}", out.content);
    let v: serde_json::Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["delivered"], "continuing");

    reg_b.wait_background().await;

    let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap();
    assert!(brief.contains("## Amendment 1"), "{brief}");
    assert!(brief.contains("CONTINUE-MSG"), "{brief}");

    let final_report = std::fs::read_to_string(dir.join("report.md")).unwrap();
    // The first attempt's report is archived beside the new one rather
    // than merged into it (report.md holds the continuation's own run).
    let archived = archived_attempt_report(&dir, "continued");
    assert!(
        archived.contains(first_report.trim()),
        "previous report lost: {archived}"
    );
    assert!(
        final_report.contains("FIRST-ANSWER"),
        "the continuation's own report must be published at report.md: {final_report}"
    );

    let batch = reg_b.take_reports().expect("continuation outbox entry");
    assert!(batch.contains("[agent a1 finished:"), "{batch}");

    let _ = std::fs::remove_dir_all(&cwd);
}

/// CTL-06: an id with no on-disk dir under the registry's own run is
/// refused, not silently treated as a fresh agent.
#[tokio::test]
async fn send_message_from_earlier_process_unknown_id_is_in_band_error() {
    let _env = isolate_parent_home().await;
    let cwd = std::env::temp_dir().join(format!(
        "nanopi-agent-earlier-proc-unknown-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&cwd);
    std::fs::create_dir_all(&cwd).unwrap();

    let reg =
        AgentRegistry::with_run_id(&AgentLimits::default(), "20261004-000000-aaaaaaaa".into());
    let tool = SendMessageTool::with_registry(reg);
    let out = tool
        .execute(
            serde_json::json!({"id": "a9", "message": "hi"}),
            &ToolContext { cwd: cwd.clone() },
        )
        .await
        .unwrap();
    assert!(out.is_error);
    assert!(out.content.contains("no such agent: a9"), "{}", out.content);

    let _ = std::fs::remove_dir_all(&cwd);
}

fn write_fixture_brief(dir: &std::path::Path, id: &str, state: &str) {
    std::fs::create_dir_all(dir).unwrap();
    use nanopi::agent::brief::{render_brief_with_meta, BriefMeta, BriefSpec};
    let brief = render_brief_with_meta(
        &BriefSpec {
            task: "do the thing".into(),
            role: None,
            tools: vec![],
            model: None,
            plan: None,
        },
        &BriefMeta {
            route: Default::default(),
            id: id.into(),
            state: state.into(),
            started: "now".into(),
            parent: "run".into(),
            label: None,
            worktree: None,
            branch: None,
            personality: None,
            name: None,
        },
    );
    std::fs::write(dir.join("brief.md"), brief).unwrap();
}

/// CTL-06/D-05: an on-disk agent that is non-terminal or interrupted is
/// never re-run — `send_message` refuses it in-band, and brief.md is left
/// untouched (no amendment appended before the refusal).
#[tokio::test]
async fn send_message_from_earlier_process_refuses_non_continuable_states() {
    let _env = isolate_parent_home().await;
    for (id, state) in [("a1", "running"), ("a2", "queued"), ("a3", "interrupted")] {
        let cwd = std::env::temp_dir().join(format!(
            "nanopi-agent-earlier-proc-noncontinuable-{id}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cwd);
        let run_id = "20261004-000000-bbbbbbbb";
        let agent_dir = cwd.join(".nanopi/agents").join(run_id).join(id);
        write_fixture_brief(&agent_dir, id, state);
        let before = std::fs::read_to_string(agent_dir.join("brief.md")).unwrap();

        let reg = AgentRegistry::with_run_id(&AgentLimits::default(), run_id.into());
        let tool = SendMessageTool::with_registry(reg);
        let out = tool
            .execute(
                serde_json::json!({"id": id, "message": "hi"}),
                &ToolContext { cwd: cwd.clone() },
            )
            .await
            .unwrap();
        assert!(out.is_error, "state={state}");
        assert!(out.content.contains("not continuable"), "{}", out.content);

        let after = std::fs::read_to_string(agent_dir.join("brief.md")).unwrap();
        assert_eq!(
            before, after,
            "brief.md must be unchanged for state={state}"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }
}

/// CTL-06: adoption only ever looks under the registry's own run id — an
/// agent on disk under a DIFFERENT run id is never found.
#[tokio::test]
async fn send_message_never_adopts_across_different_run_ids() {
    let _env = isolate_parent_home().await;
    let cwd = std::env::temp_dir().join(format!(
        "nanopi-agent-earlier-proc-otherrun-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&cwd);
    let other_run_id = "20261004-000000-cccccccc";
    let agent_dir = cwd.join(".nanopi/agents").join(other_run_id).join("a1");
    write_fixture_brief(&agent_dir, "a1", "done");

    let my_run_id = "20261004-000000-dddddddd";
    let reg = AgentRegistry::with_run_id(&AgentLimits::default(), my_run_id.into());
    let tool = SendMessageTool::with_registry(reg);
    let out = tool
        .execute(
            serde_json::json!({"id": "a1", "message": "hi"}),
            &ToolContext { cwd: cwd.clone() },
        )
        .await
        .unwrap();
    assert!(out.is_error);
    assert!(out.content.contains("no such agent: a1"), "{}", out.content);

    let _ = std::fs::remove_dir_all(&cwd);
}

// --- ISO-01/ISO-02: worktree isolation (plan 04-05) ---

const OK_ENV: &str = r#"{"session_id":"s","model":"m","finish_reason":"stop","duration_ms":1,"usage":{},"messages":[{"role":"assistant","content":"DONE"}],"status":"completed"}"#;

fn agent_fixture() -> AgentConfig {
    AgentConfig {
        name: "scout".into(),
        description: "d".into(),
        tools: Some(vec!["read".into()]),
        model: None,
        system_prompt: "You are a scout.".into(),
        source: AgentSource::User,
        file_path: PathBuf::from("/nonexistent/scout.md"),
    }
}

/// `sh -c script` as the child; argv after the script becomes $0.., so
/// `$4` is the brief path.
fn iso_launcher(script: &str) -> nanopi::tool::agent::Launcher {
    let cfg = AgentLimits::default();
    AgentTool::with_parts(
        AgentRegistry::new(&cfg),
        ChildLaunchSpec::default(),
        ChildProgram {
            program: "sh".into(),
            leading_args: vec!["-c".into(), script.into()],
        },
    )
    .launcher()
}

fn tmp_repo(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nanopi-iso-{tag}-{}", nanopi::util::uuid::v7()));
    std::fs::create_dir_all(&d).unwrap();
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&d)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?}: {}",
            args,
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

/// ISO-01: `isolation: "worktree"` runs the child with cwd inside
/// `.nanopi/worktrees/<run>-<id>` on branch `nanopi/<run>/<id>`; the
/// brief carries both, and an unchanged worktree is removed on finish
/// with "removed" recorded in both report.md and brief.md.
#[tokio::test]
async fn worktree_isolation_creates_branch_and_path_and_removes_when_unchanged() {
    let _env = isolate_parent_home().await;
    let repo = tmp_repo("create");
    let script = format!("pwd > \"$(dirname \"$4\")/where\"; echo '{OK_ENV}'");
    let l = iso_launcher(&script);
    let out = run_single(
        &l,
        &agent_fixture(),
        "t",
        &repo,
        None,
        None,
        Some("worktree"),
    )
    .await;
    assert!(!out.is_error, "{}", out.content);

    let dir = repo
        .join(".nanopi/agents")
        .join(l.registry.run_id())
        .join("a1");
    let where_path = std::fs::read_to_string(dir.join("where")).unwrap();
    let want = repo
        .join(".nanopi/worktrees")
        .join(format!("{}-a1", l.registry.run_id()));
    let repo_canon = std::fs::canonicalize(&repo).unwrap();
    let want_canon = repo_canon
        .join(".nanopi/worktrees")
        .join(format!("{}-a1", l.registry.run_id()));
    // The worktree is already removed by the time we get here (unchanged
    // -> finish() cleans it up), so compare the path the child recorded
    // textually rather than via `canonicalize` (which requires the path
    // to still exist).
    assert_eq!(
        where_path.trim(),
        want_canon.to_string_lossy(),
        "child did not run inside the worktree"
    );

    let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap();
    assert_eq!(
        nanopi::agent::brief::front_matter_get(&brief, "worktree").as_deref(),
        Some(want.to_string_lossy().into_owned()).as_deref()
    );
    let branch_want = format!("nanopi/{}/a1", l.registry.run_id());
    assert_eq!(
        nanopi::agent::brief::front_matter_get(&brief, "branch").as_deref(),
        Some(branch_want.as_str())
    );
    assert_eq!(
        nanopi::agent::brief::front_matter_get(&brief, "worktree_outcome").as_deref(),
        Some("removed")
    );
    assert!(!want.exists(), "unchanged worktree should be removed");

    let report = std::fs::read_to_string(dir.join("report.md")).unwrap();
    assert!(report.contains("worktree: no changes, removed"), "{report}");

    let _ = std::fs::remove_dir_all(&repo);
}

/// Explicit isolation must fail closed when there is no Git repository.
#[tokio::test]
async fn worktree_isolation_refuses_outside_git_repo() {
    let _env = isolate_parent_home().await;
    let non_repo =
        std::env::temp_dir().join(format!("nanopi-iso-norepo-{}", nanopi::util::uuid::v7()));
    std::fs::create_dir_all(&non_repo).unwrap();
    let script = format!("pwd > \"$(dirname \"$4\")/where\"; echo '{OK_ENV}'");
    let l = iso_launcher(&script);
    let out = run_single(
        &l,
        &agent_fixture(),
        "t",
        &non_repo,
        None,
        None,
        Some("worktree"),
    )
    .await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("agent not dispatched"),
        "{}",
        out.content
    );
    assert!(l.registry.snapshot().is_empty());
    assert!(!non_repo.join(".nanopi/agents").exists());

    let _ = std::fs::remove_dir_all(&non_repo);
}

/// Invalid isolation value is an in-band error before anything spawns.
#[tokio::test]
async fn worktree_isolation_invalid_value_is_in_band_error() {
    let _env = isolate_parent_home().await;
    let cwd = std::env::temp_dir().join(format!("nanopi-iso-bad-{}", nanopi::util::uuid::v7()));
    std::fs::create_dir_all(&cwd).unwrap();
    let ctx = ToolContext { cwd: cwd.clone() };
    let tool = AgentTool::with_parts(
        AgentRegistry::new(&AgentLimits::default()),
        ChildLaunchSpec::default(),
        ChildProgram {
            program: "sh".into(),
            leading_args: vec!["-c".into(), format!("echo '{OK_ENV}'")],
        },
    );
    let args = dispatch(serde_json::json!({"task": "t", "isolation": "bogus"}));
    let err = tool
        .execute(args, &ctx)
        .await
        .expect_err("should reject before spawn");
    let msg = format!("{err:?}");
    assert!(msg.contains("worktree"), "{msg}");
    assert!(
        !cwd.join(".nanopi").exists(),
        "no agent dir should have been reserved"
    );

    let _ = std::fs::remove_dir_all(&cwd);
}

/// ISO-02: a worktree with a change is merged into the main tree and
/// cleaned up; the outcome is recorded in report.md and brief.md, and
/// (for background dispatch) injected into the outbox text reaching
/// the main agent.
#[tokio::test]
async fn worktree_merge_no_conflict_auto_merges_and_cleans_up_background() {
    let _env = isolate_parent_home().await;
    let repo = tmp_repo("merge");
    let script = "echo feature > \"$PWD/feature.txt\"; echo '{OK_ENV}'".replace("{OK_ENV}", OK_ENV);
    let l = iso_launcher(&script);
    let reg = l.registry.clone();

    let tool = AgentTool::with_parts(reg.clone(), l.spec.clone(), l.program.clone());
    let ctx = ToolContext { cwd: repo.clone() };
    let args =
        dispatch(serde_json::json!({"task": "t", "background": true, "isolation": "worktree"}));
    let out = tool.execute(args, &ctx).await.expect("dispatch");
    assert!(!out.is_error, "{}", out.content);

    reg.wait_background().await;

    assert!(
        repo.join("feature.txt").exists(),
        "merged file missing from main tree"
    );
    let dir = repo.join(".nanopi/agents").join(reg.run_id()).join("a1");
    let report = std::fs::read_to_string(dir.join("report.md")).unwrap();
    assert!(report.contains("worktree: merged"), "{report}");
    let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap();
    assert_eq!(
        nanopi::agent::brief::front_matter_get(&brief, "worktree_outcome").as_deref(),
        Some("merged")
    );

    let batch = reg.take_reports().expect("one pending report");
    assert!(batch.contains("worktree: merged"), "{batch}");

    let _ = std::fs::remove_dir_all(&repo);
}

// A deterministic merge-conflict scenario needs the main tree to move
// *after* the worktree's base is captured but *before* `finish()`'s
// merge attempt — control only available with direct access to
// `prepare_run`/`run_body` (`pub(crate)`). See
// `tool::agent::tests::worktree_merge_conflict_aborts_and_keeps_branch`
// in src/tool/agent.rs for that scenario.

// --- 06-03/D-01: print mode ignores orchestrator mode ---

/// Run `nanopi -p` against the fake endpoint in a fresh cwd, optionally
/// with `[experimental]\norchestrator = true` written to
/// `.nanopi/config.toml` first. Returns (stdout, stderr), both with
/// trailing newlines intact so "exactly one line" assertions are exact.
fn run_p_capture(port: u16, orchestrator_config: bool, args: &[&str]) -> (String, String, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "nanopi-p-orchestrator-{port}-{}",
        nanopi::util::uuid::v7()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".nanopi")).expect("cfg dir");
    if orchestrator_config {
        std::fs::write(
            dir.join(".nanopi/config.toml"),
            "[experimental]\norchestrator = true\n",
        )
        .expect("write config");
    }

    let out = common::nanopi_cmd(dir.join("home"))
        .current_dir(&dir)
        .args(["-p", "--base-url"])
        .arg(format!("http://127.0.0.1:{port}"))
        .args(["--model", "fake-model", "--api-key", "not-a-real-key"])
        .args(["--no-hooks", "--no-skills", "--no-context-files"])
        .args(args)
        .output()
        .expect("run nanopi -p");

    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        dir,
    )
}

/// D-01/ORC-01: `experimental.orchestrator = true` must never restrict
/// print mode's registry — the real binary still has `write`, which the
/// orchestrator's four-tool dispatch-only set does not. Proven by
/// having the fake model actually call `write` and checking the file
/// lands on disk, rather than inspecting the request body.
#[test]
fn print_mode_ignores_orchestrator_config() {
    let _env = common::env_shared_blocking();
    isolate_parent_home_once();
    let port = spawn_sse_server_seq(vec![
        vec![
            tool_call_delta(
                0,
                "call_w",
                "write",
                r#"{"path":"proof.txt","content":"orchestrator mode ignored"}"#,
            ),
            finish("tool_calls"),
        ],
        vec![delta("wrote it"), finish("stop")],
    ]);
    // No assertion on the absence of the old stderr note: that string
    // no longer exists anywhere in `src/`, so asserting it is missing
    // can never fail and only reads as coverage. The `write`-lands-on-
    // disk check below is what gives this test teeth.
    let (stdout, _stderr, dir) = run_p_capture(port, true, &["write the proof file"]);
    assert!(
        stdout.contains("wrote it"),
        "turn did not complete: {stdout:?}"
    );
    let proof = dir.join("proof.txt");
    assert!(
        proof.is_file(),
        "write tool was unavailable under experimental.orchestrator — print mode must not restrict its registry"
    );
    assert_eq!(
        std::fs::read_to_string(&proof).unwrap(),
        "orchestrator mode ignored"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn routed_real_child_uses_worker_account_instead_of_profile_endpoint() {
    let _env = isolate_parent_home().await;
    let port = spawn_sse_server(vec![delta("WORKER-ACCOUNT-ANSWER"), finish("stop")]);
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    let home = cwd.join("global");
    std::fs::create_dir_all(&home).unwrap();
    // This closed loopback endpoint is only the orchestrator's. The routed
    // process must use the selected worker's server and never resolve alpha.
    let offline = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let offline_port = offline.local_addr().unwrap().port();
    drop(offline);
    std::fs::write(
        home.join("accounts.toml"),
        format!(
            r#"
[accounts.alpha]
base_url = 'http://127.0.0.1:{offline_port}/v1'
vendor = 'openai'
key_env = 'ROUTING_TEST_ALPHA_NOT_SET'
[accounts.beta]
base_url = 'http://127.0.0.1:{port}/v1'
vendor = 'openai'
key = 'loopback-beta-fixture'
"#
        ),
    )
    .unwrap();
    let config = r#"
[orchestrator]
model = 'alpha/fake-orchestrator'
[workers]
default = 'beta/org/fake-worker'
pool = ['alpha/fake-orchestrator', 'beta/org/fake-worker']
"#;
    std::fs::write(home.join("config.toml"), config).unwrap();
    let cfg = toml::from_str(config).unwrap();
    let store = nanopi::account::AccountStore::load_in(&home).unwrap();
    let parent = store
        .resolve_profile(
            "default",
            &cfg,
            |_| Some("loopback-alpha-fixture".into()),
            Default::default(),
        )
        .unwrap();
    let mut spec = local_launch(port);
    spec.configure(&home, store, &cfg, parent);
    spec.profile = Some("default".into());
    let program = ChildProgram {
        program: "env".into(),
        leading_args: vec![
            format!("HOME={}", home.display()),
            format!("NANOPI_HOME={}", home.display()),
            common::nanopi_bin().into(),
        ],
    };
    let reg = AgentRegistry::with_run_id(&AgentLimits::default(), "m3-test-run".into());
    let tool = AgentTool::with_parts(reg.clone(), spec, program);
    let out = tool
        .execute(
            dispatch(serde_json::json!({"task":"fixture", "background":false})),
            &ToolContext { cwd: cwd.into() },
        )
        .await
        .unwrap();
    assert!(
        !out.is_error && out.content.contains("WORKER-ACCOUNT-ANSWER"),
        "{}",
        out.content
    );
    let entry = &reg.snapshot()[0];
    assert_eq!(entry.route.account.as_deref(), Some("beta"));
    let brief = std::fs::read_to_string(entry.dir.join("brief.md")).unwrap();
    assert!(brief.contains("model: org/fake-worker\n"));
    assert!(brief.contains("account: beta\nroute_source: default\nroute_reason: Configured or inherited worker default; tools support unknown, used as pinned by user\n"), "{brief}");
    assert!(
        !brief.contains("loopback-beta-fixture") && !out.content.contains("loopback-beta-fixture")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_pause_blocks_stale_tools_and_resume_rereads_context() {
    let _env = isolate_parent_home().await;
    use nanopi::tool::agent_ctl::{PauseAgentTool, ResumeAgentTool};
    use serde_json::{json, Value};
    use std::time::Duration;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (requests, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let (release, gate) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for (n, stream) in listener.incoming().enumerate() {
            let Ok(mut stream) = stream else { break };
            let mut header = Vec::new();
            let mut byte = [0];
            while !header.ends_with(b"\r\n\r\n") {
                if stream.read_exact(&mut byte).is_err() {
                    return;
                }
                header.push(byte[0]);
            }
            let size = String::from_utf8_lossy(&header)
                .to_ascii_lowercase()
                .lines()
                .find_map(|l| {
                    l.strip_prefix("content-length:")
                        .and_then(|s| s.trim().parse::<usize>().ok())
                })
                .unwrap();
            let mut request = vec![0; size];
            if stream.read_exact(&mut request).is_err() {
                return;
            }
            if requests.send(String::from_utf8(request).unwrap()).is_err() {
                return;
            }
            let chunks = if n == 0 {
                if gate.recv_timeout(Duration::from_secs(15)).is_err() {
                    return;
                }
                vec![
                    tool_call_delta(0, "old", "bash", r#"{"command":"touch stale-action"}"#),
                    finish("tool_calls"),
                ]
            } else {
                vec![delta("- [x] done"), finish("stop")]
            };
            let body = format!("data: {}\n\ndata: [DONE]\n\n", chunks.join("\n\ndata: "));
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    let root = tempfile::tempdir().unwrap();
    let ctx = ToolContext {
        cwd: root.path().into(),
    };
    let reg = AgentRegistry::new(&AgentLimits::default());
    let launcher = AgentTool::with_parts(
        reg.clone(),
        local_launch(port),
        ChildProgram {
            program: "env".into(),
            leading_args: vec![
                format!("HOME={}", root.path().display()),
                format!("NANOPI_HOME={}", root.path().join("home").display()),
                common::nanopi_bin().into(),
            ],
        },
    );
    let launched = launcher
        .execute(
            dispatch(json!({"task":"old premise", "background":true, "tools":["bash"]})),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!launched.is_error, "{}", launched.content);
    let response: Value = serde_json::from_str(&launched.content).unwrap();
    let id = response["id"].as_str().unwrap();
    // The pause handshake is cooperative: the worker acknowledges only at a
    // safe boundary (round start, or the pre-tools discard checkpoint — see
    // `WorkerPause::wait_for_resume`), never while it is still booting or
    // waiting on a model response. No code bounds when that boundary is
    // reached, so a wall-clock cap here only budget machine load: under a
    // concurrent `cargo test --lib` the child measured 28s to reach its
    // checkpoint (idle: 0.65s). 60s matches the child's own
    // `ChildLimits::timeout` and keeps the progress waits from flaking on a
    // busy box while the 200ms negative assertions below still pin the
    // stale-tool semantics.
    const WORKER_PROGRESS: Duration = Duration::from_secs(60);
    assert!(tokio::time::timeout(WORKER_PROGRESS, seen.recv())
        .await
        .unwrap()
        .unwrap()
        .contains("old premise"));
    let pause = PauseAgentTool::with_registry(reg.clone());
    let paused = pause.execute(json!({"id":id}), &ctx).await.unwrap();
    assert!(!paused.is_error, "{}", paused.content);
    assert_eq!(
        serde_json::from_str::<Value>(&paused.content).unwrap()["state"],
        "pausing"
    );
    release.send(()).unwrap();
    tokio::time::timeout(WORKER_PROGRESS, async {
        loop {
            let out = pause.execute(json!({"id":id}), &ctx).await.unwrap();
            assert!(!out.is_error, "{}", out.content);
            if serde_json::from_str::<Value>(&out.content).unwrap()["state"] == "paused" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("worker never acknowledged pause");
    assert!(
        tokio::time::timeout(Duration::from_millis(200), seen.recv())
            .await
            .is_err()
    );
    assert!(!root.path().join("stale-action").exists());
    let brief_path = reg.snapshot()[0].dir.join("brief.md");
    let brief = std::fs::read_to_string(&brief_path)
        .unwrap()
        .replace("old premise", "revised premise marker");
    std::fs::write(&brief_path, brief).unwrap();
    let out = ResumeAgentTool::with_registry(reg.clone())
        .execute(json!({"id":id,"message":"resume message marker"}), &ctx)
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    let next = tokio::time::timeout(WORKER_PROGRESS, seen.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        next.contains("revised premise marker") && next.contains("resume message marker"),
        "{next}"
    );
    assert!(!root.path().join("stale-action").exists());
    tokio::time::timeout(WORKER_PROGRESS, async {
        while !reg.snapshot()[0].state.is_terminal() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("worker never completed");
    assert_eq!(reg.snapshot()[0].state, AgentState::Completed);
}

/// Like [`spawn_sse_server`], but waits `delay` before answering each
/// request, so a test can act while the child is mid-run.
fn spawn_slow_sse_server(chunks: Vec<String>, delay: Duration) -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local_addr").port();
    let mut body = String::new();
    for c in &chunks {
        body.push_str("data: ");
        body.push_str(c);
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let body = body.clone();
            std::thread::spawn(move || {
                let mut seen = Vec::new();
                let mut byte = [0u8; 1];
                while !seen.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut byte) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => seen.push(byte[0]),
                    }
                }
                let head = String::from_utf8_lossy(&seen).to_ascii_lowercase();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                let mut req = vec![0u8; len];
                let _ = stream.read_exact(&mut req);
                std::thread::sleep(delay);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });
    port
}

/// Start a real child behind a slow server and return the registry, the
/// task driving `run_single` (dropping it drops the parent's pipes), the
/// child's pid and its agent dir, once the child can take SIGUSR1.
async fn slow_child(
    tag: &str,
) -> (
    std::sync::Arc<AgentRegistry>,
    tokio::task::JoinHandle<()>,
    u32,
    PathBuf,
    PathBuf,
) {
    let port = spawn_slow_sse_server(
        vec![delta("- [x] task — DETACHED-ANSWER"), finish("stop")],
        Duration::from_secs(3),
    );
    let cwd = std::env::temp_dir().join(format!("nanopi-agent-{tag}-{port}"));
    let _ = std::fs::remove_dir_all(&cwd);
    let home = cwd.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let program = ChildProgram {
        program: PathBuf::from("env"),
        leading_args: vec![
            format!("HOME={}", home.display()),
            format!("NANOPI_HOME={}", home.join(".nanopi").display()),
            common::nanopi_bin().to_string(),
        ],
    };
    let reg = AgentRegistry::new(&AgentLimits::default());
    let tool = AgentTool::with_parts(reg.clone(), local_launch(port), program);
    let launcher = tool.launcher();
    let cwd2 = cwd.clone();
    let task = tokio::spawn(async move {
        let agent = AgentConfig {
            name: "scout".into(),
            description: "test agent".into(),
            tools: Some(vec!["read".into()]),
            model: None,
            system_prompt: "You are a scout.".into(),
            source: AgentSource::User,
            file_path: PathBuf::from("/nonexistent/scout.md"),
        };
        let _ = run_single(&launcher, &agent, "DETACH-TASK", &cwd2, None, None, None).await;
    });
    let dir = cwd.join(".nanopi/agents").join(reg.run_id()).join("a1");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let pid = loop {
        assert!(std::time::Instant::now() < deadline, "child never started");
        if let Some(pid) = reg.snapshot().first().and_then(|e| e.pid) {
            // Ready once its SIGUSR1 handler is installed.
            let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
            let caught = status
                .lines()
                .find_map(|l| l.strip_prefix("SigCgt:"))
                .and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
                .is_some_and(|m| m & (1 << (libc::SIGUSR1 - 1)) != 0);
            if caught {
                break pid;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    (reg, task, pid, dir, cwd)
}

/// Whether `pid` is still a live (not zombie) process.
fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rsplit_once(") ")
                .map(|(_, r)| r.chars().next() != Some('Z'))
        })
        .unwrap_or(false)
}

fn kill_leftover(pid: u32) {
    // SAFETY: plain syscall; ESRCH is fine.
    unsafe {
        libc::killpg(pid as libc::pid_t, libc::SIGKILL);
    }
}

/// Q2a: a detached child survives the parent dropping its side (pipes
/// closed, guard dropped) and still writes its own report, without
/// panicking on the dead stdout/stderr.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detached_child_survives_dropped_parent_and_writes_report() {
    let _env = isolate_parent_home().await;
    let (reg, task, pid, dir, cwd) = slow_child("detach").await;
    let detached = tokio::task::block_in_place(|| reg.detach_all("sess-1"));
    assert_eq!(detached.len(), 1, "{detached:?}");
    assert_eq!(detached[0].id, "a1");
    assert_eq!(detached[0].pid, pid);
    // `detach_all` waits at most DETACH_ACK_WAIT (1.5 s) so quit never
    // hangs; a child starved under load may ack after that. What this test
    // needs is that the child does ack (PDEATHSIG cleared), so wait for it.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !dir.join("detached.ack").is_file() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        dir.join("detached.ack").is_file(),
        "child never acked SIGUSR1"
    );
    let rec: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("detached.json")).unwrap()).unwrap();
    assert_eq!(rec["session_id"], "sess-1");
    assert_eq!(rec["agent_id"], "a1");
    assert_eq!(rec["run_id"], reg.run_id());
    assert_eq!(rec["pid"], pid);
    assert!(rec["proc_start"].is_u64(), "{rec}");

    // Drop the parent's future: pipes close, guards drop.
    task.abort();
    let _ = task.await;
    assert!(
        alive(pid),
        "detached child was killed with the parent's future"
    );

    let report = dir.join("report.md");
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let text = loop {
        let t = std::fs::read_to_string(&report).unwrap_or_default();
        if t.contains("DETACHED-ANSWER") {
            break t;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no report from the detached child: {t:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(!text.contains("stopped by parent"), "{text}");
    // Let it exit, then check it did not die on EPIPE.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while alive(pid) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let log = std::fs::read_to_string(dir.join("detached.log")).unwrap_or_default();
    assert!(!log.contains("panicked"), "{log}");
    assert_eq!(
        reg.snapshot()[0].state,
        AgentState::Running,
        "no outcome recorded"
    );
    reg.kill_all();
    kill_leftover(pid);
    let _ = std::fs::remove_dir_all(&cwd);
}

/// Control: without `detach_all`, dropping the parent's future kills the
/// child before it can answer.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undetached_child_dies_with_dropped_parent() {
    let _env = isolate_parent_home().await;
    let (reg, task, pid, dir, cwd) = slow_child("nodetach").await;
    task.abort();
    let _ = task.await;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while alive(pid) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!alive(pid), "undetached child outlived its parent's future");
    // Give a survivor time to have answered (the server waits 3s).
    tokio::time::sleep(Duration::from_secs(4)).await;
    let text = std::fs::read_to_string(dir.join("report.md")).unwrap_or_default();
    assert!(!text.contains("DETACHED-ANSWER"), "{text}");
    assert!(!dir.join("detached.json").exists());
    assert_eq!(reg.snapshot()[0].state, AgentState::Stopped);
    kill_leftover(pid);
    let _ = std::fs::remove_dir_all(&cwd);
}
