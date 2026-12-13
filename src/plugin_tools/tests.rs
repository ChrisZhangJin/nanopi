use super::*;

fn tmp() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-plugin-tools-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn dispatch(dir: &std::path::Path, hooks: HooksConfig) -> Dispatch {
    let session_path = dir.join("session.jsonl");
    std::fs::write(&session_path, "").unwrap();
    Dispatch {
        registry: ToolRegistry::standard(),
        cwd: dir.to_path_buf(),
        permission: PermissionGate::from_cli(false, None),
        hooks,
        subscribers: Default::default(),
        session_path,
        session_id: crate::util::uuid::v7().to_string(),
    }
}

/// Every test here mutates the process-wide dispatch, so they must
/// not run concurrently with each other.
fn guard() -> std::sync::MutexGuard<'static, ()> {
    static L: Mutex<()> = Mutex::new(());
    L.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn without_a_dispatch_the_call_is_refused_in_band() {
    let _g = guard();
    uninstall();
    let got = call_blocking("p", "read", "{}");
    assert_eq!(got, NO_DISPATCH, "never a panic and never a hang: {got}");
}

#[test]
fn malformed_args_are_reported_before_anything_runs() {
    let _g = guard();
    uninstall();
    let got = call_blocking("p", "read", "not json");
    assert!(
        got.starts_with("error: args-json is not valid JSON"),
        "{got}"
    );
}

#[test]
fn a_real_builtin_runs_end_to_end_and_returns_the_json_frame() {
    let _g = guard();
    let dir = tmp();
    std::fs::write(dir.join("hello.txt"), "world\n").unwrap();
    install(dispatch(&dir, Default::default()));
    let got = call_blocking("p", "read", r#"{"path":"hello.txt"}"#);
    uninstall();
    let v: serde_json::Value = serde_json::from_str(&got)
        .unwrap_or_else(|e| panic!("the result must be §2.5's JSON frame: {got} ({e})"));
    assert_eq!(v["is_error"], serde_json::json!(false), "{got}");
    assert!(
        v["content"].as_str().unwrap().contains("world"),
        "the tool actually ran: {got}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Invariant 15. The session file is the conversation with the
/// MODEL; a plugin's call was not part of it.
#[test]
fn a_plugin_initiated_call_leaves_the_session_file_byte_unchanged() {
    let _g = guard();
    let dir = tmp();
    std::fs::write(dir.join("hello.txt"), "world\n").unwrap();
    let d = dispatch(&dir, Default::default());
    let session_path = d.session_path.clone();
    // Something real in it first, so "unchanged" is not "still
    // empty".
    std::fs::write(&session_path, "{\"type\":\"header\"}\n").unwrap();
    let before = std::fs::read(&session_path).unwrap();
    install(d);
    let got = call_blocking("p", "read", r#"{"path":"hello.txt"}"#);
    uninstall();
    assert!(
        got.contains("world"),
        "the call must have really run: {got}"
    );
    let after = std::fs::read(&session_path).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&before),
        String::from_utf8_lossy(&after),
        "a plugin-initiated call must write NO SessionEntry — not a \
             ToolCall and not a ToolResult"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// §2.5's refusal form for a hook block: the SHORT one, with the
/// hook's own reason last. Not the model's paragraph.
#[test]
fn a_hook_block_returns_the_exact_error_blocked_by_hook_form() {
    let _g = guard();
    let dir = tmp();
    std::fs::write(dir.join("hello.txt"), "world\n").unwrap();
    let hooks = HooksConfig {
        tool_execution_start: vec![HookConfig {
            matcher: "*".into(),
            kind: "command".into(),
            command: "sh -c 'cat >/dev/null; echo policy-says-no >&2; exit 2'".into(),
            timeout: 4000,
        }],
        ..Default::default()
    };
    install(dispatch(&dir, hooks));
    let got = call_blocking("p", "read", r#"{"path":"hello.txt"}"#);
    uninstall();
    assert!(
        got.starts_with("error: blocked by hook: "),
        "§2.5 fixes this string; the model's long paragraph must not \
             reach a plugin: {got}"
    );
    assert!(got.contains("policy-says-no"), "{got}");
    assert!(
        !got.contains("policy refusal from the user's nanopi configuration"),
        "the model-facing paragraph leaked to the plugin: {got}"
    );
    // A refusal is not a tool result, so it is NOT the JSON frame.
    assert!(
        serde_json::from_str::<serde_json::Value>(&got).is_err(),
        "a refusal takes the bare `error: ` form, not the frame: {got}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failing_tool_comes_back_as_the_frame_with_is_error_true() {
    let _g = guard();
    let dir = tmp();
    install(dispatch(&dir, Default::default()));
    let got = call_blocking("p", "read", r#"{"path":"nope-does-not-exist"}"#);
    uninstall();
    let v: serde_json::Value = serde_json::from_str(&got)
        .unwrap_or_else(|e| panic!("a tool that RAN and failed is still a result: {got} ({e})"));
    assert_eq!(v["is_error"], serde_json::json!(true), "{got}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A hook that leaves a file behind, so "did it fire" is a
/// filesystem fact rather than a subscriber double.
fn marker_hook(marker: &std::path::Path) -> HookConfig {
    HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: format!("sh -c 'cat >/dev/null; echo fired > {}'", marker.display()),
        timeout: 4000,
    }
}

/// The gate that makes the throwaway channel in `call_blocking`
/// safe. Driven through `run_one_tool` directly so the receiver can
/// be held and inspected.
#[tokio::test]
async fn a_plugin_origin_call_emits_no_agent_event() {
    let dir = tmp();
    std::fs::write(dir.join("hello.txt"), "world\n").unwrap();
    let session_path = dir.join("session.jsonl");
    std::fs::write(&session_path, "").unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let outcome = crate::agent::loop_::run_one_tool(
        crate::event::ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "hello.txt"}),
        },
        ToolRegistry::standard(),
        session_path,
        crate::util::uuid::v7().to_string(),
        dir.clone(),
        PermissionGate::from_cli(false, None),
        Default::default(),
        Default::default(),
        tx,
        crate::agent::loop_::ToolCallOrigin::Plugin {
            deadline: PLUGIN_TOOL_DEADLINE,
        },
    )
    .await;
    assert!(!outcome.is_error, "{}", outcome.content);
    assert!(
        rx.try_recv().is_err(),
        "a plugin-initiated call must emit NO AgentEvent — not the \
             ToolResult card, not a rewrite notice, not a TextDelta"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same call under `Model` origin still emits, so the test
/// above is pinning the ORIGIN and not merely the absence of a
/// renderer.
#[tokio::test]
async fn a_model_origin_call_still_emits_its_tool_result() {
    let dir = tmp();
    std::fs::write(dir.join("hello.txt"), "world\n").unwrap();
    let session_path = dir.join("session.jsonl");
    std::fs::write(&session_path, "").unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let _ = crate::agent::loop_::run_one_tool(
        crate::event::ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "hello.txt"}),
        },
        ToolRegistry::standard(),
        session_path.clone(),
        crate::util::uuid::v7().to_string(),
        dir.clone(),
        PermissionGate::from_cli(false, None),
        Default::default(),
        Default::default(),
        tx,
        crate::agent::loop_::ToolCallOrigin::Model,
    )
    .await;
    assert!(rx.try_recv().is_ok(), "the model path is unchanged");
    assert!(
        !std::fs::read_to_string(&session_path).unwrap().is_empty(),
        "and it still writes the transcript"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Invariant: a plugin does NOT outrank a user's hook policy, so
/// the hooks fire on both origins. Not a courtesy — a
/// `tool_execution_start` hook is the only veto channel the user
/// has, and an origin it did not see would be a way around it.
#[tokio::test]
async fn tool_execution_hooks_fire_on_both_origins() {
    for plugin_origin in [false, true] {
        let dir = tmp();
        std::fs::write(dir.join("hello.txt"), "world\n").unwrap();
        let session_path = dir.join("session.jsonl");
        std::fs::write(&session_path, "").unwrap();
        let start_marker = dir.join("start");
        let end_marker = dir.join("end");
        let hooks = HooksConfig {
            tool_execution_start: vec![marker_hook(&start_marker)],
            tool_execution_end: vec![marker_hook(&end_marker)],
            ..Default::default()
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        let _ = crate::agent::loop_::run_one_tool(
            crate::event::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "hello.txt"}),
            },
            ToolRegistry::standard(),
            session_path,
            crate::util::uuid::v7().to_string(),
            dir.clone(),
            PermissionGate::from_cli(false, None),
            hooks,
            Default::default(),
            tx,
            if plugin_origin {
                crate::agent::loop_::ToolCallOrigin::Plugin {
                    deadline: PLUGIN_TOOL_DEADLINE,
                }
            } else {
                crate::agent::loop_::ToolCallOrigin::Model
            },
        )
        .await;
        assert!(
            start_marker.exists(),
            "tool_execution_start must fire (plugin origin = {plugin_origin})"
        );
        assert!(
            end_marker.exists(),
            "tool_execution_end must fire (plugin origin = {plugin_origin})"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The reason the deadline is around `tool.execute` and not around
/// `run_one_tool`: a timed-out call must still close the hook pair
/// it opened. Wrapping the whole function would drop the future
/// after `tool_execution_start` fired, reproducing `87a81b4`.
#[tokio::test]
async fn a_timed_out_call_still_fires_tool_execution_end() {
    let dir = tmp();
    let session_path = dir.join("session.jsonl");
    std::fs::write(&session_path, "").unwrap();
    let start_marker = dir.join("start");
    let end_marker = dir.join("end");
    let hooks = HooksConfig {
        tool_execution_start: vec![marker_hook(&start_marker)],
        tool_execution_end: vec![marker_hook(&end_marker)],
        ..Default::default()
    };
    let (tx, _rx) = tokio::sync::mpsc::channel(64);
    let outcome = crate::agent::loop_::run_one_tool(
        crate::event::ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "sleep 30"}),
        },
        ToolRegistry::standard(),
        session_path,
        crate::util::uuid::v7().to_string(),
        dir.clone(),
        PermissionGate::from_cli(false, None),
        hooks,
        Default::default(),
        tx,
        crate::agent::loop_::ToolCallOrigin::Plugin {
            deadline: std::time::Duration::from_millis(300),
        },
    )
    .await;
    assert!(
        outcome.is_error,
        "a timeout is a failed call: {}",
        outcome.content
    );
    assert!(
        outcome.content.contains("plugin deadline"),
        "and it says so: {}",
        outcome.content
    );
    assert!(start_marker.exists(), "tool_execution_start fired");
    assert!(
        end_marker.exists(),
        "and tool_execution_end must fire too — the hook pair stays \
             balanced across a timeout"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_json_frame_survives_a_quote_in_the_output() {
    let _g = guard();
    let dir = tmp();
    std::fs::write(dir.join("q.txt"), "he said \"hi\"\n").unwrap();
    install(dispatch(&dir, Default::default()));
    let got = call_blocking("p", "read", r#"{"path":"q.txt"}"#);
    uninstall();
    let v: serde_json::Value = serde_json::from_str(&got)
        .unwrap_or_else(|e| panic!("a quote must not break the frame: {got} ({e})"));
    assert!(
        v["content"].as_str().unwrap().contains("he said \"hi\""),
        "{got}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
