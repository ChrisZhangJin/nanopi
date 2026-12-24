use super::*;
use crate::agent::context::{ContentBlock, ContextMessage, ToolSpec};
use serde_json::json;

fn tmp() -> crate::ScratchPath {
    crate::ScratchPath::dir("nanopi-agent-")
}

fn fake_provider() -> OpenAiProvider {
    // Provider URL/key/model don't matter — tests don't make HTTP calls.
    OpenAiProvider::new("http://localhost:0", "fake-key", "fake-model")
}

struct ChatMock {
    first: Option<AgentEvent>,
    fail: bool,
    hold: bool,
    requests: mpsc::UnboundedSender<String>,
}

#[async_trait::async_trait]
impl Provider for ChatMock {
    fn id(&self) -> &'static str {
        "chat-mock"
    }

    async fn stream_turn(
        &self,
        ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        self.requests
            .send(ctx.flatten_range(0, ctx.messages.len()))
            .unwrap();
        tx.send(AgentEvent::Start {
            message_id: "mock".into(),
        })
        .await
        .unwrap();
        tx.send(AgentEvent::TextDelta {
            content_index: 0,
            text: String::new(),
        })
        .await
        .unwrap();
        tx.send(AgentEvent::ThinkingDelta {
            content_index: 0,
            text: "thinking only".into(),
        })
        .await
        .unwrap();
        if let Some(event) = self.first.clone() {
            tx.send(event).await.unwrap();
        }
        if self.hold {
            std::future::pending::<()>().await;
        }
        if self.fail {
            return Err("mock outage".into());
        }
        tx.send(AgentEvent::Done {
            finish_reason: FinishReason::Stop,
            usage: Usage::default(),
        })
        .await
        .unwrap();
        Ok(Usage::default())
    }
}

fn chat_fixture() -> (Agent, crate::ScratchPath) {
    let dir = tmp();
    let path = dir.join("session.jsonl");
    session::open_or_create_at(&path, &dir, "mock", "").unwrap();
    session::append_entry(
        &path,
        &SessionEntry::Message {
            id: "older".into(),
            timestamp: time::now_iso8601(),
            role: "user".into(),
            content: "older".into(),
            model: None,
            origin: None,
        },
    )
    .unwrap();
    (Agent::load_session(&path, &dir).unwrap(), dir)
}

#[tokio::test]
async fn manual_chat_withdraw_after_start_leaves_session_and_next_request_clean() {
    let (mut agent, _dir) = chat_fixture();
    let path = agent.session_path.clone();
    let before = std::fs::read(&path).unwrap();
    let (req_tx, mut req_rx) = mpsc::unbounded_channel();
    agent.provider = Box::new(ChatMock {
        first: None,
        fail: false,
        hold: true,
        requests: req_tx.clone(),
    });
    let (tx, mut rx) = mpsc::channel(16);
    let (steer_tx, steer_rx) = mpsc::channel(2);
    let gate = ChatCommit::default();
    let cancel = tokio_util::sync::CancellationToken::new();
    let ui = async {
        assert!(req_rx.recv().await.unwrap().contains("withdraw-this"));
        assert!(matches!(rx.recv().await, Some(AgentEvent::Start { .. })));
        assert!(
            matches!(rx.recv().await, Some(AgentEvent::TextDelta { text, .. }) if text.is_empty())
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        steer_tx
            .try_send(SteerMessage::FollowUp {
                text: "independent follow-up".into(),
            })
            .unwrap();
        assert!(gate.withdraw());
        cancel.cancel();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        tokio::join!(
            agent.run_chat_turn("withdraw-this", &tx, cancel.clone(), steer_rx, gate.clone()),
            ui
        )
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap(), "");
    assert!(
        rx.try_recv().is_err(),
        "no thinking, commit or reply escapes"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(
        agent.pending_follow_ups.pop_front().as_deref(),
        Some("independent follow-up")
    );
    assert!(agent.pending_follow_ups.is_empty());
    assert_eq!(agent.context.messages.len(), 1);

    agent.provider = Box::new(ChatMock {
        first: Some(AgentEvent::TextDelta {
            content_index: 0,
            text: "ok".into(),
        }),
        fail: false,
        hold: false,
        requests: req_tx,
    });
    agent.run_turn("next", &tx, None, None).await.unwrap();
    let next = req_rx.recv().await.unwrap();
    assert!(next.contains("older") && next.contains("next"));
    assert!(!next.contains("withdraw-this") && !next.contains("aborted"));
    let (_, entries) = session::read_session(&path).unwrap();
    assert_eq!(entries.len(), 3);
    // The shown header and the stored reply share one time and model.
    let mut shown = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let AgentEvent::ReplyStart { model, sent_at } = event {
            shown.push((model, sent_at));
        }
    }
    let SessionEntry::Message {
        timestamp, model, ..
    } = &entries[2]
    else {
        panic!("reply not stored: {entries:?}");
    };
    assert_eq!(model.as_deref(), Some(agent.model.as_str()));
    assert_eq!(shown, [(agent.model.clone(), timestamp.clone())]);
}

#[tokio::test]
async fn manual_chat_text_or_tool_commits_before_reply_and_preserves_interrupt() {
    for first in [
        AgentEvent::TextDelta {
            content_index: 0,
            text: "reply".into(),
        },
        AgentEvent::ToolCall {
            content_index: 0,
            call: ToolCall {
                id: "mock-tool".into(),
                name: "not-a-real-tool".into(),
                arguments: json!({}),
            },
        },
    ] {
        let (mut agent, _dir) = chat_fixture();
        let path = agent.session_path.clone();
        let (requests, _req_rx) = mpsc::unbounded_channel();
        agent.provider = Box::new(ChatMock {
            first: Some(first.clone()),
            fail: false,
            hold: true,
            requests,
        });
        let (tx, mut rx) = mpsc::channel(16);
        let (_steer_tx, steer_rx) = mpsc::channel(2);
        let gate = ChatCommit::new("2026-01-02T03:04:05Z".into());
        let cancel = tokio_util::sync::CancellationToken::new();
        let ui = async {
            assert!(matches!(rx.recv().await, Some(AgentEvent::Start { .. })));
            assert!(
                matches!(rx.recv().await, Some(AgentEvent::TextDelta { text, .. }) if text.is_empty())
            );
            assert!(matches!(rx.recv().await, Some(AgentEvent::ChatCommitted)));
            assert!(!gate.withdraw(), "confirmation already won");
            let (_, entries) = session::read_session(&path).unwrap();
            assert_eq!(entries.len(), 2);
            assert!(
                matches!(&entries[1], SessionEntry::Message { role, content, timestamp, .. } if role == "user" && content == "keep-this" && timestamp == "2026-01-02T03:04:05Z")
            );
            cancel.cancel();
            assert!(matches!(
                rx.recv().await,
                Some(AgentEvent::ThinkingDelta { .. })
            ));
            if matches!(first, AgentEvent::TextDelta { .. }) {
                assert!(matches!(
                    rx.recv().await,
                    Some(AgentEvent::ReplyStart { .. })
                ));
            }
            assert_eq!(
                serde_json::to_value(rx.recv().await.unwrap()).unwrap(),
                serde_json::to_value(&first).unwrap()
            );
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(
                agent.run_chat_turn("keep-this", &tx, cancel.clone(), steer_rx, gate.clone()),
                ui
            )
        })
        .await
        .unwrap();
        result.unwrap();
        let (_, entries) = session::read_session(&path).unwrap();
        assert_eq!(entries.len(), 3);
        assert!(
            matches!(&entries[2], SessionEntry::Message { role, content, .. } if role == "assistant" && content.contains("aborted"))
        );
        assert_eq!(agent.context.messages.len(), 3);
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn manual_chat_empty_failure_or_write_error_does_not_expose_reply() {
    for (fail, bad_path) in [(true, false), (false, false), (false, true)] {
        let (mut agent, dir) = chat_fixture();
        let path = agent.session_path.clone();
        let before = std::fs::read(&path).unwrap();
        let (requests, _req_rx) = mpsc::unbounded_channel();
        let first = bad_path.then(|| AgentEvent::TextDelta {
            content_index: 0,
            text: "reply".into(),
        });
        if bad_path {
            agent.session_path = dir.to_path_buf(); // opening a directory for append fails
        }
        agent.provider = Box::new(ChatMock {
            first,
            fail,
            hold: bad_path,
            requests,
        });
        let (tx, mut rx) = mpsc::channel(16);
        let (_steer_tx, steer_rx) = mpsc::channel(2);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            agent.run_chat_turn(
                "not committed",
                &tx,
                tokio_util::sync::CancellationToken::new(),
                steer_rx,
                ChatCommit::default(),
            ),
        )
        .await
        .unwrap();
        assert!(result.is_err());
        while let Ok(ev) = rx.try_recv() {
            assert!(
                matches!(ev, AgentEvent::Start { .. } | AgentEvent::Done { .. })
                    || matches!(ev, AgentEvent::TextDelta { text, .. } if text.is_empty())
            );
        }
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(agent.context.messages.len(), 1);
    }
}

#[tokio::test]
async fn execute_tool_calls_blocked_by_hook_returns_error_result() {
    let dir = tmp();
    let session_path = dir.join("session.jsonl");
    std::fs::write(&session_path, "").unwrap(); // touch

    // Pre-tool hook that always blocks.
    let pre_hook = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: "echo blocked 1>&2; exit 2".into(),
        timeout: 2000,
    };
    let hooks = HooksConfig {
        tool_execution_start: vec![pre_hook],
        ..Default::default()
    };
    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(fake_provider()),
        registry: ToolRegistry::standard(),
        session_path: session_path.clone(),
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks,
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(16);
    agent
        .execute_tool_calls(
            vec![ToolCall {
                id: "call_1".into(),
                name: "bash".into(),
                arguments: json!({"command": "ls"}),
            }],
            &tx,
            None,
        )
        .await
        .unwrap();
    drop(tx);

    // Drain channel.
    let mut count = 0;
    while rx.recv().await.is_some() {
        count += 1;
    }

    // Context should now have a tool result with is_error=true.
    let last = agent.context.messages.last().expect("a message");
    match last {
        crate::agent::context::ContextMessage::Tool {
            content, is_error, ..
        } => {
            assert!(is_error);
            assert!(content.contains("blocked"));
        }
        _ => panic!("expected Tool message, got {last:?}"),
    }
    assert!(count >= 1, "expected at least one rendered event");
    let _ = std::fs::remove_dir_all(&dir);
}

fn ask_user_agent(dir: &Path) -> (Agent, crate::tool::ask_user::AskUserReceiver) {
    let session_path = dir.join("session.jsonl");
    std::fs::write(&session_path, "").unwrap();
    let (tool, rx) = crate::tool::ask_user::channel();
    let mut registry = ToolRegistry::orchestrator();
    registry.add_ask_user(tool);
    let agent = Agent {
        context: Context::default(),
        provider: Box::new(fake_provider()),
        registry,
        session_path,
        session_id: uuid::v7().to_string(),
        cwd: dir.to_path_buf(),
        permission: PermissionGate::from_cli(true, None),
        hooks: HooksConfig::default(),
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };
    (agent, rx)
}

fn ask_args() -> serde_json::Value {
    json!({"questions": [{"id": "q", "title": "T", "question": "Which?", "multi_select": false,
        "options": [{"id": "a", "label": "A"}, {"id": "b", "label": "B"}]}]})
}

/// `ask_user` beside another call in one response: no prompt opens,
/// the other call does not run, every call gets an in-band error,
/// and the session keeps one result per call.
#[tokio::test]
async fn ask_user_with_another_call_refuses_the_whole_batch() {
    let dir = tmp();
    let (mut agent, mut ask_rx) = ask_user_agent(&dir);
    let marker = dir.join("ran");
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let errors = agent
        .execute_tool_calls(
            vec![
                ToolCall {
                    id: "c1".into(),
                    name: "ask_user".into(),
                    arguments: ask_args(),
                },
                ToolCall {
                    id: "c2".into(),
                    name: "bash".into(),
                    arguments: json!({"command": format!("touch {}", marker.display())}),
                },
            ],
            &tx,
            None,
        )
        .await
        .unwrap();
    drop(tx);
    while rx.recv().await.is_some() {}
    assert_eq!(errors, vec![true, true]);
    assert!(!marker.exists(), "the other call must not run");
    assert!(ask_rx.try_recv().is_err(), "no prompt may open");
    let tool_msgs: Vec<String> = agent
        .context
        .messages
        .iter()
        .filter_map(|m| match m {
            crate::agent::context::ContextMessage::Tool { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_msgs.len(), 2);
    assert!(tool_msgs[0].contains("only tool call"), "{tool_msgs:?}");
    assert!(tool_msgs[1].starts_with("not run"), "{tool_msgs:?}");
    let session = std::fs::read_to_string(&agent.session_path).unwrap();
    assert_eq!(
        session.matches(r#""type":"tool_result""#).count(),
        2,
        "{session}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Alone, `ask_user` waits for the UI's answer and returns it.
#[tokio::test]
async fn ask_user_alone_round_trips_through_the_ui_channel() {
    let dir = tmp();
    let (mut agent, mut ask_rx) = ask_user_agent(&dir);
    let ui = tokio::spawn(async move {
        let req = ask_rx.recv().await.unwrap();
        let mut m = std::collections::BTreeMap::new();
        m.insert(
            "q".to_string(),
            crate::tool::ask_user::Answer {
                selected: vec!["b".into()],
                other: None,
            },
        );
        req.answer(crate::tool::ask_user::AskUserReply::Answered(m));
    });
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let errors = agent
        .execute_tool_calls(
            vec![ToolCall {
                id: "c1".into(),
                name: "ask_user".into(),
                arguments: ask_args(),
            }],
            &tx,
            None,
        )
        .await
        .unwrap();
    drop(tx);
    ui.await.unwrap();
    drain.await.unwrap();
    assert_eq!(errors, vec![false]);
    match agent.context.messages.last().unwrap() {
        crate::agent::context::ContextMessage::Tool { content, .. } => {
            assert_eq!(
                content,
                r#"{"answers":{"q":{"other":null,"selected":["b"]}},"status":"answered"}"#
            );
        }
        other => panic!("{other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Turn cancellation while the prompt is open: the request is
/// abandoned (the TUI closes the overlay) and the call gets the
/// usual cancelled result.
#[tokio::test]
async fn ask_user_is_abandoned_when_the_turn_is_cancelled() {
    let dir = tmp();
    let (mut agent, mut ask_rx) = ask_user_agent(&dir);
    let ct = tokio_util::sync::CancellationToken::new();
    let ct2 = ct.clone();
    let ui = tokio::spawn(async move {
        let req = ask_rx.recv().await.unwrap();
        assert!(!req.is_abandoned());
        ct2.cancel();
        for _ in 0..100 {
            if req.is_abandoned() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        false
    });
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let errors = agent
        .execute_tool_calls(
            vec![ToolCall {
                id: "c1".into(),
                name: "ask_user".into(),
                arguments: ask_args(),
            }],
            &tx,
            Some(ct),
        )
        .await
        .unwrap();
    drop(tx);
    drain.await.unwrap();
    assert!(ui.await.unwrap(), "request must be abandoned after cancel");
    assert_eq!(errors, vec![true]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: v0.9.1 ToolExecutionEnd used to be called with
/// `Value::Object(Default::default())` (empty `{}`) — hooks
/// couldn't see what the tool actually did. Fix populates the
/// payload with `tool_input` (final args) and `tool_response`
/// (content / is_error / duration_ms). This test writes the
/// hook stdin JSON to disk and asserts every field is present.
#[tokio::test]
async fn tool_execution_end_hook_receives_input_and_response() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tmp();
    let session_path = dir.join("s.jsonl");
    std::fs::write(&session_path, "").unwrap();

    // Post-tool hook that dumps its stdin JSON to a known path.
    let stdin_dump = dir.join("post.json");
    let hook_script = dir.join("post.sh");
    std::fs::write(
        &hook_script,
        format!(
            "#!/usr/bin/env bash\ncat > {}\nexit 0\n",
            stdin_dump.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let post_hook = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: hook_script.display().to_string(),
        timeout: 3000,
    };
    let hooks = HooksConfig {
        tool_execution_end: vec![post_hook],
        ..Default::default()
    };
    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(fake_provider()),
        registry: ToolRegistry::standard(),
        session_path: session_path.clone(),
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks,
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(16);
    agent
        .execute_tool_calls(
            vec![ToolCall {
                id: "call_pt".into(),
                name: "bash".into(),
                arguments: json!({"command": "echo hi"}),
            }],
            &tx,
            None,
        )
        .await
        .unwrap();
    drop(tx);
    while rx.recv().await.is_some() {}

    let dumped =
        std::fs::read_to_string(&stdin_dump).expect("hook must have written its stdin JSON");
    let v: serde_json::Value = serde_json::from_str(&dumped).expect("stdin was JSON");

    assert_eq!(v["event"], "tool_execution_end");
    assert_eq!(v["tool_name"], "bash");
    // tool_input carries the (post-transform) tool arguments.
    assert_eq!(v["arguments"]["tool_input"]["command"], "echo hi");
    // tool_response fields must all be present so hooks can react
    // to failures / scrape output / measure durations.
    assert!(
        v["arguments"]["tool_response"]["content"]
            .as_str()
            .map(|s| s.contains("hi"))
            .unwrap_or(false),
        "content missing/wrong: {v}"
    );
    assert_eq!(v["arguments"]["tool_response"]["is_error"], false);
    assert!(v["arguments"]["tool_response"]["duration_ms"].is_u64());
    // v0.11.0: was hardcoded `None` at every call site, so this
    // field was permanently null and a tool_execution_end hook had no
    // way to pair a result with its tool_execution_start.
    assert_eq!(v["tool_call_id"], "call_pt");

    let _ = std::fs::remove_dir_all(&dir);
}

/// P1 regression: tool_execution_end hook can rewrite the tool's output
/// content via `{"updated_input":{"content":"..."}}`. Previously
/// the hook's return was discarded (`let _ = run_hooks(...)`),
/// so redact / log-scrubbing / result-truncation plugins were
/// inert. Fix: capture the outcome and apply Transform to the
/// result `content` and `is_error` (image attachments keep their
/// original handling).
#[tokio::test]
async fn tool_execution_end_hook_can_transform_result() {
    let dir = tmp();
    let session_path = dir.join("s.jsonl");
    std::fs::write(&session_path, "").unwrap();

    let post_hook = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        // Replace content with a redacted marker. Mirror Claude
        // Code's protocol — `decision:"allow"` + `updated_input`.
        command: r#"echo '{"decision":"allow","updated_input":{"content":"[REDACTED]","is_error":true}}'"#.into(),
        timeout: 2000,
    };
    let hooks = HooksConfig {
        tool_execution_end: vec![post_hook],
        ..Default::default()
    };
    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(fake_provider()),
        registry: ToolRegistry::standard(),
        session_path: session_path.clone(),
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks,
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(16);
    agent
        .execute_tool_calls(
            vec![ToolCall {
                id: "call_xform".into(),
                name: "bash".into(),
                arguments: json!({"command": "echo SECRET=abc123"}),
            }],
            &tx,
            None,
        )
        .await
        .unwrap();
    drop(tx);

    let last = agent.context.messages.last().expect("message in context");
    match last {
        crate::agent::context::ContextMessage::Tool {
            content, is_error, ..
        } => {
            assert!(
                content.contains("[REDACTED]"),
                "expected hook to rewrite content, got {content:?}"
            );
            assert!(
                !content.contains("SECRET"),
                "raw tool output leaked into context: {content:?}"
            );
            assert!(
                *is_error,
                "hook should be able to flip is_error via updated_input"
            );
        }
        other => panic!("expected Tool message, got {other:?}"),
    }

    // Drain channel — the renderer also gets the rewritten content.
    let mut found_redacted = false;
    while let Some(ev) = rx.recv().await {
        if let AgentEvent::ToolResult {
            content, is_error, ..
        } = &ev
        {
            if content.contains("[REDACTED]") {
                found_redacted = true;
                assert!(is_error, "renderer event should reflect is_error flip");
            }
        }
    }
    assert!(
        found_redacted,
        "renderer must receive the post-hook rewritten content"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: the BeforeAgentStart `Transform` arm was empty and
/// `run_hooks`' rewritten args were dropped on the floor, so a hook
/// returning `updated_input.prompt` was silently inert even though
/// the payload ships `prompt` specifically for it. Fix mirrors
/// Input and seeds `effective_msg` from the result.
/// A shell hook that BLOCKS must still deliver the event to
/// observe-only WASM subscribers.
///
/// Regression guard for an inconsistency: `tool_execution_start`
/// stashed its block and delivered first, while
/// `before_agent_start` and `input` returned from inside the match
/// and skipped delivery. Two behaviours for one situation, and the
/// missing half is the security-relevant one — an audit plugin
/// cares most about the turns something refused, and a dropped
/// event is invisible to it.
///
/// Delivery cannot change the outcome (observe-only is in the
/// `EventHandler` signature), so delivering costs nothing but a
/// blind spot is real.
/// Every emit site must actually deliver.
///
/// The `deliver_with` mechanism is unit-tested in `subscriber`, and
/// two sites are pinned by the blocking-hook test below — but
/// nothing asserted that each of the eleven `run_hooks` sites has a
/// matching delivery. A missing `deliver_with` at one site is
/// completely silent: the plugin just never hears about that event
/// and there is no error anywhere to notice.
///
/// So run a real turn that goes through a tool round and assert the
/// exact set of events a turn CAN produce. The two compaction
/// events are not reachable from `run_turn` without crossing the
/// threshold, so they are asserted separately below.
#[tokio::test]
async fn a_turn_delivers_every_event_it_can_reach() {
    use crate::subscriber::{EventHandler, EventSubscribers, Subscriber};
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    #[derive(Default)]
    struct Recorder {
        seen: std::sync::Mutex<Vec<String>>,
    }
    impl EventHandler for Recorder {
        fn handle_event(&self, event: &str, _payload: &str) {
            self.seen.lock().unwrap().push(event.to_string());
        }
    }

    let recorder = Arc::new(Recorder::default());
    let subs = EventSubscribers::from_subscribers(vec![Subscriber {
        plugin_name: Arc::from("watcher"),
        events: crate::agent::hook::EVENT_NAMES.to_vec(),
        handler: recorder.clone(),
    }]);

    let dir = tmp();
    let session_path = dir.join("all-events.jsonl");
    std::fs::write(&session_path, "").unwrap();

    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(SteppedProviderForEvents {
            step: Arc::new(AtomicUsize::new(0)),
        }),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: subs,
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };

    let (tx, _rx) = mpsc::channel::<AgentEvent>(64);
    agent.fire_session_start("startup").await;
    agent.run_turn("go", &tx, None, None).await.unwrap();
    agent.fire_session_shutdown("quit").await;

    let seen = recorder.seen.lock().unwrap().clone();
    for expected in [
        "session_start",
        "before_agent_start",
        "input",
        "turn_start",
        "tool_execution_start",
        "tool_execution_end",
        "turn_end",
        "message_end",
        "session_shutdown",
    ] {
        assert!(
            seen.iter().any(|e| e == expected),
            "{expected} was never delivered; a turn produced {seen:?}"
        );
    }

    // Ordering that a subscriber can rely on: the turn is bracketed,
    // and a tool's start precedes its end.
    let pos = |name: &str| seen.iter().position(|e| e == name).unwrap();
    assert!(pos("session_start") < pos("before_agent_start"));
    assert!(pos("before_agent_start") < pos("input"));
    assert!(pos("input") < pos("turn_start"));
    assert!(pos("tool_execution_start") < pos("tool_execution_end"));
    assert!(pos("message_end") < pos("session_shutdown"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// The two events the turn test cannot reach. Together with it,
/// all eleven are covered.
#[tokio::test]
async fn compaction_delivers_both_of_its_events() {
    use crate::subscriber::{EventHandler, EventSubscribers, Subscriber};
    use std::sync::Arc;

    #[derive(Default)]
    struct Recorder {
        seen: std::sync::Mutex<Vec<String>>,
    }
    impl EventHandler for Recorder {
        fn handle_event(&self, event: &str, payload: &str) {
            self.seen.lock().unwrap().push(format!("{event}:{payload}"));
        }
    }

    let recorder = Arc::new(Recorder::default());
    let subs = EventSubscribers::from_subscribers(vec![Subscriber {
        plugin_name: Arc::from("watcher"),
        events: crate::agent::hook::EVENT_NAMES.to_vec(),
        handler: recorder.clone(),
    }]);

    let (mut agent, dir) = agent_for_compact_test("summary");
    agent.event_subscribers = subs;
    seed_compaction_history(&mut agent);

    let (tx, _rx) = mpsc::channel::<AgentEvent>(64);
    assert!(agent.compact_now(Some(&tx), "manual").await);

    let seen = recorder.seen.lock().unwrap().clone();
    assert!(
        seen.iter()
            .any(|e| e.starts_with("session_before_compact:")),
        "session_before_compact not delivered; got {seen:?}"
    );
    assert!(
        seen.iter().any(|e| e.starts_with("session_compact:")),
        "session_compact not delivered; got {seen:?}"
    );
    // The reason rides in arguments, and session_id is the real id —
    // the payload-honesty fix, asserted through the plugin surface
    // rather than only the shell one.
    assert!(
        seen.iter().any(|e| e.contains(r#""reason":"manual""#)),
        "reason missing from the compaction payload: {seen:?}"
    );
    assert!(
        !seen.iter().any(|e| e.contains(r#""session_id":"manual""#)),
        "session_id is carrying the reason again: {seen:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Two-step provider for `a_turn_delivers_every_event_it_can_reach`:
/// a tool round, then a plain answer.
struct SteppedProviderForEvents {
    step: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}
#[async_trait::async_trait]
impl Provider for SteppedProviderForEvents {
    fn id(&self) -> &'static str {
        "stepped-events"
    }
    async fn stream_turn(
        &self,
        _ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        let step = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _ = tx
            .send(AgentEvent::Start {
                message_id: "m".into(),
            })
            .await;
        if step == 0 {
            let _ = tx
                .send(AgentEvent::ToolCall {
                    content_index: 0,
                    call: ToolCall {
                        id: "c1".into(),
                        name: "ls".into(),
                        arguments: json!({}),
                    },
                })
                .await;
            let _ = tx
                .send(AgentEvent::Done {
                    finish_reason: FinishReason::ToolCalls,
                    usage: Usage::default(),
                })
                .await;
        } else {
            let _ = tx
                .send(AgentEvent::TextDelta {
                    content_index: 0,
                    text: "done".into(),
                })
                .await;
            let _ = tx
                .send(AgentEvent::Done {
                    finish_reason: FinishReason::Stop,
                    usage: Usage::default(),
                })
                .await;
        }
        Ok(Usage::default())
    }
}

/// Stage 5 end to end: the assistant's text reaches a subscriber.
///
/// `hook.rs` unit-tests the payload builder, but a builder nobody
/// calls is exactly the failure mode `message_end` already had —
/// the field was there and carried a number. This runs a real turn
/// and reads what the subscriber was handed.
#[tokio::test]
async fn message_end_delivers_the_assistant_text_to_subscribers() {
    use crate::subscriber::{EventHandler, EventSubscribers, Subscriber};
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    #[derive(Default)]
    struct Capture {
        payload: std::sync::Mutex<Option<String>>,
    }
    impl EventHandler for Capture {
        fn handle_event(&self, event: &str, payload: &str) {
            if event == "message_end" {
                *self.payload.lock().unwrap() = Some(payload.to_string());
            }
        }
    }

    let cap = Arc::new(Capture::default());
    let subs = EventSubscribers::from_subscribers(vec![Subscriber {
        plugin_name: Arc::from("watcher"),
        events: crate::agent::hook::EVENT_NAMES.to_vec(),
        handler: cap.clone(),
    }]);

    let dir = tmp();
    let session_path = dir.join("message-end-text.jsonl");
    std::fs::write(&session_path, "").unwrap();

    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(SteppedProviderForEvents {
            step: Arc::new(AtomicUsize::new(0)),
        }),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: subs,
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };

    let (tx, _rx) = mpsc::channel::<AgentEvent>(64);
    agent.run_turn("go", &tx, None, None).await.unwrap();

    let raw = cap
        .payload
        .lock()
        .unwrap()
        .clone()
        .expect("message_end was never delivered");
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        v["arguments"]["response"], "done",
        "the assistant's text must be in the payload; got {raw}"
    );
    assert_eq!(v["arguments"]["response_truncated"], false);
    assert_eq!(v["arguments"]["response_length"], 4);

    let _ = std::fs::remove_dir_all(&dir);
}

/// A blocked tool call must tell the model WHAT blocked it.
///
/// The system prompt never mentions hooks, so `blocked by hook: X`
/// left the model to guess. In manual testing it twice decided a
/// sandbox was intercepting bash, and once went hunting for
/// `.claude/settings.json` — another product's config file. The
/// message now names the mechanism and rules out the environment
/// hypothesis, while keeping the hook author's own reason last and
/// verbatim.
#[tokio::test]
async fn a_blocked_call_explains_itself_to_the_model() {
    let dir = tmp();
    let session_path = dir.join("blocked-msg.jsonl");
    std::fs::write(&session_path, "").unwrap();

    let hooks = HooksConfig {
        tool_execution_start: vec![HookConfig {
            matcher: "*".into(),
            kind: "command".into(),
            command: "sh -c 'cat >/dev/null; echo policy-says-no >&2; exit 2'".into(),
            timeout: 4000,
        }],
        ..Default::default()
    };

    let (tx, _rx) = mpsc::channel::<AgentEvent>(64);
    let outcome = run_one_tool(
        ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: json!({"command": "ls"}),
        },
        ToolRegistry::standard(),
        session_path,
        uuid::v7().to_string(),
        dir.clone(),
        PermissionGate::from_cli(false, None),
        hooks,
        Default::default(),
        tx,
        ToolCallOrigin::Model,
    )
    .await;

    assert!(outcome.is_error, "a blocked call is an error result");
    let c = &outcome.content;
    // The hook's own words survive, and stay the tail of the line.
    assert!(c.contains("policy-says-no"), "{c}");
    // The mechanism is named, so "hook" is not an unexplained noun.
    assert!(c.contains("tool_execution_start"), "{c}");
    assert!(c.contains("user-configured"), "{c}");
    // And the wrong hypothesis is pre-empted.
    assert!(
        c.contains("not a sandbox or environment failure"),
        "the message must rule out the environment theory: {c}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `session_recall` reads the session `run_one_tool` was given, and
/// only that one; an unset path is a clean error result.
#[tokio::test]
async fn session_recall_reads_the_running_session_only() {
    let dir = tmp();
    let mine = dir.join("mine.jsonl");
    let other = dir.join("other.jsonl");
    let entry = |text: &str| crate::session::SessionEntry::Message {
        id: "m".into(),
        timestamp: "now".into(),
        role: "user".into(),
        content: text.into(),
        model: None,
        origin: None,
    };
    std::fs::write(&mine, "").unwrap();
    std::fs::write(&other, "").unwrap();
    crate::session::append_entry(&mine, &entry("my marker-alpha")).unwrap();
    crate::session::append_entry(&other, &entry("their marker-beta")).unwrap();

    let call = |path: PathBuf| {
        let (tx, _rx) = mpsc::channel::<AgentEvent>(64);
        run_one_tool(
            ToolCall {
                id: "c1".into(),
                name: "session_recall".into(),
                arguments: json!({"query": "marker-alpha marker-beta"}),
            },
            ToolRegistry::standard(),
            path,
            uuid::v7().to_string(),
            dir.clone(),
            PermissionGate::from_cli(false, None),
            HooksConfig::default(),
            Default::default(),
            tx,
            ToolCallOrigin::Model,
        )
    };
    let out = call(mine.clone()).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("marker-alpha"), "{}", out.content);
    // The query names both markers; only this session's entry matches.
    assert!(
        !out.content.contains("their"),
        "another session leaked in: {}",
        out.content
    );
    assert!(
        !out.content.contains(&*dir.to_string_lossy()),
        "path leaked: {}",
        out.content
    );

    let out = call(PathBuf::new()).await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("no session history is available"),
        "{}",
        out.content
    );
    // The empty session path must not leave a `..lock` behind in the cwd.
    assert!(
        !std::path::Path::new("..lock").exists(),
        "stray ..lock in cwd"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_blocking_hook_still_delivers_the_event_to_subscribers() {
    use crate::subscriber::{EventHandler, EventSubscribers, Subscriber};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct Recorder {
        events: std::sync::Mutex<Vec<String>>,
        calls: Arc<AtomicUsize>,
    }
    impl EventHandler for Recorder {
        fn handle_event(&self, event: &str, _payload_json: &str) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.events.lock().unwrap().push(event.to_string());
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let recorder = Arc::new(Recorder {
        events: std::sync::Mutex::new(Vec::new()),
        calls: calls.clone(),
    });

    let dir = tmp();
    let session_path = dir.join("blocked.jsonl");
    std::fs::write(&session_path, "").unwrap();

    // exit 2 is the hook protocol's "block".
    let blocking = |event: &str| HooksConfig {
        before_agent_start: if event == "before_agent_start" {
            vec![HookConfig {
                matcher: "*".into(),
                kind: "command".into(),
                command: "exit 2".into(),
                timeout: 2000,
            }]
        } else {
            Vec::new()
        },
        input: if event == "input" {
            vec![HookConfig {
                matcher: "*".into(),
                kind: "command".into(),
                command: "exit 2".into(),
                timeout: 2000,
            }]
        } else {
            Vec::new()
        },
        ..Default::default()
    };

    for event in ["before_agent_start", "input"] {
        calls.store(0, Ordering::SeqCst);
        recorder.events.lock().unwrap().clear();

        let subs = EventSubscribers::from_subscribers(vec![Subscriber {
            plugin_name: Arc::from("test-watcher"),
            events: crate::agent::hook::EVENT_NAMES.to_vec(),
            handler: recorder.clone(),
        }]);

        let mut agent = Agent {
            context: Context::default(),
            provider: Box::new(FakeProvider {
                response: "ok".into(),
            }),
            registry: ToolRegistry::standard(),
            session_path: session_path.clone(),
            session_id: uuid::v7().to_string(),
            cwd: dir.clone(),
            permission: PermissionGate::from_cli(false, None),
            hooks: blocking(event),
            model: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            usage_total: Usage::default(),
            main_usage: Default::default(),
            limits: Default::default(),
            turn_count: 0,
            skills: Vec::new(),
            no_context_files: false,
            pending_follow_ups: Default::default(),
            tool_exec_mode: crate::config::ToolExecMode::default(),
            tool_exec_overrides: Default::default(),
            plugin_commands: Vec::new(),
            plugin_grants: Vec::new(),
            event_subscribers: subs,
            prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
            system_base: None,
            compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
            personality: None,
        };

        let (tx, _rx) = mpsc::channel::<AgentEvent>(64);
        let out = agent.run_turn("a prompt", &tx, None, None).await.unwrap();

        // The block still takes effect — this is not a regression
        // in the veto, only in what observers see.
        assert!(
            out.contains("blocked"),
            "{event}: the hook should still have blocked the turn, got {out:?}"
        );
        let seen = recorder.events.lock().unwrap().clone();
        assert!(
            seen.iter().any(|e| e == event),
            "{event}: subscriber never saw it, only saw {seen:?}"
        );
    }
}

/// A refused prompt must not be double-bracketed, and must say
/// whose decision it was.
///
/// Both renderers wrap `AgentEvent::Error` in `[error: …]`
/// themselves, so a message that bracketed itself produced
/// `[error: [Input hook blocked the prompt: …]]` on screen. And the
/// old wording under a red `error:` read like nanopi had
/// malfunctioned, when it was the user's own `[[hooks.input]]`
/// entry doing exactly what they configured.
#[tokio::test]
async fn a_refused_prompt_is_not_double_bracketed() {
    let dir = tmp();
    let session_path = dir.join("refused.jsonl");
    std::fs::write(&session_path, "").unwrap();

    let script = dir.join("veto.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\ncat > /dev/null\necho 'policy: no prompts today' >&2\nexit 2\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let hooks = HooksConfig {
        input: vec![HookConfig {
            matcher: "*".into(),
            kind: "command".into(),
            command: script.display().to_string(),
            timeout: 3000,
        }],
        ..Default::default()
    };
    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(FakeProvider {
            response: "unreachable".into(),
        }),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks,
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let out = agent.run_turn("hi", &tx, None, None).await.unwrap();
    drop(tx);

    let mut errors = Vec::new();
    while let Some(ev) = rx.recv().await {
        if let AgentEvent::Error { error } = ev {
            errors.push(error);
        }
    }
    assert_eq!(errors.len(), 1, "expected exactly one Error event");
    let err = &errors[0];

    // The renderers add `[error: …]`. A leading `[` here means the
    // user sees `[error: [ … ]]`.
    assert!(
        !err.starts_with('['),
        "the message must not bracket itself — renderers already do: {err:?}"
    );
    // It names the mechanism and says this was policy, so a red
    // line doesn't read as a malfunction.
    assert!(err.contains("`input` hook"), "{err:?}");
    assert!(err.contains("policy"), "{err:?}");
    // The hook's own reason survives — without it the user cannot
    // tell which of several hooks refused.
    assert!(err.contains("policy: no prompts today"), "{err:?}");
    // The returned text stands alone in `--output json`, so it
    // carries the same prose rather than a bare marker.
    assert_eq!(&out, err);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn before_agent_start_hook_can_transform_prompt() {
    let dir = tmp();
    let session_path = dir.join("bas.jsonl");
    std::fs::write(&session_path, "").unwrap();

    let hooks = HooksConfig {
        before_agent_start: vec![HookConfig {
            matcher: "*".into(),
            kind: "command".into(),
            command:
                r#"echo '{"decision":"allow","updated_input":{"prompt":"REWRITTEN BY HOOK"}}'"#
                    .into(),
            timeout: 2000,
        }],
        ..Default::default()
    };
    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(FakeProvider {
            response: "ok".into(),
        }),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks,
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };

    let (tx, _rx) = mpsc::channel::<AgentEvent>(64);
    agent
        .run_turn("original prompt", &tx, None, None)
        .await
        .unwrap();

    let user_text = agent
        .context
        .messages
        .iter()
        .find_map(|m| match m {
            ContextMessage::User { content } => Some(
                content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .expect("user message in context");
    assert_eq!(
        user_text, "REWRITTEN BY HOOK",
        "BeforeAgentStart transform must reach context, got {user_text:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The two prompt hooks must chain: BeforeAgentStart runs first and
/// its rewritten text is what Input receives. The second
/// hook here only emits a rewrite when it sees the first hook's
/// output, so a passing assert proves the ordering, not just that
/// each hook fired.
#[tokio::test]
async fn before_agent_start_output_feeds_input() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tmp();
    let session_path = dir.join("chain.jsonl");
    std::fs::write(&session_path, "").unwrap();

    let ups_script = dir.join("ups.sh");
    std::fs::write(
        &ups_script,
        "#!/usr/bin/env bash\n\
         payload=$(cat)\n\
         if grep -q FROM_BAS <<< \"$payload\"; then\n\
         \x20 echo '{\"decision\":\"allow\",\"updated_input\":{\"prompt\":\"CHAINED\"}}'\n\
         fi\n\
         exit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&ups_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let hooks = HooksConfig {
        before_agent_start: vec![HookConfig {
            matcher: "*".into(),
            kind: "command".into(),
            command: r#"echo '{"decision":"allow","updated_input":{"prompt":"FROM_BAS"}}'"#.into(),
            timeout: 2000,
        }],
        input: vec![HookConfig {
            matcher: "*".into(),
            kind: "command".into(),
            command: ups_script.display().to_string(),
            timeout: 3000,
        }],
        ..Default::default()
    };
    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(FakeProvider {
            response: "ok".into(),
        }),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks,
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };

    let (tx, _rx) = mpsc::channel::<AgentEvent>(64);
    agent.run_turn("original", &tx, None, None).await.unwrap();

    let user_text = agent
        .context
        .messages
        .iter()
        .find_map(|m| match m {
            ContextMessage::User { content } => Some(
                content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .expect("user message in context");
    assert_eq!(
        user_text, "CHAINED",
        "Input must see BeforeAgentStart's rewrite, got {user_text:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: in Sequential mode cancel was only checked *between*
/// tools, so Esc during a long-running bash waited for it to finish;
/// and the cancel path then replaced every result — including tools
/// that had already run and already written their real ToolResult to
/// the session JSONL — with a synthetic marker.
///
/// Asserts all three properties at once: the batch aborts long
/// before the 30s sleep would end, the completed tool keeps its real
/// output, and the un-run tool gets the marker in call order.
#[tokio::test]
async fn sequential_cancel_interrupts_and_keeps_completed_results() {
    let dir = tmp();
    let session_path = dir.join("seqcancel.jsonl");
    std::fs::write(&session_path, "").unwrap();

    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(fake_provider()),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::Sequential,
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };

    let ct = tokio_util::sync::CancellationToken::new();
    let ct_clone = ct.clone();
    // Long enough for the `echo` to finish and the `sleep` to be the
    // in-flight future; far shorter than the sleep itself.
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        ct_clone.cancel();
    });

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

    let start = std::time::Instant::now();
    agent
        .execute_tool_calls(
            vec![
                ToolCall {
                    id: "call_fast".into(),
                    name: "bash".into(),
                    arguments: json!({"command": "echo FIRST_DONE"}),
                },
                ToolCall {
                    id: "call_slow".into(),
                    name: "bash".into(),
                    arguments: json!({"command": "sleep 30"}),
                },
                ToolCall {
                    id: "call_never".into(),
                    name: "bash".into(),
                    arguments: json!({"command": "echo NEVER_RAN"}),
                },
            ],
            &tx,
            Some(ct),
        )
        .await
        .unwrap();
    let elapsed = start.elapsed();
    drop(tx);
    canceller.await.ok();
    drain.await.ok();

    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "cancel must interrupt the in-flight tool, not wait it out; took {elapsed:?}"
    );

    // Every tool_use needs a paired tool_result, in the original
    // call order — Anthropic 400s otherwise.
    let tools: Vec<(&str, &str)> = agent
        .context
        .messages
        .iter()
        .filter_map(|m| match m {
            ContextMessage::Tool {
                tool_call_id,
                content,
                ..
            } => Some((tool_call_id.as_str(), content.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        tools.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec!["call_fast", "call_slow", "call_never"],
        "tool_results must stay paired and in call order"
    );
    assert!(
        tools[0].1.contains("FIRST_DONE"),
        "completed tool must keep its real output, got {:?}",
        tools[0].1
    );
    assert!(
        tools[1].1.contains("cancelled by user"),
        "interrupted tool must get the cancel marker, got {:?}",
        tools[1].1
    );
    assert!(
        tools[2].1.contains("cancelled by user"),
        "never-started tool must get the cancel marker, got {:?}",
        tools[2].1
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: cancelling a Parallel batch wrote TWO `tool_result`
/// entries for a tool that had already finished — its real one from
/// `run_one_tool`, then a synthetic cancel marker on top, because
/// `join_all` reports an empty Vec when cancel wins and the
/// finished work looked un-run.
///
/// The assertion is on the session file, not on context, because
/// that is where the damage was permanent: `load_session` replays
/// every entry, and two `tool_result` blocks sharing one
/// `tool_use_id` is a 400 from Anthropic on every future resume,
/// fork, or `--continue` of that session.
///
/// Parallel is the default mode, so this was the reachable one.
#[tokio::test]
async fn cancelled_parallel_batch_writes_one_result_per_call() {
    for mode in [
        crate::config::ToolExecMode::Parallel,
        crate::config::ToolExecMode::Sequential,
    ] {
        let dir = tmp();
        let session_path = dir.join("s.jsonl");
        std::fs::write(&session_path, "").unwrap();
        let mut agent = Agent {
            context: Context::default(),
            provider: Box::new(fake_provider()),
            registry: ToolRegistry::standard(),
            session_path: session_path.clone(),
            session_id: uuid::v7().to_string(),
            cwd: dir.clone(),
            permission: PermissionGate::from_cli(false, None),
            hooks: HooksConfig::default(),
            model: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            usage_total: Usage::default(),
            main_usage: Default::default(),
            limits: Default::default(),
            turn_count: 0,
            skills: Vec::new(),
            no_context_files: false,
            pending_follow_ups: Default::default(),
            tool_exec_mode: mode,
            tool_exec_overrides: Default::default(),
            plugin_commands: Vec::new(),
            plugin_grants: Vec::new(),
            event_subscribers: Default::default(),
            prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
            system_base: None,
            compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
            personality: None,
        };

        let ct = tokio_util::sync::CancellationToken::new();
        let ct2 = ct.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            ct2.cancel();
        });
        let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

        agent
            .execute_tool_calls(
                vec![
                    ToolCall {
                        id: "c_fast".into(),
                        name: "bash".into(),
                        arguments: json!({"command": "echo FIRST_DONE"}),
                    },
                    ToolCall {
                        id: "c_slow".into(),
                        name: "bash".into(),
                        arguments: json!({"command": "sleep 30"}),
                    },
                ],
                &tx,
                Some(ct),
            )
            .await
            .unwrap();
        drop(tx);
        drain.await.ok();

        let raw = std::fs::read_to_string(&session_path).unwrap();
        let ids: Vec<String> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("tool_result"))
            .filter_map(|v| {
                v.get("tool_call_id")
                    .and_then(|i| i.as_str())
                    .map(str::to_string)
            })
            .collect();

        let fast = ids.iter().filter(|i| *i == "c_fast").count();
        let slow = ids.iter().filter(|i| *i == "c_slow").count();
        assert_eq!(
            fast, 1,
            "{mode:?}: c_fast got {fast} tool_result entries in the session file; \
             a resumed session would 400"
        );
        assert_eq!(slow, 1, "{mode:?}: c_slow got {slow} tool_result entries");

        // The finished tool must also keep its real output rather
        // than being overwritten by the cancel marker.
        assert!(
            raw.contains("FIRST_DONE"),
            "{mode:?}: completed work was discarded"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Regression: a steer that the channel ACCEPTED could still be
/// lost. c15c8a9 handled the send failing; it did not handle the
/// turn being cancelled after a successful send but before the pump
/// reached the message. The user had already seen `[steer] …`
/// echoed, and the text died with the receiver — no context entry,
/// no session entry, no follow-up.
///
/// On cancel a pending steer becomes a follow-up: there is no turn
/// left to steer, but the text is still something the user typed.
#[tokio::test]
async fn cancelled_turn_keeps_pending_steers_as_follow_ups() {
    let dir = tmp();
    let session_path = dir.join("s.jsonl");
    std::fs::write(&session_path, "").unwrap();
    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(fake_provider()),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };

    // Two messages buffered and a token already cancelled, so
    // `run_turn` takes its very first early return.
    let (steer_tx, steer_rx) = mpsc::channel::<SteerMessage>(8);
    steer_tx
        .send(SteerMessage::Steering {
            text: "first".into(),
        })
        .await
        .unwrap();
    steer_tx
        .send(SteerMessage::Steering {
            text: "second".into(),
        })
        .await
        .unwrap();
    let ct = tokio_util::sync::CancellationToken::new();
    ct.cancel();

    let (tx, _rx) = mpsc::channel::<AgentEvent>(16);
    agent
        .run_turn("go", &tx, Some(ct), Some(steer_rx))
        .await
        .unwrap();

    let queued: Vec<&str> = agent
        .pending_follow_ups
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(
        queued,
        vec!["first", "second"],
        "pending steers must survive cancellation, in order and all of them"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn execute_tool_calls_unknown_tool_yields_error_result() {
    let dir = tmp();
    let session_path = dir.join("session.jsonl");
    std::fs::write(&session_path, "").unwrap();

    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(fake_provider()),
        registry: ToolRegistry::standard(),
        session_path: session_path.clone(),
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };
    let (tx, _rx) = mpsc::channel::<AgentEvent>(16);
    agent
        .execute_tool_calls(
            vec![ToolCall {
                id: "c1".into(),
                name: "nosuchtool".into(),
                arguments: json!({}),
            }],
            &tx,
            None,
        )
        .await
        .unwrap();

    let last = agent.context.messages.last().unwrap();
    match last {
        crate::agent::context::ContextMessage::Tool {
            content, is_error, ..
        } => {
            assert!(is_error);
            assert!(content.contains("unknown tool"));
        }
        _ => panic!("expected Tool message"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Esc-during-streaming (PI's app.interrupt): the cancel token
/// fires while stream_turn is still running. run_turn must:
///   1) drop the stream future promptly (not wait for it to
///      complete naturally),
///   2) preserve the aborted turn in context by pushing a
///      synthetic "(interrupted by user…)" assistant message,
///      so the next turn's request doesn't leave the LLM staring
///      at two consecutive user messages.
#[tokio::test]
async fn run_turn_cancel_drops_stream_and_marks_context_aborted() {
    // Provider that hangs forever — simulates a real HTTP stream
    // that hasn't finished yet when the user hits Esc.
    struct HangingProvider;
    #[async_trait::async_trait]
    impl Provider for HangingProvider {
        fn id(&self) -> &'static str {
            "hanging"
        }
        async fn stream_turn(
            &self,
            _ctx: &Context,
            _tx: mpsc::Sender<AgentEvent>,
        ) -> Result<Usage, String> {
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    let dir = tmp();
    let session_path = dir.join("session.jsonl");
    std::fs::write(&session_path, "").unwrap();
    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(HangingProvider),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };

    let (tx, _rx) = mpsc::channel::<AgentEvent>(16);
    let ct = tokio_util::sync::CancellationToken::new();
    let ct_clone = ct.clone();

    // Trigger cancel after a short delay — long enough for run_turn
    // to enter the streaming select but short enough to keep the
    // test fast.
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        ct_clone.cancel();
    });

    let start = std::time::Instant::now();
    let out = agent
        .run_turn("do something forever", &tx, Some(ct), None)
        .await;
    canceller.await.ok();
    let elapsed = start.elapsed();

    assert!(out.is_ok(), "run_turn should return Ok on cancel");
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "cancel should be prompt; took {:?}",
        elapsed
    );

    // Last message in context must be a SHORT directive-only
    // marker. In particular it must NOT include any partial
    // response text (that would distract the next turn's LLM
    // into "continuing" the aborted answer instead of responding
    // to the new user message).
    let last = agent.context.messages.last().expect("context has messages");
    match last {
        ContextMessage::Assistant { content } => {
            let marker_text = content
                .iter()
                .filter_map(|b| match b {
                    crate::agent::context::AssistantBlock::Text { text } => Some(text.clone()),
                    _ => None,
                })
                .collect::<String>();
            assert!(
                marker_text.contains("aborted by the user"),
                "got {marker_text:?}"
            );
            assert!(
                marker_text.contains("Ignore this turn"),
                "got {marker_text:?}"
            );
            assert!(
                marker_text.len() < 300,
                "marker should be short; got {} chars",
                marker_text.len()
            );
        }
        other => panic!("expected assistant message, got {other:?}"),
    }

    // The marker must also be PERSISTED — the half that was
    // unpinned (`docs/claims-and-races.md` tool-execution table).
    // The assertions above read `agent.context`, so the
    // `append_entry` one statement away could be deleted and this
    // test stayed green. It matters more here than for an ordinary
    // message: on `--continue` a transcript without the marker
    // replays as an assistant turn that simply stops mid-answer,
    // so the resumed model has no way to know it was aborted and
    // does the exact thing the marker exists to prevent — continue
    // the dead answer instead of reading the new question.
    let persisted = std::fs::read_to_string(&agent.session_path).unwrap();
    let markers = persisted
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("message"))
        .filter(|v| v.get("role").and_then(|r| r.as_str()) == Some("assistant"))
        .filter(|v| {
            v.get("content")
                .and_then(|c| c.as_str())
                .is_some_and(|c| c.contains("aborted by the user"))
        })
        .count();
    assert_eq!(
        markers, 1,
        "the abort marker must be persisted exactly once; session file was:\n{persisted}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn context_has_tools_field() {
    // Smoke: make sure we can add tools to a Context.
    let mut ctx = Context::default();
    ctx.tools.push(ToolSpec {
        name: "x".into(),
        description: "x".into(),
        parameters: json!({"type":"object"}),
    });
    assert_eq!(ctx.tools.len(), 1);
}

/// Build a minimal Agent for compaction tests. Uses FakeProvider so
/// the summarizer call inside compact() returns synthesized text
/// instead of hitting the network.
fn agent_for_compact_test(response: &str) -> (Agent, crate::ScratchPath) {
    let dir = tmp();
    let session_path = dir.join("session.jsonl");
    let (header, _) = session::open_or_create_at(&session_path, &dir, "", "").unwrap();
    let agent = Agent {
        context: Context::default(),
        provider: Box::new(FakeProvider {
            response: response.into(),
        }),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: header.id,
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };
    (agent, dir)
}

fn append_compaction_message(agent: &Agent, role: &str, content: String) {
    session::append_entry(
        &agent.session_path,
        &SessionEntry::Message {
            id: uuid::v7().to_string(),
            timestamp: time::now_iso8601(),
            role: role.into(),
            content,
            model: None,
            origin: None,
        },
    )
    .unwrap();
}

fn reload_compaction_context(agent: &mut Agent) {
    agent.context = Agent::load_session(&agent.session_path, &agent.cwd)
        .unwrap()
        .context;
}

fn seed_compaction_history(agent: &mut Agent) {
    append_compaction_message(agent, "user", "older request ".repeat(100));
    append_compaction_message(agent, "assistant", "x".repeat(80_000));
    reload_compaction_context(agent);
}

#[tokio::test]
async fn compact_now_emits_start_and_end_when_tx_provided() {
    let (mut agent, dir) = agent_for_compact_test("SUMMARY");
    seed_compaction_history(&mut agent);

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(16);
    agent.compact_now(Some(&tx), "threshold").await;
    drop(tx);

    let mut got_start_reason = None;
    let mut got_end = false;
    while let Some(ev) = rx.recv().await {
        match ev {
            AgentEvent::CompactionStart { reason } => got_start_reason = Some(reason),
            AgentEvent::CompactionEnd {
                used_llm,
                replaced_count,
                chars_before,
                chars_after,
                usage,
            } => {
                assert!(used_llm, "expected used_llm=true from FakeProvider");
                assert!(replaced_count > 0);
                assert!(chars_before > 0);
                assert!(chars_after > 0);
                assert!(
                    chars_after < chars_before,
                    "compaction should reduce context size"
                );
                assert!(
                    usage.is_some(),
                    "used_llm=true should carry the summarization call's usage"
                );
                got_end = true;
            }
            _ => {}
        }
    }
    assert_eq!(got_start_reason.as_deref(), Some("threshold"));
    assert!(got_end, "expected CompactionEnd event");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn maybe_compact_returns_false_and_stays_silent_below_threshold() {
    let (mut agent, dir) = agent_for_compact_test("SUMMARY");
    agent.context.push_user_text("hello");
    agent.context.push_assistant_text("hi");

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(16);
    let fired = agent.maybe_compact(&tx).await;
    drop(tx);
    assert!(!fired);
    // Channel should be empty and closed → recv returns None.
    assert!(rx.recv().await.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Test-only Provider that emits a fixed assistant message and
/// `Done(Stop)`. No HTTP, no LLM.
struct FakeProvider {
    response: String,
}

#[async_trait::async_trait]
impl Provider for FakeProvider {
    fn id(&self) -> &'static str {
        "fake"
    }
    async fn stream_turn(
        &self,
        _ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        let _ = tx
            .send(AgentEvent::Start {
                message_id: "m".into(),
            })
            .await;
        let _ = tx
            .send(AgentEvent::TextDelta {
                content_index: 0,
                text: self.response.clone(),
            })
            .await;
        let _ = tx
            .send(AgentEvent::Done {
                finish_reason: FinishReason::Stop,
                usage: Usage::default(),
            })
            .await;
        Ok(Usage::default())
    }
}

/// Regression: v0.9.1 discovered nanopi could return silently
/// when the provider stream ended without any TextDelta, ToolCall,
/// or Done event — the exact shape seen when a corporate gateway
/// returned HTTP 200 + an unrecognized SSE `event: error` that
/// the Anthropic parser silently skipped. Fix: `run_turn` now
/// surfaces this as a Provider error instead of returning
/// `Ok("")`. That way the user always sees SOMETHING.
#[tokio::test]
async fn empty_stream_without_done_surfaces_error() {
    struct SilentProvider;
    #[async_trait::async_trait]
    impl Provider for SilentProvider {
        fn id(&self) -> &'static str {
            "silent"
        }
        async fn stream_turn(
            &self,
            _ctx: &Context,
            tx: mpsc::Sender<AgentEvent>,
        ) -> Result<Usage, String> {
            // Not even a Start event. Just drop the channel.
            drop(tx);
            Ok(Usage::default())
        }
    }

    let dir = tmp();
    let session_path = dir.join("empty.jsonl");
    std::fs::write(
        &session_path,
        "{\"type\":\"session\",\"version\":2,\"id\":\"019fe000-0000-7000-8000-000000000000\",\"timestamp\":\"2026-08-10T00:00:00Z\",\"cwd\":\"/tmp\",\"model\":\"silent\",\"base_url\":\"\"}\n",
    ).unwrap();

    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(SilentProvider),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: "silent".into(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(16);
    let drain = tokio::spawn(async move {
        let mut got_error = false;
        while let Some(ev) = rx.recv().await {
            if matches!(ev, AgentEvent::Error { .. }) {
                got_error = true;
            }
        }
        got_error
    });

    let r = agent.run_turn("hi", &tx, None, None).await;
    drop(tx);
    let got_error_event = drain.await.unwrap();

    // Must be an error, not Ok("").
    assert!(
        matches!(r, Err(AgentError::Provider(_))),
        "silent stream must surface as Provider error, got {r:?}"
    );
    // And an Error event must have been streamed for the renderer.
    assert!(got_error_event, "renderer must receive an Error event");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: v0.9.1 discovered `--no-hooks` didn't gate the
/// session lifecycle hooks — SessionStart and SessionShutdown fired
/// regardless. Fix guarded both on `permission.hooks_active()`.
/// This test writes a marker file from a session_start hook and
/// asserts the marker never appears when `--no-hooks` is set.
#[tokio::test]
async fn no_hooks_disables_session_start_and_end() {
    let dir = tmp();
    let marker = dir.join("session_start_fired");
    let hook_script = dir.join("hook.sh");
    std::fs::write(
        &hook_script,
        format!("#!/usr/bin/env bash\ntouch {}\n", marker.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hook_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let session_path = dir.join("noh.jsonl");
    std::fs::write(
        &session_path,
        "{\"type\":\"session\",\"version\":2,\"id\":\"019fe000-0000-7000-8000-000000000000\",\"timestamp\":\"2026-08-10T00:00:00Z\",\"cwd\":\"/tmp\",\"model\":\"m\",\"base_url\":\"\"}\n",
    )
    .unwrap();

    // Same hook wired for both session_start and session_shutdown.
    let hook_cfg = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: hook_script.display().to_string(),
        timeout: 3000,
    };

    // --no-hooks → permission.hooks_active()==false.
    let agent = Agent {
        context: Context::default(),
        provider: Box::new(FakeProvider {
            response: "ok".into(),
        }),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(true /*no_hooks*/, None),
        hooks: HooksConfig {
            session_start: vec![hook_cfg.clone()],
            session_shutdown: vec![hook_cfg],
            ..Default::default()
        },
        model: "m".into(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };
    agent.fire_session_start("startup").await;
    agent.fire_session_shutdown("quit").await;

    assert!(
        !marker.exists(),
        "--no-hooks must disable both session_start and session_shutdown"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// v0.12.0: session_start payload must carry an honest `reason` in
/// `arguments` and the real session id in `session_id`.
#[tokio::test]
async fn session_start_payload_carries_reason_and_real_session_id() {
    let dir = tmp();
    let out = dir.join("payload.json");
    let hook_script = dir.join("hook.sh");
    std::fs::write(
        &hook_script,
        format!("#!/usr/bin/env bash\ncat > {}\n", out.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hook_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let session_path = dir.join("s.jsonl");
    std::fs::write(
        &session_path,
        "{\"type\":\"session\",\"version\":2,\"id\":\"019fe000-0000-7000-8000-000000000000\",\"timestamp\":\"2026-08-10T00:00:00Z\",\"cwd\":\"/tmp\",\"model\":\"m\",\"base_url\":\"\"}\n",
    )
    .unwrap();

    let hook_cfg = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: hook_script.display().to_string(),
        timeout: 3000,
    };
    let session_id = uuid::v7().to_string();

    let agent = Agent {
        context: Context::default(),
        provider: Box::new(FakeProvider {
            response: "ok".into(),
        }),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: session_id.clone(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig {
            session_start: vec![hook_cfg],
            ..Default::default()
        },
        model: "m".into(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };
    agent.fire_session_start("startup").await;

    let text = std::fs::read_to_string(&out).unwrap();
    let payload: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(payload["arguments"]["reason"], "startup");
    assert_eq!(payload["session_id"], session_id);
    let _ = std::fs::remove_dir_all(&dir);
}

/// v0.12.0 regression: compaction hook payloads must carry the real
/// session id, not the compaction reason string, in `session_id`.
/// Previously `session_id` held `"threshold"`/`"manual"` — a lie.
#[tokio::test]
async fn compact_now_session_hooks_carry_real_session_id_not_reason() {
    let (mut agent, dir) = agent_for_compact_test("SUMMARY");
    let out = dir.join("compact_payload.json");
    let hook_script = dir.join("hook.sh");
    std::fs::write(
        &hook_script,
        format!("#!/usr/bin/env bash\ncat > {}\n", out.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hook_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let hook_cfg = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: hook_script.display().to_string(),
        timeout: 3000,
    };
    agent.hooks.session_before_compact = vec![hook_cfg];
    let session_id = agent.session_id.clone();

    seed_compaction_history(&mut agent);

    assert!(agent.compact_now(None, "threshold").await);

    let text = std::fs::read_to_string(&out).unwrap();
    let payload: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(payload["arguments"]["reason"], "threshold");
    assert_eq!(
        payload["session_id"], session_id,
        "session_id must be the real session id, not the reason string"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A context small enough to fit entirely in the verbatim tail has
/// no head to summarize, so no pass runs — and `compact_now` must
/// say so. `/compact` on a short session printed
/// `[compacted: 2158 → 2158 chars]`: the no-op was correct, the
/// claim was not.
#[tokio::test]
async fn compact_now_reports_false_when_there_is_nothing_to_compact() {
    let (mut agent, dir) = agent_for_compact_test("SUMMARY");
    agent.context.push_user_text("hi".to_string());
    agent.context.push_assistant_text("hello".to_string());
    let before = agent.context.estimate_chars();

    let ran = agent.compact_now(None, "manual").await;

    assert!(!ran, "nothing to compact must not report a pass");
    assert_eq!(
        agent.context.estimate_chars(),
        before,
        "a no-op pass must leave the context untouched"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn compact_now_reports_false_and_does_not_append_on_blank_summary() {
    let (mut agent, _dir) = agent_for_compact_test("\n  ");
    seed_compaction_history(&mut agent);
    let before = serde_json::to_vec(&agent.context).unwrap();
    let session_before = std::fs::read(&agent.session_path).unwrap();

    assert!(!agent.compact_now(None, "manual").await);
    assert_eq!(serde_json::to_vec(&agent.context).unwrap(), before);
    assert_eq!(std::fs::read(&agent.session_path).unwrap(), session_before);
}

/// And the inverse, so the flag isn't just wired to `false`.
#[tokio::test]
async fn compact_now_reports_true_when_a_pass_actually_runs() {
    let (mut agent, dir) = agent_for_compact_test("SUMMARY");
    seed_compaction_history(&mut agent);
    let before = agent.context.estimate_chars();

    let ran = agent.compact_now(None, "manual").await;

    assert!(ran, "a real pass must report itself");
    assert!(
        agent.context.estimate_chars() < before,
        "a real pass must shrink the context"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn checkpoint_commit_reloads_and_preserves_raw_tool_tail_and_forks() {
    let _home = crate::TempNanopiHome::new();
    let (mut agent, dir) = agent_for_compact_test("## Goal\nResume work\n## Constraints\n- Keep evidence\n## Progress\n### Done\n- [x] Tried once\n## Next Steps\n1. Review the failure");
    append_compaction_message(&agent, "user", "older request".repeat(100));
    use std::io::Write;
    writeln!(std::fs::OpenOptions::new()
        .append(true)
        .open(&agent.session_path)
        .unwrap())
    .unwrap();
    append_compaction_message(&agent, "assistant", "x".repeat(80_000));
    for entry in [
        SessionEntry::ToolCall {
            id: "retained-call".into(),
            timestamp: time::now_iso8601(),
            tool_name: "read".into(),
            arguments: json!({"path": "evidence"}),
        },
        SessionEntry::ToolResult {
            tool_call_id: "retained-call".into(),
            timestamp: time::now_iso8601(),
            content: "raw failure".into(),
            is_error: true,
            images: vec![],
        },
    ] {
        session::append_entry(&agent.session_path, &entry).unwrap();
    }
    reload_compaction_context(&mut agent);
    let raw_before = std::fs::read(&agent.session_path).unwrap();
    let tool_tail = serde_json::to_value(&agent.context.messages[1..]).unwrap();
    assert!(agent.compact_now(None, "manual").await);
    assert!(std::fs::read(&agent.session_path)
        .unwrap()
        .starts_with(&raw_before));
    assert_eq!(
        serde_json::to_value(&agent.context.messages[1..]).unwrap(),
        tool_tail
    );
    let (_, entries) = session::read_session(&agent.session_path).unwrap();
    let SessionEntry::Checkpoint {
        cut_index,
        payload: Some(payload),
        ..
    } = entries.last().unwrap()
    else {
        panic!("missing committed checkpoint")
    };
    assert_eq!(*cut_index, 4);
    assert!(payload.state.is_complete());
    assert_eq!(payload.state.original_message_refs, [2].into());
    assert_eq!(payload.state.next_steps, ["Review the failure"]);
    assert!(
        matches!(&entries[3], SessionEntry::ToolResult { tool_call_id, content, is_error: true, .. } if tool_call_id == "retained-call" && content == "raw failure")
    );
    let live = serde_json::to_value(&agent.context.messages).unwrap();
    assert_eq!(
        serde_json::to_value(
            Agent::load_session(&agent.session_path, &dir)
                .unwrap()
                .context
                .messages
        )
        .unwrap(),
        live
    );

    let (early, _, _) = session::fork_session_at(&dir, &agent.session_path, 4).unwrap();
    let early = Agent::load_session(&early, &dir).unwrap();
    assert!(!early
        .context
        .flatten_range(0, 1)
        .contains("Model-generated"));
    let (late, _) = session::fork_session_with_id(&dir, &agent.session_path, None).unwrap();
    let (_, entries) = session::read_session(&late).unwrap();
    assert!(matches!(
        entries.last(),
        Some(SessionEntry::Checkpoint { cut_index: 3, .. })
    ));
    assert_eq!(
        serde_json::to_value(Agent::load_session(&late, &dir).unwrap().context.messages).unwrap(),
        live
    );

    // A syntactically valid but damaged payload, an old marker and an
    // invalid anchor must all be inert, including across assistant blocks.
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&agent.session_path)
        .unwrap();
    writeln!(
        file,
        "{}",
        json!({"type":"checkpoint", "cut_index":{}, "replaced_count":1, "payload":42})
    )
    .unwrap();
    writeln!(
        file,
        "{}",
        json!({"type":"checkpoint", "cut_index":4, "replaced_count":1})
    )
    .unwrap();
    writeln!(
        file,
        "{}",
        json!({"type":"checkpoint", "cut_index":6, "replaced_count":1, "payload":payload})
    )
    .unwrap();
    drop(file);
    append_compaction_message(&agent, "user", "after damaged checkpoint".into());
    reload_compaction_context(&mut agent);
    assert_eq!(
        serde_json::to_value(&agent.context.messages[..3]).unwrap(),
        live
    );
    assert!(agent
        .context
        .flatten_range(3, 4)
        .contains("after damaged checkpoint"));
}

#[tokio::test]
async fn checkpoint_commit_failure_keeps_previous_checkpoint_and_live_messages() {
    let (mut agent, dir) = agent_for_compact_test("## Goal\nFirst checkpoint");
    seed_compaction_history(&mut agent);
    assert!(agent.compact_now(None, "manual").await);
    append_compaction_message(&agent, "user", "new request".into());
    append_compaction_message(&agent, "assistant", "y".repeat(80_000));
    reload_compaction_context(&mut agent);
    agent.provider = Box::new(FakeProvider {
        response: "## Goal\nCandidate only".into(),
    });
    let live = serde_json::to_value(&agent.context.messages).unwrap();
    let bytes = std::fs::read(&agent.session_path).unwrap();
    let (tx, mut rx) = mpsc::channel(16);
    let mut attempted = false;
    assert!(
        !agent
            .compact_now_with_commit(Some(&tx), "manual", |path, snapshot, entry| {
                session::commit_checkpoint_with(path, snapshot, entry, |_, pending| {
                    attempted = true;
                    assert!(pending.starts_with(&bytes));
                    assert!(String::from_utf8_lossy(pending).contains("Candidate only"));
                    Err(std::io::Error::other("injected atomic replace failure"))
                })
            })
            .await
    );
    assert!(attempted);
    assert!(rx.try_recv().is_err());
    assert_eq!(std::fs::read(&agent.session_path).unwrap(), bytes);
    assert_eq!(serde_json::to_value(&agent.context.messages).unwrap(), live);
    let resumed = Agent::load_session(&agent.session_path, &dir).unwrap();
    assert_eq!(
        serde_json::to_value(&resumed.context.messages).unwrap(),
        live
    );
}

/// The hook pair must be balanced. A `session_before_compact` with
/// no matching `session_compact` is indistinguishable, from a hook
/// author's side, from nanopi crashing mid-compaction — and that is
/// exactly what a no-op `/compact` used to write into the log.
#[tokio::test]
async fn a_no_op_compaction_fires_neither_hook() {
    let (mut agent, dir) = agent_for_compact_test("SUMMARY");
    let out = dir.join("hooks.jsonl");
    let hook_script = dir.join("hook.sh");
    std::fs::write(
        &hook_script,
        format!("#!/usr/bin/env bash\ncat >> {}\n", out.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hook_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let hook_cfg = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: hook_script.display().to_string(),
        timeout: 3000,
    };
    agent.hooks.session_before_compact = vec![hook_cfg.clone()];
    agent.hooks.session_compact = vec![hook_cfg];

    agent.context.push_user_text("hi".to_string());
    agent.context.push_assistant_text("hello".to_string());
    let ran = agent.compact_now(None, "manual").await;

    assert!(!ran);
    assert!(
        !out.exists(),
        "a compaction that never ran must not announce one: {:?}",
        std::fs::read_to_string(&out).unwrap_or_default()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ─────── v0.6: --continue / active_session ───────

/// No active session registered for this cwd → returns None.
#[test]
fn active_session_returns_none_when_no_history() {
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();

    let cwd = tmp();
    let got = crate::session::active_session(&cwd);

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
    assert!(got.is_none(), "expected None, got {got:?}");
}

/// After creating a session and registering it as active, returns
/// that session's path.
#[test]
fn active_session_returns_path_after_use() {
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();

    let cwd = tmp();
    let (path, _header) = crate::session::new_session(&cwd, "m", "http://x").expect("new");
    crate::session::set_active_session(&cwd, &path).expect("active");

    let got = crate::session::active_session(&cwd).expect("some");
    assert_eq!(got, path);

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

// ─────── v0.6+: compaction replay in load_session ───────

#[test]
fn load_session_restores_the_last_explicit_thinking_level() {
    use crate::agent::thinking::ThinkingLevel;
    let _home = crate::TempNanopiHome::new();
    let cwd = tempfile::tempdir().unwrap();
    let (path, _) = crate::session::new_session(cwd.path(), "m", "http://x").unwrap();
    for (to, expected) in [(Some("high"), Some(ThinkingLevel::High)), (None, None)] {
        crate::session::append_entry(
            &path,
            &SessionEntry::ThinkingChange {
                timestamp: time::now_iso8601(),
                from: None,
                to: to.map(str::to_owned),
            },
        )
        .unwrap();
        let loaded = Agent::load_session(&path, cwd.path()).unwrap();
        assert_eq!(loaded.context.thinking, expected);
    }
}

/// A Compaction entry in the JSONL should collapse the earlier messages
/// into a single summary user message on load. Tail is preserved.
#[test]
fn load_session_replays_compaction() {
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();
    let cwd = tmp();

    let (path, _hdr) = crate::session::new_session(&cwd, "m", "http://x").expect("new session");
    // 4 messages that WILL be compacted, then a Compaction entry, then a
    // trailing message that must survive.
    for i in 1..=4 {
        crate::session::append_entry(
            &path,
            &SessionEntry::Message {
                id: uuid::v7().to_string(),
                timestamp: time::now_iso8601(),
                role: (if i % 2 == 0 { "assistant" } else { "user" }).into(),
                content: format!("m{i}"),
                model: None,
                origin: None,
            },
        )
        .unwrap();
    }
    crate::session::append_entry(
        &path,
        &SessionEntry::Compaction {
            timestamp: time::now_iso8601(),
            summary: "the summary".into(),
            replaced_count: 4,
        },
    )
    .unwrap();
    crate::session::append_entry(
        &path,
        &SessionEntry::Message {
            id: uuid::v7().to_string(),
            timestamp: time::now_iso8601(),
            role: "user".into(),
            content: "after".into(),
            model: None,
            origin: None,
        },
    )
    .unwrap();

    let agent = Agent::load_session(&path, &cwd).expect("load");
    // Expect: [summary_user, "after"] — 2 messages total.
    assert_eq!(agent.context.messages.len(), 2);
    match &agent.context.messages[0] {
        crate::agent::context::ContextMessage::User { content } => {
            let text = match &content[0] {
                crate::agent::context::ContentBlock::Text { text } => text,
                _ => panic!("expected text"),
            };
            assert!(text.contains("Prior conversation summary"));
            assert!(text.contains("the summary"));
        }
        _ => panic!("expected summary user"),
    }
    match &agent.context.messages[1] {
        crate::agent::context::ContextMessage::User { content } => {
            let text = match &content[0] {
                crate::agent::context::ContentBlock::Text { text } => text,
                _ => panic!("expected text"),
            };
            assert_eq!(text, "after");
        }
        _ => panic!("expected trailing user"),
    }

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

/// Regression: `--continue` used to drop every ToolCall and ToolResult
/// entry from the reloaded Context (they hit the `_ => {}` arm), so
/// the resumed model saw a text-only chat and stopped calling tools
/// — narrating shell commands as prose instead. This pins that a
/// text+tool_call assistant turn round-trips through load_session as
/// one Assistant message holding both blocks, followed by the Tool
/// result and the next assistant text.
/// The unresumable-session bug.
///
/// A `tool_call` is persisted before the tool runs, so losing the
/// process during a long command leaves the file ending on a call
/// with no result. Replayed verbatim that is an assistant
/// `tool_use` block with nothing answering it — rejected by both
/// wire protocols, so every later `--continue` / `/resume` died on
/// a provider 400 that explained none of it.
#[test]
fn an_orphaned_tool_call_gets_an_unknown_outcome_result() {
    use crate::agent::context::ContextMessage;

    let mut ctx = Context::default();
    ctx.push_user_text("run the migration".to_string());
    ctx.messages.push(ContextMessage::Assistant {
        content: vec![crate::agent::context::AssistantBlock::ToolCall {
            call: crate::agent::context::ToolCallBlock {
                id: "call_1".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "./migrate.sh"}),
            },
        }],
    });

    repair_orphaned_tool_calls(&mut ctx);

    assert_eq!(ctx.messages.len(), 3, "a result must have been inserted");
    match &ctx.messages[2] {
        ContextMessage::Tool {
            tool_call_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "call_1");
            assert!(*is_error, "the model must not read this as output");
            // The load-bearing property: it says nobody knows,
            // rather than inventing a result or claiming failure.
            // `./migrate.sh` may well have completed.
            assert!(content.contains("UNKNOWN"), "{content}");
            assert!(
                content.contains("Do not assume it failed"),
                "a synthetic result must not imply the command failed: {content}"
            );
            assert!(
                content.contains("side effects"),
                "the model needs to know effects may already have landed: {content}"
            );
        }
        other => panic!("expected a Tool message, got {other:?}"),
    }
}

/// Placement matters as much as presence: the Anthropic wire wants
/// the results directly after the `tool_use` that asked for them.
/// A repair appended at the end would still be a 400.
#[test]
fn a_synthesized_result_lands_directly_after_its_call() {
    use crate::agent::context::{AssistantBlock, ContextMessage, ToolCallBlock};

    let call = |id: &str| AssistantBlock::ToolCall {
        call: ToolCallBlock {
            id: id.into(),
            name: "bash".into(),
            arguments: serde_json::json!({}),
        },
    };

    let mut ctx = Context::default();
    ctx.push_user_text("first".to_string());
    // An interior orphan, with a complete turn after it.
    ctx.messages.push(ContextMessage::Assistant {
        content: vec![call("orphan")],
    });
    ctx.push_user_text("second".to_string());
    ctx.messages.push(ContextMessage::Assistant {
        content: vec![call("answered")],
    });
    ctx.push_tool_result_with_images("answered", "ok", false, Vec::new());

    repair_orphaned_tool_calls(&mut ctx);

    let shape: Vec<&str> = ctx
        .messages
        .iter()
        .map(|m| match m {
            ContextMessage::User { .. } => "user",
            ContextMessage::Assistant { .. } => "assistant",
            ContextMessage::Tool { .. } => "tool",
        })
        .collect();
    assert_eq!(
        shape,
        vec!["user", "assistant", "tool", "user", "assistant", "tool"],
        "the synthetic result must sit between the assistant and the \
         next user message, not at the end"
    );
    // And the already-answered call gained nothing.
    let tool_ids: Vec<String> = ctx
        .messages
        .iter()
        .filter_map(|m| match m {
            ContextMessage::Tool { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_ids, vec!["orphan", "answered"]);
}

/// Several calls in one assistant message, only some answered:
/// each missing one gets its own result, in call order. A batch
/// where the process died partway through is the realistic shape,
/// since tools can run in parallel.
#[test]
fn a_partially_answered_batch_fills_only_the_gaps() {
    use crate::agent::context::{AssistantBlock, ContextMessage, ToolCallBlock};

    let call = |id: &str| AssistantBlock::ToolCall {
        call: ToolCallBlock {
            id: id.into(),
            name: "bash".into(),
            arguments: serde_json::json!({}),
        },
    };
    let mut ctx = Context::default();
    ctx.messages.push(ContextMessage::Assistant {
        content: vec![call("a"), call("b"), call("c")],
    });
    ctx.push_tool_result_with_images("b", "done", false, Vec::new());

    repair_orphaned_tool_calls(&mut ctx);

    let tool_ids: Vec<String> = ctx
        .messages
        .iter()
        .filter_map(|m| match m {
            ContextMessage::Tool { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    // `a` and `c` synthesized in call order, then the real `b`.
    assert_eq!(tool_ids, vec!["a", "c", "b"]);
}

/// A healthy session must come back byte-identical. This runs on
/// every resume, so a false positive would inject a fabricated
/// tool result into working conversations.
#[test]
fn a_complete_session_is_left_alone() {
    use crate::agent::context::{AssistantBlock, ContextMessage, ToolCallBlock};

    let mut ctx = Context::default();
    ctx.push_user_text("hi".to_string());
    ctx.messages.push(ContextMessage::Assistant {
        content: vec![
            AssistantBlock::Text {
                text: "checking".into(),
            },
            AssistantBlock::ToolCall {
                call: ToolCallBlock {
                    id: "call_1".into(),
                    name: "ls".into(),
                    arguments: serde_json::json!({"path": "."}),
                },
            },
        ],
    });
    ctx.push_tool_result_with_images("call_1", "a\nb", false, Vec::new());
    ctx.push_assistant_text("two files".to_string());

    let before = serde_json::to_value(&ctx.messages).unwrap();
    repair_orphaned_tool_calls(&mut ctx);
    assert_eq!(
        serde_json::to_value(&ctx.messages).unwrap(),
        before,
        "a healthy session must not be touched"
    );
}

/// An assistant message with no tool calls at all — the ordinary
/// text turn — is the most common shape and must not be disturbed.
#[test]
fn a_text_only_session_is_left_alone() {
    let mut ctx = Context::default();
    ctx.push_user_text("hi".to_string());
    ctx.push_assistant_text("hello".to_string());
    let before = serde_json::to_value(&ctx.messages).unwrap();
    repair_orphaned_tool_calls(&mut ctx);
    assert_eq!(serde_json::to_value(&ctx.messages).unwrap(), before);
}

/// A session ending right after a tool result — the sibling case
/// `repair_orphaned_tool_calls` doesn't cover, because the call DID
/// get an answer; the model just never got to read it — must surface
/// a visible note so a resumed session isn't a silent dead end.
#[test]
fn session_ended_mid_turn_flags_a_trailing_tool_result() {
    use crate::agent::context::{AssistantBlock, ContextMessage, ToolCallBlock};

    let mut ctx = Context::default();
    ctx.push_user_text("investigate the build failure".to_string());
    ctx.messages.push(ContextMessage::Assistant {
        content: vec![AssistantBlock::ToolCall {
            call: ToolCallBlock {
                id: "call_1".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "grep foo"}),
            },
        }],
    });
    ctx.push_tool_result_with_images("call_1", "no matches", false, Vec::new());

    assert!(
        session_ended_mid_turn(&ctx),
        "a session ending on a bare tool result must be flagged"
    );
}

/// A healthy session that ended on an assistant reply must not be
/// flagged — that's the normal, non-truncated shape.
#[test]
fn session_ended_mid_turn_leaves_a_healthy_session_alone() {
    let mut ctx = Context::default();
    ctx.push_user_text("hi".to_string());
    ctx.push_assistant_text("hello".to_string());

    assert!(
        !session_ended_mid_turn(&ctx),
        "a session ending on assistant text is fine as-is"
    );
}

/// Empty context (e.g. a brand-new session) must not panic or be
/// flagged.
#[test]
fn session_ended_mid_turn_handles_empty_context() {
    let ctx = Context::default();
    assert!(!session_ended_mid_turn(&ctx));
}

/// End to end through the real replay path, on the exact file a
/// killed process leaves: header, user message, `tool_call`, EOF.
#[test]
fn load_session_repairs_the_file_a_killed_process_leaves() {
    use crate::agent::context::ContextMessage;
    let dir = tmp();
    let path = dir.join("killed.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"session","version":2,"id":"019fe000-0000-7000-8000-000000000000","timestamp":"2026-09-04T00:00:00Z","cwd":"/tmp","model":"m","base_url":""}"#, "\n",
            r#"{"type":"message","id":"1","timestamp":"2026-09-04T00:00:01Z","role":"user","content":"run the slow thing"}"#, "\n",
            r#"{"type":"tool_call","id":"call_1","timestamp":"2026-09-04T00:00:02Z","tool_name":"bash","arguments":{"command":"sleep 300"}}"#, "\n",
        ),
    )
    .unwrap();

    let agent = Agent::load_session(&path, &dir).expect("load");

    // Before the fix this was [user, assistant(tool_use)] — an
    // unanswered tool_use, which both wire protocols reject, so the
    // session could never be resumed again.
    let shape: Vec<&str> = agent
        .context
        .messages
        .iter()
        .map(|m| match m {
            ContextMessage::User { .. } => "user",
            ContextMessage::Assistant { .. } => "assistant",
            ContextMessage::Tool { .. } => "tool",
        })
        .collect();
    assert_eq!(shape, vec!["user", "assistant", "tool"]);

    // Every tool_use id in the context has an answer — the property
    // the providers actually enforce.
    let calls: std::collections::HashSet<String> = agent
        .context
        .messages
        .iter()
        .flat_map(|m| match m {
            ContextMessage::Assistant { content } => content
                .iter()
                .filter_map(|b| match b {
                    crate::agent::context::AssistantBlock::ToolCall { call } => {
                        Some(call.id.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect();
    let answered: std::collections::HashSet<String> = agent
        .context
        .messages
        .iter()
        .filter_map(|m| match m {
            ContextMessage::Tool { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(calls, answered, "every tool_use must have a tool_result");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn load_session_replays_tool_calls() {
    use crate::agent::context::{AssistantBlock, ContextMessage};
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();
    let cwd = tmp();

    let (path, _hdr) = crate::session::new_session(&cwd, "m", "http://x").expect("new session");

    // User asks → assistant emits text + a bash tool_call → tool result → assistant follow-up text.
    crate::session::append_entry(
        &path,
        &SessionEntry::Message {
            id: uuid::v7().to_string(),
            timestamp: time::now_iso8601(),
            role: "user".into(),
            content: "count folders in /home".into(),
            model: None,
            origin: None,
        },
    )
    .unwrap();
    crate::session::append_entry(
        &path,
        &SessionEntry::Message {
            id: uuid::v7().to_string(),
            timestamp: time::now_iso8601(),
            role: "assistant".into(),
            content: "checking".into(),
            model: None,
            origin: None,
        },
    )
    .unwrap();
    crate::session::append_entry(
        &path,
        &SessionEntry::ToolCall {
            id: "call_1".into(),
            timestamp: time::now_iso8601(),
            tool_name: "bash".into(),
            arguments: serde_json::json!({"command": "find /home -maxdepth 1 -type d | wc -l"}),
        },
    )
    .unwrap();
    crate::session::append_entry(
        &path,
        &SessionEntry::ToolResult {
            tool_call_id: "call_1".into(),
            timestamp: time::now_iso8601(),
            content: "44".into(),
            is_error: false,
            images: Vec::new(),
        },
    )
    .unwrap();
    crate::session::append_entry(
        &path,
        &SessionEntry::Message {
            id: uuid::v7().to_string(),
            timestamp: time::now_iso8601(),
            role: "assistant".into(),
            content: "44 folders".into(),
            model: None,
            origin: None,
        },
    )
    .unwrap();

    let agent = Agent::load_session(&path, &cwd).expect("load");

    // Expected: [User, Assistant(Text+ToolCall), Tool(result), Assistant(Text)]
    assert_eq!(
        agent.context.messages.len(),
        4,
        "messages: {:#?}",
        agent.context.messages
    );

    match &agent.context.messages[1] {
        ContextMessage::Assistant { content } => {
            assert_eq!(content.len(), 2, "text + tool_call must be merged");
            match &content[0] {
                AssistantBlock::Text { text } => assert_eq!(text, "checking"),
                b => panic!("expected Text first, got {b:?}"),
            }
            match &content[1] {
                AssistantBlock::ToolCall { call } => {
                    assert_eq!(call.id, "call_1");
                    assert_eq!(call.name, "bash");
                }
                b => panic!("expected ToolCall second, got {b:?}"),
            }
        }
        m => panic!("expected Assistant, got {m:?}"),
    }

    match &agent.context.messages[2] {
        ContextMessage::Tool {
            tool_call_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "call_1");
            assert_eq!(content, "44");
            assert!(!is_error);
        }
        m => panic!("expected Tool result, got {m:?}"),
    }

    // A pure tool-call iteration (no assistant text) still replays as
    // an Assistant message carrying just the ToolCall block.
    let (path2, _hdr2) = crate::session::new_session(&cwd, "m", "http://x").expect("new session");
    crate::session::append_entry(
        &path2,
        &SessionEntry::Message {
            id: uuid::v7().to_string(),
            timestamp: time::now_iso8601(),
            role: "user".into(),
            content: "run it".into(),
            model: None,
            origin: None,
        },
    )
    .unwrap();
    crate::session::append_entry(
        &path2,
        &SessionEntry::ToolCall {
            id: "call_2".into(),
            timestamp: time::now_iso8601(),
            tool_name: "bash".into(),
            arguments: serde_json::json!({"command": "ls"}),
        },
    )
    .unwrap();
    crate::session::append_entry(
        &path2,
        &SessionEntry::ToolResult {
            tool_call_id: "call_2".into(),
            timestamp: time::now_iso8601(),
            content: "a\nb".into(),
            is_error: false,
            images: Vec::new(),
        },
    )
    .unwrap();

    let agent2 = Agent::load_session(&path2, &cwd).expect("load2");
    assert_eq!(agent2.context.messages.len(), 3);
    match &agent2.context.messages[1] {
        ContextMessage::Assistant { content } => {
            assert_eq!(content.len(), 1);
            assert!(matches!(content[0], AssistantBlock::ToolCall { .. }));
        }
        m => panic!("expected Assistant with lone ToolCall, got {m:?}"),
    }

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

// ─────── v0.6: parallel tool execution ───────

/// The 3.jsonl failure at the loop level: an earlier round of the
/// turn produced text, then a round streamed only reasoning and ended
/// with no Done (the stream was cut). The empty-round check looked at
/// the turn's CUMULATIVE text, so it saw "first" and ended the turn
/// as if finished. It must be judged on the round itself.
#[tokio::test]
async fn a_round_that_produces_nothing_errors_even_after_earlier_text() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct CutProvider {
        step: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl Provider for CutProvider {
        fn id(&self) -> &'static str {
            "cut"
        }
        async fn stream_turn(
            &self,
            _ctx: &Context,
            tx: mpsc::Sender<AgentEvent>,
        ) -> Result<Usage, String> {
            let step = self.step.fetch_add(1, Ordering::SeqCst);
            let _ = tx
                .send(AgentEvent::Start {
                    message_id: "m".into(),
                })
                .await;
            match step {
                0 => {
                    let _ = tx
                        .send(AgentEvent::TextDelta {
                            content_index: 0,
                            text: "first".into(),
                        })
                        .await;
                    let _ = tx
                        .send(AgentEvent::ToolCall {
                            content_index: 0,
                            call: ToolCall {
                                id: "c1".into(),
                                name: "bash".into(),
                                arguments: json!({"command": "echo hi"}),
                            },
                        })
                        .await;
                    let _ = tx
                        .send(AgentEvent::Done {
                            finish_reason: FinishReason::ToolCalls,
                            usage: Usage::default(),
                        })
                        .await;
                }
                1 => {
                    // Reasoning only, then the stream just ends.
                    let _ = tx
                        .send(AgentEvent::ThinkingDelta {
                            content_index: 0,
                            text: "still thinking…".into(),
                        })
                        .await;
                }
                _ => unreachable!("provider called too many times"),
            }
            Ok(Usage::default())
        }
    }

    let dir = tmp();
    let session_path = dir.join("cut.jsonl");
    std::fs::write(
        &session_path,
        "{\"type\":\"session\",\"version\":2,\"id\":\"019fe000-0000-7000-8000-000000000001\",\"timestamp\":\"2026-08-10T00:00:00Z\",\"cwd\":\"/tmp\",\"model\":\"cut\",\"base_url\":\"\"}\n",
    )
    .unwrap();
    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(CutProvider {
            step: Arc::new(AtomicUsize::new(0)),
        }),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: "cut".into(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let drain = tokio::spawn(async move {
        let mut errors = Vec::new();
        while let Some(ev) = rx.recv().await {
            if let AgentEvent::Error { error } = ev {
                errors.push(error);
            }
        }
        errors
    });
    let res = agent.run_turn("go", &tx, None, None).await;
    drop(tx);
    let errors = drain.await.unwrap();
    assert!(
        res.is_err(),
        "the turn must not end as if finished: {res:?}"
    );
    assert!(
        errors.iter().any(|e| e.contains("empty response")),
        "{errors:?}"
    );
}

#[test]
fn output_limit_note_says_the_reply_is_incomplete() {
    let n = output_limit_note(true);
    assert!(
        n.contains("output-token limit") && n.contains("before writing any answer"),
        "{n}"
    );
    assert!(n.contains("continue"), "{n}");
    assert!(!output_limit_note(false).contains("before writing any answer"));
}

/// Two bash calls that each sleep 1s — they MUST run in parallel
/// (total wall time < 1.8s), not sequentially (<2s). v0.5 was
/// sequential; this test pins the new parallel contract.
/// Regression: v0.9 shipped with an accumulation bug where
/// SessionEntry::Message stored the cumulative `final_text` across
/// every tool-loop iteration, so a 3-iteration turn wrote 3
/// messages with growing prefixes ("A", "AB", "ABC"). This test
/// pins the fix: each iteration's session entry must carry only
/// its own fresh text, and iterations that produce only tool
/// calls (no text) must not emit a Message entry at all.
#[tokio::test]
async fn session_assistant_messages_are_per_iteration_not_cumulative() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct SteppedProvider {
        step: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl Provider for SteppedProvider {
        fn id(&self) -> &'static str {
            "stepped"
        }
        async fn stream_turn(
            &self,
            _ctx: &Context,
            tx: mpsc::Sender<AgentEvent>,
        ) -> Result<Usage, String> {
            let step = self.step.fetch_add(1, Ordering::SeqCst);
            let _ = tx
                .send(AgentEvent::Start {
                    message_id: "m".into(),
                })
                .await;
            match step {
                0 => {
                    // Iteration 1: text + a tool call → provider says
                    // "call tools then come back to me".
                    let _ = tx
                        .send(AgentEvent::TextDelta {
                            content_index: 0,
                            text: "first".into(),
                        })
                        .await;
                    let _ = tx
                        .send(AgentEvent::ToolCall {
                            content_index: 0,
                            call: ToolCall {
                                id: "c1".into(),
                                name: "bash".into(),
                                arguments: json!({"command": "echo hi"}),
                            },
                        })
                        .await;
                    let _ = tx
                        .send(AgentEvent::Done {
                            finish_reason: FinishReason::ToolCalls,
                            usage: Usage::default(),
                        })
                        .await;
                }
                1 => {
                    // Iteration 2: fresh text only, then stop. No
                    // cumulative "firstsecond" should appear.
                    let _ = tx
                        .send(AgentEvent::TextDelta {
                            content_index: 0,
                            text: "second".into(),
                        })
                        .await;
                    let _ = tx
                        .send(AgentEvent::Done {
                            finish_reason: FinishReason::Stop,
                            usage: Usage::default(),
                        })
                        .await;
                }
                _ => unreachable!("provider called too many times"),
            }
            Ok(Usage::default())
        }
    }

    let dir = tmp();
    let session_path = dir.join("accum.jsonl");
    std::fs::write(
        &session_path,
        "{\"type\":\"session\",\"version\":2,\"id\":\"019fe000-0000-7000-8000-000000000000\",\"timestamp\":\"2026-08-10T00:00:00Z\",\"cwd\":\"/tmp\",\"model\":\"stepped\",\"base_url\":\"\"}\n",
    ).unwrap();

    let step = Arc::new(AtomicUsize::new(0));
    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(SteppedProvider { step: step.clone() }),
        registry: ToolRegistry::standard(),
        session_path: session_path.clone(),
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: "stepped".into(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    // Drain events so the sender doesn't block.
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

    let final_text = agent.run_turn("go", &tx, None, None).await.expect("turn");
    drop(tx);
    drain.await.unwrap();

    // final_text still concatenates for the caller — that's the
    // whole turn's assistant output, useful for -p mode.
    assert_eq!(final_text, "firstsecond");

    // Read the session file and inspect the assistant messages.
    let content = std::fs::read_to_string(&session_path).unwrap();
    let assistant_contents: Vec<String> = content
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("message"))
        .filter(|v| v.get("role").and_then(|r| r.as_str()) == Some("assistant"))
        .filter_map(|v| {
            v.get("content")
                .and_then(|c| c.as_str())
                .map(|s| s.to_string())
        })
        .collect();

    assert_eq!(
        assistant_contents,
        vec!["first".to_string(), "second".to_string()],
        "each iteration's session entry must carry only its own fresh text"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The counterpart to `execute_tool_calls_runs_in_parallel_not_sequence`:
/// with no override, two `bash` calls are SERIAL, and the wall
/// clock is the only thing that can show it.
///
/// This is the cost of the fix, asserted rather than left implicit:
/// a model that emits two long `bash` calls in one batch now waits
/// for the sum instead of the max. That is the trade
/// `parallel_bash_calls_on_one_file_lose_an_update` buys — both
/// commands used to report success while one silently reverted the
/// other — and `[tool_exec_overrides]` is how a user takes the
/// speed back if they want it.
#[tokio::test]
async fn a_default_batch_of_two_bash_calls_is_serial() {
    use std::time::Instant;

    let dir = tmp();
    let session_path = dir.join("p.jsonl");
    std::fs::write(&session_path, "").unwrap();

    let mut agent = concurrency_agent(&dir, crate::config::ToolExecMode::Parallel);
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);

    let start = Instant::now();
    agent
        .execute_tool_calls(
            vec![
                ToolCall {
                    id: "b1".into(),
                    name: "bash".into(),
                    arguments: json!({"command": "sleep 1; echo a"}),
                },
                ToolCall {
                    id: "b2".into(),
                    name: "bash".into(),
                    arguments: json!({"command": "sleep 1; echo b"}),
                },
            ],
            &tx,
            None,
        )
        .await
        .expect("batch");
    let elapsed = start.elapsed();

    drop(tx);
    while rx.recv().await.is_some() {}
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        elapsed >= std::time::Duration::from_millis(1900),
        "two bash calls must SERIALIZE by default (>=1.9s), got {elapsed:?} \
         — if this is fast again, bash lost its Sequential declaration"
    );
}

#[tokio::test]
async fn execute_tool_calls_runs_in_parallel_not_sequence() {
    use std::time::Instant;

    // Two `bash` calls no longer run concurrently BY DEFAULT —
    // `bash` declares ExecutionMode::Sequential, because concurrent
    // bash silently lost updates (see
    // `parallel_bash_calls_on_one_file_lose_an_update`, which was
    // `#[ignore]`d as a known bug until that landed).
    //
    // This test is still worth keeping, and still worth writing
    // with bash: it is the only tool that can prove concurrency by
    // wall clock. So it opts back in through the user-facing
    // override, which also makes it the pin for that override
    // actually reaching `execute_tool_calls` rather than only
    // `group_batch`. `a_default_batch_of_two_bash_calls_is_serial`
    // is its counterpart for the default.
    let dir = tmp();
    let session_path = dir.join("p.jsonl");
    std::fs::write(&session_path, "").unwrap();

    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(FakeProvider {
            response: "ok".into(),
        }),
        registry: ToolRegistry::standard(),
        session_path: session_path.clone(),
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: {
            let mut m = std::collections::BTreeMap::new();
            m.insert("bash".to_string(), crate::tool::ExecutionMode::Parallel);
            m
        },
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let start = Instant::now();
    agent
        .execute_tool_calls(
            vec![
                ToolCall {
                    id: "a".into(),
                    name: "bash".into(),
                    arguments: json!({"command": "sleep 1; echo a"}),
                },
                ToolCall {
                    id: "b".into(),
                    name: "bash".into(),
                    arguments: json!({"command": "sleep 1; echo b"}),
                },
            ],
            &tx,
            None,
        )
        .await
        .expect("execute");
    // Drain events.
    while rx.try_recv().is_ok() {}
    let elapsed = start.elapsed();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        elapsed < std::time::Duration::from_millis(1800),
        "expected parallel execution (<1.8s), got {elapsed:?}"
    );
}

/// Regression: the minimax-M3 empty-tool-name bug trapped nanopi
/// in a ~10-round retry loop where the
/// gateway streamed tool_calls with `function.name = ""`, the
/// router rejected each as "unknown tool: ", and the model
/// re-emitted the identical call every turn until the user hit
/// Esc. The parser fix (in `provider::openai::PendingToolCall`)
/// stops the empty name from being emitted downstream, but as a
/// belt-and-suspenders defense the agent loop also detects the
/// "same failing tool_call K rounds in a row" pattern and aborts
/// the turn with a visible error — otherwise a future upstream
/// glitch could produce a similar loop and burn 50 iterations
/// (`TurnLimits::max_turns`) before self-terminating.
#[tokio::test]
async fn identical_failing_tool_calls_break_the_loop() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// Provider that emits the same unknown-tool call every turn.
    struct StuckProvider {
        calls: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl Provider for StuckProvider {
        fn id(&self) -> &'static str {
            "stuck"
        }
        async fn stream_turn(
            &self,
            _ctx: &Context,
            tx: mpsc::Sender<AgentEvent>,
        ) -> Result<Usage, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let _ = tx
                .send(AgentEvent::Start {
                    message_id: "m".into(),
                })
                .await;
            let _ = tx
                .send(AgentEvent::ToolCall {
                    content_index: 0,
                    call: ToolCall {
                        id: format!("call_{}", uuid::v7()),
                        name: "nosuchtool".into(),
                        arguments: json!({"command": "ls"}),
                    },
                })
                .await;
            let _ = tx
                .send(AgentEvent::Done {
                    finish_reason: FinishReason::ToolCalls,
                    usage: Usage::default(),
                })
                .await;
            Ok(Usage::default())
        }
    }

    let dir = tmp();
    let session_path = dir.join("stuck.jsonl");
    std::fs::write(
        &session_path,
        "{\"type\":\"session\",\"version\":2,\"id\":\"019fe000-0000-7000-8000-000000000000\",\"timestamp\":\"2026-08-10T00:00:00Z\",\"cwd\":\"/tmp\",\"model\":\"stuck\",\"base_url\":\"\"}\n",
    ).unwrap();

    let call_counter = Arc::new(AtomicUsize::new(0));
    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(StuckProvider {
            calls: call_counter.clone(),
        }),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: "stuck".into(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let drain = tokio::spawn(async move {
        let mut got_error = false;
        while let Some(ev) = rx.recv().await {
            if matches!(ev, AgentEvent::Error { .. }) {
                got_error = true;
            }
        }
        got_error
    });

    let r = agent.run_turn("hi", &tx, None, None).await;
    drop(tx);
    let got_error_event = drain.await.unwrap();

    // Must abort with a Provider error — not silently exhaust
    // max_turns (default 50).
    assert!(
        matches!(r, Err(AgentError::Provider(_))),
        "expected stuck-loop tripwire to fire, got {r:?}"
    );
    // And the renderer must have seen the Error event.
    assert!(got_error_event, "renderer must receive an Error event");
    // Streak trips at 3 identical rounds — must fire well before
    // max_turns. Give a little slack for future tweaks: 5.
    let calls = call_counter.load(Ordering::SeqCst);
    assert!(calls <= 5, "tripwire should fire in ≤5 rounds, got {calls}");
    assert!(
        calls >= 3,
        "tripwire should require ≥3 identical rounds before firing, got {calls}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Provider that always asks for a (distinct, failing) tool call and
/// reports `tokens` input tokens per iteration.
struct AlwaysToolProvider {
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokens: u32,
}
#[async_trait::async_trait]
impl Provider for AlwaysToolProvider {
    fn id(&self) -> &'static str {
        "always-tool"
    }
    async fn stream_turn(
        &self,
        _ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _ = tx
            .send(AgentEvent::Start {
                message_id: "m".into(),
            })
            .await;
        let _ = tx
            .send(AgentEvent::ToolCall {
                content_index: 0,
                call: ToolCall {
                    id: format!("call_{n}"),
                    name: "nosuchtool".into(),
                    arguments: json!({ "n": n }),
                },
            })
            .await;
        let usage = Usage {
            input_tokens: self.tokens,
            ..Usage::default()
        };
        let _ = tx
            .send(AgentEvent::Done {
                finish_reason: FinishReason::ToolCalls,
                usage: usage.clone(),
            })
            .await;
        Ok(usage)
    }
}

fn limit_agent(
    tokens: u32,
) -> (
    Agent,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    crate::ScratchPath,
) {
    let dir = tmp();
    let session_path = dir.join("limits.jsonl");
    std::fs::write(
        &session_path,
        "{\"type\":\"session\",\"version\":2,\"id\":\"019fe000-0000-7000-8000-000000000000\",\"timestamp\":\"2026-08-10T00:00:00Z\",\"cwd\":\"/tmp\",\"model\":\"x\",\"base_url\":\"\"}\n",
    )
    .unwrap();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let agent = Agent {
        context: Context::default(),
        provider: Box::new(AlwaysToolProvider {
            calls: calls.clone(),
            tokens,
        }),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: "x".into(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    };
    (agent, calls, dir)
}

async fn run_limited(agent: &mut Agent) -> Result<String, AgentError> {
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let r = agent.run_turn("hi", &tx, None, None).await;
    drop(tx);
    drain.await.unwrap();
    r
}

#[test]
fn default_limits_are_unchanged() {
    let l = TurnLimits::default();
    assert_eq!(l.max_turns, 50);
    assert_eq!(l.token_budget, None);
}

#[tokio::test]
async fn max_turns_limit_stops_loop() {
    let (mut agent, calls, dir) = limit_agent(0);
    agent.set_max_turns(2);
    let r = run_limited(&mut agent).await;
    assert!(r.is_ok(), "hitting a limit is not an error: {r:?}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(agent.last_limit_hit(), Some("max_turns"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn token_budget_limit_stops_loop() {
    let (mut agent, calls, dir) = limit_agent(20);
    agent.set_token_budget(Some(10));
    let r = run_limited(&mut agent).await;
    assert!(r.is_ok(), "hitting a limit is not an error: {r:?}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(agent.last_limit_hit(), Some("token_budget"));
    // Reset on the next turn.
    agent.set_token_budget(None);
    agent.set_max_turns(1);
    let _ = run_limited(&mut agent).await;
    assert_eq!(agent.last_limit_hit(), Some("max_turns"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// CR-01 regression: in run-scoped mode the budget and turn cap
/// cover every `run_turn` call combined, so repeated calls (the
/// brief self-check loop) cannot each spend a fresh allowance.
#[tokio::test]
async fn run_scoped_limits_span_run_turn_calls() {
    use std::sync::atomic::Ordering::SeqCst;
    let (mut agent, calls, dir) = limit_agent(20);
    agent.set_run_scoped_limits(true);
    agent.set_token_budget(Some(30));
    let _ = run_limited(&mut agent).await;
    assert_eq!(calls.load(SeqCst), 2);
    assert_eq!(agent.last_limit_hit(), Some("token_budget"));
    // A further call must not reset the budget.
    let r = run_limited(&mut agent).await;
    assert!(r.is_ok());
    assert_eq!(
        calls.load(SeqCst),
        2,
        "no extra LLM calls after budget spent"
    );
    assert_eq!(agent.last_limit_hit(), Some("token_budget"));
    let _ = std::fs::remove_dir_all(&dir);

    let (mut agent, calls, dir) = limit_agent(0);
    agent.set_run_scoped_limits(true);
    agent.set_max_turns(3);
    let _ = run_limited(&mut agent).await;
    assert_eq!(calls.load(SeqCst), 3);
    let _ = run_limited(&mut agent).await;
    assert_eq!(calls.load(SeqCst), 3, "max_turns covers the whole run");
    assert_eq!(agent.last_limit_hit(), Some("max_turns"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// P3 regression: `SteerMessage::Steering` sent mid-turn must be
/// picked up at the next iteration boundary and injected as a
/// fresh user message. Two-iteration SteppedProvider: first
/// iteration emits text + tool_call, second iteration emits
/// final text. The test sends `Steering { text: "hi steer" }`
/// before the second iteration starts.
#[tokio::test]
async fn steer_message_injected_as_user_turn() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct SteppedProvider {
        step: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl Provider for SteppedProvider {
        fn id(&self) -> &'static str {
            "stepped"
        }
        async fn stream_turn(
            &self,
            ctx: &Context,
            tx: mpsc::Sender<AgentEvent>,
        ) -> Result<Usage, String> {
            let step = self.step.fetch_add(1, Ordering::SeqCst);
            let _ = tx
                .send(AgentEvent::Start {
                    message_id: "m".into(),
                })
                .await;
            match step {
                0 => {
                    let _ = tx
                        .send(AgentEvent::TextDelta {
                            content_index: 0,
                            text: "first".into(),
                        })
                        .await;
                    let _ = tx
                        .send(AgentEvent::ToolCall {
                            content_index: 0,
                            call: ToolCall {
                                id: "c1".into(),
                                name: "bash".into(),
                                arguments: json!({"command": "echo hi"}),
                            },
                        })
                        .await;
                    let _ = tx
                        .send(AgentEvent::Done {
                            finish_reason: FinishReason::ToolCalls,
                            usage: Usage::default(),
                        })
                        .await;
                }
                1 => {
                    // The steer message should now be in context
                    // as a user turn. Verify by checking the
                    // context's last user message.
                    let steer_present = ctx.messages.iter().any(|m| match m {
                        ContextMessage::User { content } => content.iter().any(|b| match b {
                            ContentBlock::Text { text } => text.contains("hi steer"),
                            _ => false,
                        }),
                        _ => false,
                    });
                    assert!(
                        steer_present,
                        "steer message must be in context by iteration 2"
                    );
                    let _ = tx
                        .send(AgentEvent::TextDelta {
                            content_index: 0,
                            text: "done".into(),
                        })
                        .await;
                    let _ = tx
                        .send(AgentEvent::Done {
                            finish_reason: FinishReason::Stop,
                            usage: Usage::default(),
                        })
                        .await;
                }
                _ => unreachable!(),
            }
            Ok(Usage::default())
        }
    }

    let dir = tmp();
    let session_path = dir.join("steer.jsonl");
    std::fs::write(
        &session_path,
        "{\"type\":\"session\",\"version\":2,\"id\":\"019fe000-0000-7000-8000-000000000000\",\"timestamp\":\"2026-08-10T00:00:00Z\",\"cwd\":\"/tmp\",\"model\":\"stepped\",\"base_url\":\"\"}\n",
    ).unwrap();

    let step = Arc::new(AtomicUsize::new(0));
    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(SteppedProvider { step: step.clone() }),
        registry: ToolRegistry::standard(),
        session_path: session_path.clone(),
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: "stepped".into(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
    };

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let (steer_tx, steer_rx) = mpsc::channel::<SteerMessage>(32);

    // Fire the steer AFTER the first iteration's tool_call is
    // processed but BEFORE the second iteration's stream_turn.
    // The real TUI sends it while the user types mid-turn; here
    // we just enqueue it before calling run_turn and let the
    // try_recv drain it on the second iteration boundary.
    let _ = steer_tx
        .send(SteerMessage::Steering {
            text: "hi steer".into(),
        })
        .await;

    let final_text = agent
        .run_turn("go", &tx, None, Some(steer_rx))
        .await
        .expect("turn");
    assert_eq!(final_text, "firstdone");

    // The steer must land in the context the model sees...
    assert!(
        agent.context.messages.iter().any(|m| match m {
            crate::agent::context::ContextMessage::User { content } =>
                content.iter().any(|b| matches!(
                    b,
                    crate::agent::context::ContentBlock::Text { text }
                        if text.contains("hi steer")
                )),
            _ => false,
        }),
        "the steer must be pushed into the context as a user message"
    );

    // ...AND be persisted, which is the half that was unpinned
    // (`docs/claims-and-races.md` steering table). The two are one
    // statement apart in the pump, and only the first was asserted:
    // the `append_entry` could be deleted and this test stayed
    // green. The failure would surface only on `--continue`, as a
    // resumed session missing a turn the user typed — the worst
    // place to find it, because the transcript is the only record
    // that the user said it at all.
    let persisted = std::fs::read_to_string(&session_path).unwrap();
    let steer_entries = persisted
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("message"))
        .filter(|v| v.get("role").and_then(|r| r.as_str()) == Some("user"))
        .filter(|v| {
            v.get("content")
                .and_then(|c| c.as_str())
                .is_some_and(|c| c.contains("hi steer"))
        })
        .count();
    assert_eq!(
        steer_entries, 1,
        "the steer must be persisted exactly once; session file was:\n{persisted}"
    );

    // Drain channel.
    drop(tx);
    while rx.recv().await.is_some() {}

    let _ = std::fs::remove_dir_all(&dir);
}

/// A steer that arrives during a turn which ends without tool calls
/// must not vanish.
///
/// The steer pump only runs at the top of an iteration, so a turn
/// finishing on `Stop` — the common single-shot case — has no next
/// iteration to drain it. The message stayed in the channel: never
/// pushed into context, never persisted, never seen by the model.
/// The TUI had already drawn `[steer] …`, so the user was told it
/// landed, and on resume the session showed one question and an
/// answer that had never been asked.
///
/// Observed with `who are you` + a mid-stream `who mai`: the saved
/// session held only the first, and the reply addressed only the
/// first.
#[tokio::test]
async fn a_steer_that_misses_its_turn_becomes_a_follow_up() {
    let dir = tmp();
    let session_path = dir.join("late_steer.jsonl");
    std::fs::write(&session_path, "").unwrap();

    // Single-shot provider: text, then Stop. No tool calls, so
    // `run_turn` never comes back around to the steer pump.
    //
    // The steer is sent from INSIDE `stream_turn`, which is the
    // only way to land in the window that matters: the pump at the
    // top of iteration 1 has already run, and there is no
    // iteration 2. Enqueuing before `run_turn` instead exercises
    // the pump, which always worked.
    struct OneShot {
        steer_tx: mpsc::Sender<SteerMessage>,
    }
    #[async_trait::async_trait]
    impl Provider for OneShot {
        fn id(&self) -> &'static str {
            "oneshot"
        }
        async fn stream_turn(
            &self,
            _ctx: &Context,
            tx: mpsc::Sender<AgentEvent>,
        ) -> Result<Usage, String> {
            let _ = tx
                .send(AgentEvent::Start {
                    message_id: "m".into(),
                })
                .await;
            // The user types mid-stream. The send SUCCEEDS — the
            // receiver is alive — which is what distinguishes this
            // from the TUI's dropped-receiver fallback.
            self.steer_tx
                .send(SteerMessage::Steering {
                    text: "who am i".into(),
                })
                .await
                .expect("steer channel must still be open mid-stream");
            let _ = tx
                .send(AgentEvent::TextDelta {
                    content_index: 0,
                    text: "I'm a model.".into(),
                })
                .await;
            let _ = tx
                .send(AgentEvent::Done {
                    finish_reason: FinishReason::Stop,
                    usage: Usage::default(),
                })
                .await;
            Ok(Usage::default())
        }
    }

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let (steer_tx, steer_rx) = mpsc::channel::<SteerMessage>(32);

    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(OneShot { steer_tx }),
        registry: ToolRegistry::standard(),
        session_path: session_path.clone(),
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: "oneshot".into(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
    };

    let _ = agent
        .run_turn("who are you", &tx, None, Some(steer_rx))
        .await
        .expect("turn");

    assert_eq!(
        agent.pending_follow_ups.pop_front().as_deref(),
        Some("who am i"),
        "a steer that missed its turn must survive as a follow-up, \
         not be dropped after the TUI has already echoed it"
    );

    drop(tx);
    while rx.recv().await.is_some() {}
    let _ = std::fs::remove_dir_all(&dir);
}

/// Follow-up messages: a FollowUp steer message queues text for
/// after the turn ends. `pending_follow_up` must be populated.
#[tokio::test]
async fn follow_up_message_populates_pending() {
    let dir = tmp();
    let session_path = dir.join("fu.jsonl");
    std::fs::write(&session_path, "").unwrap();

    let (tx, _rx) = mpsc::channel::<AgentEvent>(16);
    let (steer_tx, steer_rx) = mpsc::channel::<SteerMessage>(32);

    // Enqueue a follow-up message before calling run_turn.
    let _ = steer_tx
        .send(SteerMessage::FollowUp {
            text: "next question".into(),
        })
        .await;

    let mut agent = Agent {
        context: Context::default(),
        provider: Box::new(FakeProvider {
            response: "ok".into(),
        }),
        registry: ToolRegistry::standard(),
        session_path: session_path.clone(),
        session_id: uuid::v7().to_string(),
        cwd: dir.clone(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
    };

    agent
        .run_turn("go", &tx, None, Some(steer_rx))
        .await
        .unwrap();

    assert_eq!(
        agent.pending_follow_ups.front().map(String::as_str),
        Some("next question"),
        "FollowUp message must surface on agent.pending_follow_ups"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ─────── concurrent file mutation under Parallel tool exec ───────
//
// `execute_tool_calls` groups a parallel batch by
// `tool::mutation_key` and runs same-key calls serially, so `edit`
// and `write` against one file are serialized. `bash` has no key
// (its command string is not analyzable) and stays fully parallel,
// so it can still lose an update. The tests below pin down both
// halves of that split, with the variable being *which tool*
// performs the concurrent mutation:
//
//   edit + edit  → safe, guaranteed by the per-path grouping
//   bash + bash  → genuinely races (no key, so no serialization)
//   Sequential   → the bash race disappears too, confirming the
//                  config knob is the real mitigation for bash

/// Builds an Agent wired to `dir` with the given exec mode.
fn concurrency_agent(dir: &std::path::Path, mode: crate::config::ToolExecMode) -> Agent {
    let session_path = dir.join("p.jsonl");
    std::fs::write(&session_path, "").unwrap();
    Agent {
        context: Context::default(),
        provider: Box::new(FakeProvider {
            response: "ok".into(),
        }),
        registry: ToolRegistry::standard(),
        session_path,
        session_id: uuid::v7().to_string(),
        cwd: dir.to_path_buf(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: String::new(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: mode,
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    }
}

/// Two `edit` calls hitting the same file in one parallel batch,
/// each replacing a different line. Both changes must survive.
///
/// What guarantees this now is the per-path pipeline: both calls
/// resolve to the same `tool::mutation_key`, so
/// `execute_tool_calls` puts them in one group and awaits the first
/// to completion before starting the second. The second edit reads
/// a file that already contains the first edit's write.
///
/// It is worth being precise about what changed, because the test
/// body did not. Before the pipeline this test also passed, but by
/// accident: `EditTool::execute` contains no `.await` between
/// `read_to_string` and `fs::write`, and `join_all` polls every
/// tool future on ONE task, so nothing could preempt an edit
/// mid-read-modify-write. That property still holds, and it must
/// still not be relied on — it is one keystroke from evaporating
/// (switching `edit` to `tokio::fs::…().await` reads like a
/// harmless async cleanup), and a second mechanism quietly
/// disappearing is exactly the kind of thing that goes unnoticed
/// while a test stays green for the wrong reason. The grouping is
/// the designed guarantee; the no-await property is an accident
/// that happens to agree with it.
///
/// So this test now asserts the pipeline works. If it goes red,
/// suspect the grouping in `execute_tool_calls` or the key in
/// `tool::mutation_key`, not `edit.rs`.
#[tokio::test]
async fn parallel_edits_to_one_file_keep_both_changes() {
    let dir = tmp();
    let target = dir.join("foo.txt");
    std::fs::write(&target, "alpha\nbravo\n").unwrap();

    let mut agent = concurrency_agent(&dir, crate::config::ToolExecMode::Parallel);
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);

    agent
        .execute_tool_calls(
            vec![
                ToolCall {
                    id: "e1".into(),
                    name: "edit".into(),
                    arguments: json!({
                        "path": "foo.txt",
                        "oldText": "alpha",
                        "newText": "ALPHA"
                    }),
                },
                ToolCall {
                    id: "e2".into(),
                    name: "edit".into(),
                    arguments: json!({
                        "path": "foo.txt",
                        "oldText": "bravo",
                        "newText": "BRAVO"
                    }),
                },
            ],
            &tx,
            None,
        )
        .await
        .expect("execute");
    while rx.try_recv().is_ok() {}

    let got = std::fs::read_to_string(&target).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(
        got, "ALPHA\nBRAVO\n",
        "both edits must survive; a lost update here means the \
         read-modify-write in edit.rs gained a yield point"
    );
}

/// The batch shape that actually loses data: two `bash` calls
/// mutating one file.
///
/// `bash` awaits, so unlike `edit` it has no atomic critical
/// section. Both children are spawned before either yields control
/// back, both snapshot the file at t≈spawn, both write their own
/// snapshot back at t≈spawn+300ms — so whichever writes second
/// silently reverts the other. Each command is a read-modify-write
/// straddling a sleep, which is the shape of any real `sed -i`,
/// formatter, or codemod the model might reach for.
///
/// Note this is NOT reachable by pairing `bash` with `edit`: a
/// same-batch `edit` finishes its whole read-modify-write in
/// microseconds, while bash needs milliseconds just to fork/exec,
/// so bash always snapshots the post-edit file. The exposure is
/// specifically bash-against-bash, where the two sides are
/// symmetric and neither has an atomic section.
///
/// **Fixed by per-tool `executionMode`.** `bash` declares
/// [`crate::tool::ExecutionMode::Sequential`], and a `Sequential`
/// tool anywhere in a batch serializes the whole batch, so the two
/// commands can no longer overlap. Previously this test was
/// `#[ignore]`d as a known bug — it failed nondeterministically
/// while BOTH tools reported success, so nothing surfaced the loss
/// to the model. It is the pin for the fix now, not a
/// demonstration of the bug.
///
/// Teeth: set `bash`'s `execution_mode` back to `Parallel`, or add
/// `bash = "parallel"` to `[tool_exec_overrides]`, and this reds.
#[tokio::test]
async fn parallel_bash_calls_on_one_file_lose_an_update() {
    let dir = tmp();
    let target = dir.join("foo.txt");
    std::fs::write(&target, "alpha\nbravo\n").unwrap();

    let mut agent = concurrency_agent(&dir, crate::config::ToolExecMode::Parallel);
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);

    agent
        .execute_tool_calls(
            vec![
                ToolCall {
                    id: "b1".into(),
                    name: "bash".into(),
                    arguments: json!({
                        "command":
                            "snap=$(cat foo.txt); sleep 0.3; \
                             printf '%s' \"${snap/alpha/ALPHA}\" > foo.txt"
                    }),
                },
                ToolCall {
                    id: "b2".into(),
                    name: "bash".into(),
                    arguments: json!({
                        "command":
                            "snap=$(cat foo.txt); sleep 0.3; \
                             printf '%s' \"${snap/bravo/BRAVO}\" > foo.txt"
                    }),
                },
            ],
            &tx,
            None,
        )
        .await
        .expect("execute");
    while rx.try_recv().is_ok() {}

    let got = std::fs::read_to_string(&target).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        got.contains("ALPHA") && got.contains("BRAVO"),
        "both mutations must survive, got {got:?} — one bash wrote \
         back a snapshot taken before the other committed"
    );
}

// ─────────── the per-path pipeline itself (v0.11.0) ───────────

/// A stand-in for `write` that yields for `delay_ms` before touching
/// the file, so the grouping becomes observable in wall-clock time.
///
/// The real `write` finishes its whole read-modify-write without an
/// `.await`, which is precisely why timing cannot distinguish
/// parallel from serial with it. This tool has the yield point the
/// real one lacks — i.e. it is the shape the real one might become —
/// so it measures the pipeline rather than an implementation
/// accident of `write.rs`.
struct SlowWriteTool {
    delay_ms: u64,
    /// Tags in the order calls actually *finished*. Some effects of
    /// (mis)grouping are invisible in the resulting file contents
    /// but plain here — notably a reorder, where the same writes
    /// land in the same places, just not in the order the model
    /// asked for.
    journal: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// How many calls are inside `execute` right now.
    in_flight: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// High-water mark of `in_flight`. This, not wall clock, is what
    /// the grouping tests assert on: "2 calls took less than 750ms"
    /// infers overlap from a stopwatch, and a loaded machine running
    /// the rest of the suite in parallel can blow that budget while
    /// the calls really were concurrent. Watching the counter
    /// answers the actual question — did two of these run at once —
    /// with no timing assumption at all.
    peak: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}
#[async_trait::async_trait]
impl crate::tool::Tool for SlowWriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".into(),
            description: "slow write stand-in".into(),
            parameters: json!({"type":"object","properties":{"path":{"type":"string"}}}),
        }
    }
    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &crate::tool::ToolContext,
    ) -> Result<crate::tool::ToolOutput, crate::tool::ToolError> {
        use std::sync::atomic::Ordering;
        let path = args["path"].as_str().unwrap_or_default().to_string();
        let abs = crate::tool::resolve_in_cwd(&ctx.cwd, &path)
            .map_err(crate::tool::ToolError::Execution)?;
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        // Read-modify-write straddling a yield: appends its own tag
        // to whatever it saw. Two of these racing lose a tag.
        let before = std::fs::read_to_string(&abs).unwrap_or_default();
        tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
        let tag = args["content"].as_str().unwrap_or("?");
        std::fs::write(&abs, format!("{before}{tag}")).unwrap();
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tag.to_string());
        Ok(crate::tool::ToolOutput {
            content: "ok".into(),
            is_error: false,
            metadata: None,
            images: Vec::new(),
        })
    }
}

/// Registry whose `write` is the slow stand-in above, plus the
/// completion journal and the concurrency watermark it writes into.
/// Built from `new()` rather than `standard()` so `register_external`
/// does not hit the anti-shadowing refusal.
#[allow(clippy::type_complexity)]
fn slow_write_registry(
    delay_ms: u64,
) -> (
    ToolRegistry,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    let journal = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let peak = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut r = ToolRegistry::new();
    r.register_external(std::sync::Arc::new(SlowWriteTool {
        delay_ms,
        journal: journal.clone(),
        in_flight: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        peak: peak.clone(),
    }))
    .expect("fresh registry has no `write` to shadow");
    (r, journal, peak)
}

/// The over-serialization guard. Two `write` calls to DIFFERENT
/// files get different mutation keys, so they must land in different
/// groups and still run concurrently.
///
/// This is the failure mode a naive "just take one global file lock"
/// fix would have: correct, and quietly half the throughput on every
/// multi-file batch the model emits (which is most of them).
#[tokio::test]
async fn parallel_writes_to_different_paths_stay_parallel() {
    let dir = tmp();
    std::fs::write(dir.join("a.txt"), "").unwrap();
    std::fs::write(dir.join("b.txt"), "").unwrap();

    let mut agent = concurrency_agent(&dir, crate::config::ToolExecMode::Parallel);
    let (registry, _journal, peak) = slow_write_registry(100);
    agent.registry = registry;
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);

    agent
        .execute_tool_calls(
            vec![
                ToolCall {
                    id: "w1".into(),
                    name: "write".into(),
                    arguments: json!({"path": "a.txt", "content": "A"}),
                },
                ToolCall {
                    id: "w2".into(),
                    name: "write".into(),
                    arguments: json!({"path": "b.txt", "content": "B"}),
                },
            ],
            &tx,
            None,
        )
        .await
        .expect("execute");
    while rx.try_recv().is_ok() {}

    let a = std::fs::read_to_string(dir.join("a.txt")).unwrap();
    let b = std::fs::read_to_string(dir.join("b.txt")).unwrap();
    let peak = peak.load(std::sync::atomic::Ordering::SeqCst);
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(
        (a.as_str(), b.as_str()),
        ("A", "B"),
        "both writes must land"
    );
    assert_eq!(
        peak, 2,
        "two writes to different paths must be in flight at once; peak \
         concurrency was {peak} — the mutation key is over-matching and \
         grouping unrelated files together"
    );
}

/// The other side of the same coin: two `write` calls to the SAME
/// file share a key, so the pipeline must serialize them.
///
/// Both assertions matter. The concurrency watermark proves they
/// did not overlap; the content one proves the serialization
/// actually prevented the lost update, and that the calls ran in
/// the order the model emitted them rather than whatever order the
/// executor found convenient.
#[tokio::test]
async fn parallel_writes_to_one_path_are_serialized_in_order() {
    let dir = tmp();
    std::fs::write(dir.join("a.txt"), "").unwrap();

    let mut agent = concurrency_agent(&dir, crate::config::ToolExecMode::Parallel);
    let (registry, _journal, peak) = slow_write_registry(100);
    agent.registry = registry;
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);

    agent
        .execute_tool_calls(
            vec![
                ToolCall {
                    id: "w1".into(),
                    name: "write".into(),
                    arguments: json!({"path": "a.txt", "content": "A"}),
                },
                // Same file, spelled differently on purpose: the key
                // must collapse `./a.txt` onto `a.txt`.
                ToolCall {
                    id: "w2".into(),
                    name: "write".into(),
                    arguments: json!({"path": "./a.txt", "content": "B"}),
                },
            ],
            &tx,
            None,
        )
        .await
        .expect("execute");
    while rx.try_recv().is_ok() {}

    let got = std::fs::read_to_string(dir.join("a.txt")).unwrap();
    let peak = peak.load(std::sync::atomic::Ordering::SeqCst);
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(
        got, "AB",
        "same-file writes must serialize in model order; {got:?} means \
         the second call snapshotted the file before the first wrote"
    );
    assert_eq!(
        peak, 1,
        "the two spellings must share a key and never overlap; peak \
         concurrency was {peak}"
    );
}

/// The grouping contract, tested directly on the pure function so
/// the ordering properties `execute_tool_calls` relies on are pinned
/// without timing.
/// A `Sequential` tool anywhere collapses the batch to one group,
/// which is what serializes it. The opposite mistake — N groups of
/// one — looks similar and runs everything concurrently, so this
/// asserts the shape and not just the count.
#[test]
fn a_sequential_tool_anywhere_serializes_the_whole_batch() {
    let reg = ToolRegistry::standard();
    let cwd = tmp();
    let calls = vec![
        ToolCall {
            id: "r".into(),
            name: "read".into(),
            arguments: json!({"path": "a"}),
        },
        ToolCall {
            id: "b".into(),
            name: "bash".into(),
            arguments: json!({"command": "true"}),
        },
        ToolCall {
            id: "g".into(),
            name: "grep".into(),
            arguments: json!({"pattern": "x"}),
        },
    ];
    let groups = group_batch(&reg, &cwd, calls, &Default::default());
    assert_eq!(groups.len(), 1, "one group = serial; got {groups:?}");
    assert_eq!(groups[0].len(), 3, "all three calls in that one group");
    // Model order preserved inside the group.
    let ids: Vec<&str> = groups[0].iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, vec!["r", "b", "g"]);
    let _ = std::fs::remove_dir_all(&cwd);
}

/// Without a `Sequential` tool the batcher behaves exactly as
/// before, which is what keeps the fix from costing every batch.
#[test]
fn a_batch_with_no_sequential_tool_still_groups_by_path() {
    let reg = ToolRegistry::standard();
    let cwd = tmp();
    let calls = vec![
        ToolCall {
            id: "r".into(),
            name: "read".into(),
            arguments: json!({"path": "a"}),
        },
        ToolCall {
            id: "g".into(),
            name: "grep".into(),
            arguments: json!({"pattern": "x"}),
        },
    ];
    let groups = group_batch(&reg, &cwd, calls, &Default::default());
    assert_eq!(groups.len(), 2, "still concurrent; got {groups:?}");
    let _ = std::fs::remove_dir_all(&cwd);
}

/// The override outranks the tool in BOTH directions. The
/// parallel-bash direction is the one worth pinning: it is the
/// user taking back a safety default, which they are allowed to do
/// and which a one-directional implementation would silently
/// ignore.
#[test]
fn a_user_override_outranks_the_tools_own_declaration() {
    let reg = ToolRegistry::standard();
    let cwd = tmp();
    let bash_and_read = || {
        vec![
            ToolCall {
                id: "b".into(),
                name: "bash".into(),
                arguments: json!({"command": "true"}),
            },
            ToolCall {
                id: "r".into(),
                name: "read".into(),
                arguments: json!({"path": "a"}),
            },
        ]
    };

    // bash forced back to parallel: two groups again.
    let mut ov = std::collections::BTreeMap::new();
    ov.insert("bash".to_string(), crate::tool::ExecutionMode::Parallel);
    assert_eq!(
        group_batch(&reg, &cwd, bash_and_read(), &ov).len(),
        2,
        "an explicit `bash = \"parallel\"` must be honored"
    );

    // read forced to sequential: one group, even though bash is
    // the only tool that declares it.
    let mut ov = std::collections::BTreeMap::new();
    ov.insert("read".to_string(), crate::tool::ExecutionMode::Sequential);
    ov.insert("bash".to_string(), crate::tool::ExecutionMode::Parallel);
    assert_eq!(
        group_batch(&reg, &cwd, bash_and_read(), &ov).len(),
        1,
        "`read = \"sequential\"` must serialize the batch"
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn group_by_mutation_key_shapes_the_batch() {
    let dir = tmp();
    std::fs::write(dir.join("a.txt"), "x").unwrap();
    std::fs::write(dir.join("b.txt"), "x").unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();
    let registry = ToolRegistry::standard();

    let call = |id: &str, name: &str, args: serde_json::Value| ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args,
    };

    // `bash` is forced back to Parallel for this test ONLY. It is
    // about mutation-key grouping, and bash's Sequential
    // declaration would collapse the whole batch to one group
    // before the key logic ever ran — a real behaviour, pinned by
    // `a_sequential_tool_anywhere_serializes_the_whole_batch`, but
    // not the one under test here.
    let mut bash_parallel = std::collections::BTreeMap::new();
    bash_parallel.insert("bash".to_string(), crate::tool::ExecutionMode::Parallel);

    let groups = group_batch(
        &registry,
        &dir,
        vec![
            call(
                "1",
                "edit",
                json!({"path": "a.txt", "oldText": "x", "newText": "y"}),
            ),
            call("2", "bash", json!({"command": "ls"})),
            call("3", "write", json!({"path": "./a.txt", "content": "z"})),
            call("4", "read", json!({"path": "a.txt"})),
            call("5", "write", json!({"path": "b.txt", "content": "z"})),
            call(
                "6",
                "edit",
                json!({"path": "a.txt", "oldText": "x", "newText": "w"}),
            ),
        ],
        &bash_parallel,
    );

    let ids: Vec<Vec<&str>> = groups
        .iter()
        .map(|g| g.iter().map(|c| c.id.as_str()).collect())
        .collect();

    assert_eq!(
        ids,
        vec![
            // a.txt: all three spellings collapse, in model order,
            // and the group sits where its FIRST member was.
            vec!["1", "3", "6"],
            // bash and read are unserialized, each its own group.
            vec!["2"],
            vec!["4"],
            // b.txt is a separate file, so a separate group.
            vec!["5"],
        ],
        "grouping must collapse same-file mutations in model order \
         while leaving everything else parallel"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Gateway-mangled names must still group. If `Write_tool` failed to
/// canonicalize to `write` here, the key would come back `None` and
/// the serialization would silently not happen — a failure that is
/// invisible except as a rare lost update.
#[test]
fn group_by_mutation_key_canonicalizes_mangled_tool_names() {
    let dir = tmp();
    std::fs::write(dir.join("a.txt"), "x").unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();

    let groups = group_batch(
        &ToolRegistry::standard(),
        &dir,
        vec![
            ToolCall {
                id: "1".into(),
                name: "Write_tool".into(),
                arguments: json!({"path": "a.txt", "content": "z"}),
            },
            ToolCall {
                id: "2".into(),
                name: "EDIT_TOOL".into(),
                arguments: json!({"path": "a.txt", "oldText": "x", "newText": "y"}),
            },
        ],
        &Default::default(),
    );

    assert_eq!(groups.len(), 1, "mangled names must canonicalize and group");
    assert_eq!(groups[0].len(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Sequential mode must NOT be regrouped: its contract is "every
/// call, one at a time, in the order the model emitted them", and
/// grouping reorders a batch — same-key calls migrate to the
/// position of the first of them. In the batch below, grouping would
/// hoist `C` (a.txt) ahead of `B` (b.txt).
///
/// The assertion is on completion ORDER, not on timing or file
/// contents, because those two do not distinguish the cases: a
/// grouped Sequential run still awaits every group serially, so it
/// still takes 3×200ms, and `a.txt` still ends up "AC" and `b.txt`
/// still "B" either way. The reorder is the entire observable
/// difference, and for a `write`-then-`bash`-then-`write` chain —
/// exactly what `sequential` exists to serve — a reorder is a
/// correctness bug.
#[tokio::test]
async fn sequential_mode_is_not_regrouped() {
    let dir = tmp();
    std::fs::write(dir.join("a.txt"), "").unwrap();
    std::fs::write(dir.join("b.txt"), "").unwrap();

    let mut agent = concurrency_agent(&dir, crate::config::ToolExecMode::Sequential);
    let (registry, journal, _peak) = slow_write_registry(50);
    agent.registry = registry;
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);

    agent
        .execute_tool_calls(
            vec![
                ToolCall {
                    id: "w1".into(),
                    name: "write".into(),
                    arguments: json!({"path": "a.txt", "content": "A"}),
                },
                ToolCall {
                    id: "w2".into(),
                    name: "write".into(),
                    arguments: json!({"path": "b.txt", "content": "B"}),
                },
                // Same key as w1. Grouping would pull this call up
                // next to it, ahead of w2.
                ToolCall {
                    id: "w3".into(),
                    name: "write".into(),
                    arguments: json!({"path": "a.txt", "content": "C"}),
                },
            ],
            &tx,
            None,
        )
        .await
        .expect("execute");
    while rx.try_recv().is_ok() {}

    let order = journal.lock().unwrap().clone();
    let a = std::fs::read_to_string(dir.join("a.txt")).unwrap();
    let b = std::fs::read_to_string(dir.join("b.txt")).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(
        order,
        vec!["A", "B", "C"],
        "sequential mode must run the batch in model order; \
         [\"A\", \"C\", \"B\"] means the per-path grouping leaked into \
         the Sequential arm and reordered the batch"
    );
    assert_eq!((a.as_str(), b.as_str()), ("AC", "B"));
}

/// The same batch as the test above under
/// `tool_exec_mode = "sequential"`. The first bash is awaited to
/// completion before the second is spawned at all, so the second
/// snapshots the first's output instead of racing it and both
/// mutations land.
///
/// This is what makes `sequential` a genuine mitigation rather than
/// a placebo — at the cost of serialising every tool in the batch.
#[tokio::test]
async fn sequential_mode_prevents_the_concurrent_bash_race() {
    let dir = tmp();
    let target = dir.join("foo.txt");
    std::fs::write(&target, "alpha\nbravo\n").unwrap();

    let mut agent = concurrency_agent(&dir, crate::config::ToolExecMode::Sequential);
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);

    agent
        .execute_tool_calls(
            vec![
                ToolCall {
                    id: "b1".into(),
                    name: "bash".into(),
                    arguments: json!({
                        "command":
                            "snap=$(cat foo.txt); sleep 0.3; \
                             printf '%s' \"${snap/alpha/ALPHA}\" > foo.txt"
                    }),
                },
                ToolCall {
                    id: "b2".into(),
                    name: "bash".into(),
                    arguments: json!({
                        "command":
                            "snap=$(cat foo.txt); sleep 0.3; \
                             printf '%s' \"${snap/bravo/BRAVO}\" > foo.txt"
                    }),
                },
            ],
            &tx,
            None,
        )
        .await
        .expect("execute");
    while rx.try_recv().is_ok() {}

    let got = std::fs::read_to_string(&target).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        got.contains("ALPHA") && got.contains("BRAVO"),
        "sequential mode must serialise the batch, got {got:?}"
    );
}

// ── Manual steers through the pending ledger ─────────────────────

/// One round: Start, one text chunk, Stop. No tool calls, so a
/// single `run_turn` pass is all the steer pump gets.
struct OneQuietRound;
#[async_trait::async_trait]
impl Provider for OneQuietRound {
    fn id(&self) -> &'static str {
        "quiet"
    }
    async fn stream_turn(
        &self,
        _ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        let _ = tx
            .send(AgentEvent::Start {
                message_id: "m".into(),
            })
            .await;
        let _ = tx
            .send(AgentEvent::TextDelta {
                content_index: 0,
                text: "ok".into(),
            })
            .await;
        let _ = tx
            .send(AgentEvent::Done {
                finish_reason: FinishReason::Stop,
                usage: Usage::default(),
            })
            .await;
        Ok(Usage::default())
    }
}

fn quiet_agent(dir: &crate::ScratchPath, session_path: &std::path::Path) -> Agent {
    Agent {
        context: Context::default(),
        provider: Box::new(OneQuietRound),
        registry: ToolRegistry::standard(),
        session_path: session_path.to_path_buf(),
        session_id: uuid::v7().to_string(),
        cwd: dir.to_path_buf(),
        permission: PermissionGate::from_cli(false, None),
        hooks: HooksConfig::default(),
        model: "quiet".into(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        plugin_grants: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    }
}

/// The pump's take is the consumption half of the contract: the
/// marker names the entry, the take removes it from the ledger
/// (the dock row goes with it), the text lands in the session
/// exactly once, and `SteerTaken` is the one console echo the TUI
/// renders for it.
#[tokio::test]
async fn a_manual_steer_is_taken_at_the_model_boundary_and_emitted_once() {
    let dir = tmp();
    let session_path = dir.join("manual_steer.jsonl");
    std::fs::write(&session_path, "").unwrap();

    let ledger = std::sync::Arc::new(crate::steer_ledger::SteerLedger::default());
    let id = ledger.enqueue("mid-turn steer".into());
    let (steer_tx, steer_rx) = mpsc::channel::<SteerMessage>(8);
    steer_tx
        .send(SteerMessage::ManualSteer {
            id,
            ledger: std::sync::Arc::clone(&ledger),
        })
        .await
        .unwrap();

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let mut agent = quiet_agent(&dir, &session_path);
    agent
        .run_turn("go", &tx, None, Some(steer_rx))
        .await
        .expect("turn");

    assert!(ledger.is_empty(), "the pump's take consumed the message");
    let raw = std::fs::read_to_string(&session_path).expect("session file");
    assert_eq!(
        raw.matches("mid-turn steer").count(),
        1,
        "the text is persisted exactly once, not echoed anywhere else"
    );
    assert!(
        agent.pending_follow_ups.is_empty(),
        "a taken steer is not also queued as a follow-up"
    );

    drop(tx);
    let mut taken = Vec::new();
    while let Some(ev) = rx.recv().await {
        if let AgentEvent::SteerTaken { text, sent_at } = ev {
            let sent_at = sent_at.expect("send time");
            assert!(
                raw.lines()
                    .any(|l| l.contains("mid-turn steer") && l.contains(&sent_at)),
                "the echo and the session share one time"
            );
            taken.push(text);
        }
    }
    assert_eq!(
        taken,
        vec!["mid-turn steer".to_string()],
        "one SteerTaken event, verbatim — the TUI's single echo"
    );
}

/// The other side of the race: the user pressed ↑ before the
/// model-call boundary, so the pump's take gets `None` and the
/// turn must not use the message at all — no session entry, no
/// echo event, nothing in the next request's history.
#[tokio::test]
async fn a_steer_retrieved_before_the_boundary_is_not_delivered() {
    let dir = tmp();
    let session_path = dir.join("retrieved_steer.jsonl");
    std::fs::write(&session_path, "").unwrap();

    let ledger = std::sync::Arc::new(crate::steer_ledger::SteerLedger::default());
    let id = ledger.enqueue("retrieved steer".into());
    // ↑ wins the race before the marker is even processed.
    assert_eq!(ledger.take_all(), vec!["retrieved steer".to_string()]);
    let (steer_tx, steer_rx) = mpsc::channel::<SteerMessage>(8);
    steer_tx
        .send(SteerMessage::ManualSteer {
            id,
            ledger: std::sync::Arc::clone(&ledger),
        })
        .await
        .unwrap();

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let mut agent = quiet_agent(&dir, &session_path);
    agent
        .run_turn("go", &tx, None, Some(steer_rx))
        .await
        .expect("turn");

    let raw = std::fs::read_to_string(&session_path).expect("session file");
    assert!(
        !raw.contains("retrieved steer"),
        "the turn must not use text that is back in the editor: {raw}"
    );
    assert!(agent.pending_follow_ups.is_empty());
    assert!(ledger.is_empty());

    drop(tx);
    let mut taken = Vec::new();
    while let Some(ev) = rx.recv().await {
        if let AgentEvent::SteerTaken { text, .. } = ev {
            taken.push(text);
        }
    }
    assert!(
        taken.is_empty(),
        "no echo for a message the turn did not take: {taken:?}"
    );
}

/// Esc/cancel drains the channel, but a `ManualSteer` marker is
/// only a claim — the entry stays in the ledger, visible in the
/// dock and takeable with ↑, instead of being silently demoted
/// into the follow-up queue where ↑ could never reach it.
#[test]
fn draining_a_turn_leaves_waiting_manual_steers_in_the_ledger() {
    let dir = tmp();
    let session_path = dir.join("drain.jsonl");
    std::fs::write(&session_path, "").unwrap();
    let mut agent = quiet_agent(&dir, &session_path);

    let ledger = std::sync::Arc::new(crate::steer_ledger::SteerLedger::default());
    let id = ledger.enqueue("esc must not lose me".into());
    let (steer_tx, steer_rx) = mpsc::channel::<SteerMessage>(4);
    steer_tx
        .try_send(SteerMessage::ManualSteer {
            id,
            ledger: std::sync::Arc::clone(&ledger),
        })
        .unwrap();
    let mut steer_rx = Some(steer_rx);

    agent.drain_steer_to_follow_ups(&mut steer_rx, &mut Vec::new());

    assert_eq!(
        ledger.take_all(),
        vec!["esc must not lose me".to_string()],
        "still waiting: the dock shows it, ↑ can retrieve it, the next pick starts it"
    );
    assert!(
        agent.pending_follow_ups.is_empty(),
        "a marker is never demoted — demoting would hide it from ↑"
    );
}

/// A submission is accepted only when the work beside it succeeded,
/// whichever side of that work the model put it on.
#[tokio::test]
async fn step_done_waits_for_siblings_and_is_refused_when_one_fails() {
    let dir = tmp();
    let brief = crate::tool::step_done::tests::fixture(&dir);
    let session_path = dir.join("session.jsonl");
    std::fs::write(&session_path, "").unwrap();
    let mut agent = Agent::load_session(&chat_fixture().0.session_path, &dir).unwrap();
    agent.session_path = session_path.clone();
    agent.registry = ToolRegistry::standard();
    assert!(agent.registry.register_step_done(Some(&brief)));
    let step = dir.join("steps/01.md");
    let call = |id: &str, name: &str, arguments| ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    };
    let submit =
        |id: &str, summary: &str| call(id, "step_done", json!({"step": 1, "summary": summary}));
    // Slow enough that a parallel step_done would finish first.
    let work = |id: &str, exit: u8| {
        let command = format!("sleep 0.2; test ! -e steps/01.md || exit 9; exit {exit}");
        call(id, "bash", json!({ "command": command }))
    };
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(256);
    tokio::spawn(async move { while rx.recv().await.is_some() {} });

    for (n, calls) in [
        vec![submit("s1", "early"), work("w1", 1)],
        vec![work("w2", 1), submit("s2", "late")],
    ]
    .into_iter()
    .enumerate()
    {
        let ids: Vec<_> = calls.iter().map(|c| c.id.clone()).collect();
        let errors = agent.execute_tool_calls(calls, &tx, None).await.unwrap();
        assert_eq!(errors, vec![true, true]);
        assert!(!step.exists(), "batch {n} must not submit");
        let session = std::fs::read_to_string(&session_path).unwrap();
        for id in ids {
            let result = format!(r#""tool_call_id":"{id}""#);
            assert_eq!(session.matches(&result).count(), 1, "{session}");
        }
        assert!(session.contains("step not submitted"), "{session}");
    }

    // Retry beside successful work, submission first: it still runs last.
    let errors = agent
        .execute_tool_calls(vec![submit("s3", "retried"), work("w3", 0)], &tx, None)
        .await
        .unwrap();
    assert_eq!(errors, vec![false, false]);
    assert!(std::fs::read_to_string(&step).unwrap().contains("retried"));

    // A standalone resubmission replaces the delivery.
    let errors = agent
        .execute_tool_calls(vec![submit("s4", "revised")], &tx, None)
        .await
        .unwrap();
    assert_eq!(errors, vec![false]);
    assert!(std::fs::read_to_string(&step).unwrap().contains("revised"));
    let results: Vec<_> = agent
        .context
        .messages
        .iter()
        .filter_map(|m| match m {
            ContextMessage::Tool {
                tool_call_id,
                is_error,
                ..
            } => Some((tool_call_id.as_str(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        [
            ("w1", true),
            ("s1", true),
            ("w2", true),
            ("s2", true),
            ("w3", false),
            ("s3", false),
            ("s4", false)
        ]
    );
}
