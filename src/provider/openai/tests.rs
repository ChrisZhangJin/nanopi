use super::*;
use crate::agent::context::{ContextMessage, ToolSpec};
use crate::event::AgentEvent;

/// A conversation touching every message shape: system, user,
/// assistant with a tool call, and the tool result last.
fn cache_ctx() -> Context {
    let mut ctx = Context::default();
    ctx.system = Some("sys".into());
    ctx.push_user_text("hi");
    ctx.messages.push(ContextMessage::Assistant {
        content: vec![crate::agent::context::AssistantBlock::ToolCall {
            call: crate::agent::context::ToolCallBlock {
                id: "c1".into(),
                name: "bash".into(),
                arguments: json!({"command": "ls"}),
            },
        }],
    });
    ctx.push_tool_result("c1", "out", false);
    for name in ["bash", "read"] {
        ctx.tools.push(ToolSpec {
            name: name.into(),
            description: "d".into(),
            parameters: json!({"type": "object"}),
        });
    }
    ctx
}

fn wire(ctx: &Context, model: &str, account: Option<bool>) -> String {
    let cache = crate::provider::prompt_cache_enabled(model, account);
    serde_json::to_string(&build_request(ctx, model, cache)).unwrap()
}

/// Claude (with or without routing prefixes) gets exactly three
/// breakpoints: last tool, system part, last message (string content
/// → message level).
#[test]
fn claude_request_carries_three_cache_breakpoints() {
    for model in [
        "claude-sonnet-5-5",
        "anthropic/claude-opus-5-5",
        "office/anthropic/claude-opus-5-5",
    ] {
        let body = wire(&cache_ctx(), model, None);
        assert_eq!(body.matches("cache_control").count(), 3, "{model}: {body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        let marker = json!({"type": "ephemeral"});
        assert_eq!(
            v["messages"][0]["content"],
            json!([{"type": "text", "text": "sys", "cache_control": marker}])
        );
        assert_eq!(v["tools"][1]["cache_control"], marker);
        assert!(v["tools"][0].get("cache_control").is_none());
        let last = &v["messages"][3];
        assert_eq!(
            (last["role"].as_str(), &last["cache_control"]),
            (Some("tool"), &marker)
        );
        assert_eq!(last["content"], "out");
        for m in &v["messages"].as_array().unwrap()[1..3] {
            assert!(m.get("cache_control").is_none(), "{m}");
        }
    }
}

/// Without breakpoints the body is byte-for-byte the pre-cache wire
/// format: system as a plain string, no `cache_control` anywhere.
#[test]
fn non_claude_request_is_unchanged() {
    const BEFORE: &str = r#"{"model":"gpt-5.6","messages":[{"role":"system","content":"sys"},{"role":"user","content":"hi"},{"role":"assistant","content":"","tool_calls":[{"id":"c1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"ls\"}"}}]},{"role":"tool","content":"out","tool_call_id":"c1"}],"stream":true,"stream_options":{"include_usage":true},"tools":[{"type":"function","function":{"name":"bash","description":"d","parameters":{"type":"object"}}},{"type":"function","function":{"name":"read","description":"d","parameters":{"type":"object"}}}]}"#;
    for model in ["gpt-5.6", "office/qwen3-coder", "glm-claude-like"] {
        let body = wire(&cache_ctx(), model, None);
        assert_eq!(body.matches("cache_control").count(), 0, "{model}");
        assert_eq!(body, BEFORE.replace("gpt-5.6", model));
    }
}

/// The account override wins over the model rule both ways.
#[test]
fn account_prompt_cache_overrides_model_rule() {
    let off = wire(&cache_ctx(), "anthropic/claude-opus-5-5", Some(false));
    assert_eq!(off.matches("cache_control").count(), 0);
    assert_eq!(
        off,
        wire(&cache_ctx(), "gpt-5.6", None).replace("gpt-5.6", "anthropic/claude-opus-5-5")
    );
    assert_eq!(
        wire(&cache_ctx(), "gpt-5.6", Some(true))
            .matches("cache_control")
            .count(),
        3
    );
}

/// Array content takes the mark on its last text part (a message-
/// level mark there is dropped by LiteLLM); without a text part the
/// breakpoint is skipped. No tools / no system → no such breakpoint.
#[test]
fn array_last_message_marks_last_text_part() {
    let mut ctx = Context::default();
    ctx.system = Some("sys".into());
    ctx.push_tool_result_with_images(
        "c1",
        "img",
        false,
        vec![crate::tool::ImageAttachment {
            media_type: "image/png".into(),
            data_base64: "AAAA".into(),
        }],
    );
    let req = build_request(&ctx, "claude-sonnet-5-5", true);
    let body = serde_json::to_string(&req).unwrap();
    // System part + last text part; no tools.
    assert_eq!(body.matches("cache_control").count(), 2, "{body}");
    let last = req.messages.last().unwrap();
    assert!(last.cache_control.is_none());
    assert_eq!(last.content[0]["type"], "text");
    assert_eq!(
        last.content[0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert!(last.content[1].get("cache_control").is_none());

    let mut m = WireMessage {
        role: "user".into(),
        content: json!([{"type": "image_url", "image_url": {"url": "x"}}]),
        tool_call_id: None,
        tool_calls: None,
        cache_control: None,
    };
    mark_last_message(&mut m);
    assert_eq!(
        serde_json::to_string(&m)
            .unwrap()
            .matches("cache_control")
            .count(),
        0
    );

    let mut bare = Context::default();
    bare.push_user_text("hi");
    let body = serde_json::to_string(&build_request(&bare, "claude-sonnet-5-5", true)).unwrap();
    assert_eq!(body.matches("cache_control").count(), 1, "{body}");
}

/// The gateway-mangling fix-up here and
/// `ToolRegistry::canonical_name` must stay the same rule. They
/// were separate copies, and drifted the moment MCP added an
/// exception: this path still stripped `_tool` unconditionally, so
/// a server tool genuinely named `search_tool` arrived as
/// `mcp__github__search_tool`, was rewritten to
/// `mcp__github__search` before any registry saw it, and then
/// matched a *different* tool exactly — dispatched silently, with
/// the registry-side guard never consulted.
///
/// Asserting equality against the shared function rather than
/// re-spelling the expected strings is deliberate: it fails if the
/// two ever diverge again, which is the actual invariant.
#[test]
fn mangled_name_fixup_matches_the_registry_rule() {
    for name in [
        "Bash_tool",
        "ECHO_TOOL",
        "read",
        "mcp__github__search_tool",
        "MCP__GITHUB__SEARCH_TOOL",
        "mcp__x__y",
    ] {
        assert_eq!(
            normalize_mangled_tool_name(name),
            crate::tool::normalize_tool_name(name),
            "diverged on {name:?}"
        );
    }

    // The specific regression: an MCP name keeps its suffix.
    assert_eq!(
        normalize_mangled_tool_name("mcp__github__search_tool"),
        "mcp__github__search_tool"
    );
    // ...while the mangling this fix-up exists for still works.
    assert_eq!(normalize_mangled_tool_name("Bash_tool"), "bash");
}

#[test]
fn extract_error_from_plain_json() {
    let body = r#"{"error":{"message":"boom","type":"internal"}}"#;
    assert_eq!(extract_error_message(body).as_deref(), Some("boom"));
}

#[test]
fn extract_error_from_flat_string() {
    let body = r#"{"error":"OAuth expired"}"#;
    assert_eq!(
        extract_error_message(body).as_deref(),
        Some("OAuth expired")
    );
}

#[test]
fn extract_error_from_sse_stream() {
    let body = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"queue_timeout\",\"message\":\"queue full, retry later\"}}\n\ndata: [DONE]\n";
    assert_eq!(
        extract_error_message(body).as_deref(),
        Some("queue full, retry later")
    );
}

#[test]
fn extract_error_returns_none_on_html() {
    let body = "<html><body>502 Bad Gateway</body></html>";
    assert!(extract_error_message(body).is_none());
}

#[test]
fn build_request_basic() {
    let mut ctx = Context::default();
    ctx.system = Some("be helpful".into());
    ctx.push_user_text("hi");
    let req = build_request(&ctx, "m", false);
    assert_eq!(req.model, "m");
    assert_eq!(req.messages.len(), 2); // system + user
    assert_eq!(req.messages[0].role, "system");
    assert_eq!(req.messages[1].role, "user");
}

/// When a tool returns an image AND the model supports vision,
/// the OpenAI adapter emits the tool-role message as text-only
/// (per spec) followed by a synthetic user-role message with the
/// image encoded as an `image_url` data-URL block. That's how
/// OpenAI-compatible gateways surface tool-supplied images to
/// the underlying vision model.
#[test]
fn build_request_forwards_tool_images_via_follow_up_user_message() {
    let mut ctx = Context::default();
    ctx.push_tool_result_with_images(
        "call_A",
        "Read image file [image/png]",
        false,
        vec![crate::tool::ImageAttachment {
            media_type: "image/png".into(),
            data_base64: "AAAA".into(),
        }],
    );
    let req = build_request(&ctx, "gpt-4o", false);
    // Two messages: the tool result + the follow-up user with image_url.
    assert_eq!(req.messages.len(), 2);
    assert_eq!(req.messages[0].role, "tool");
    assert_eq!(req.messages[0].tool_call_id.as_deref(), Some("call_A"));

    // Follow-up must be a user message with an array content
    // holding a text block + an image_url block.
    assert_eq!(req.messages[1].role, "user");
    let blocks = req.messages[1]
        .content
        .as_array()
        .expect("follow-up user should use array content for multimodal");
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[1]["type"], "image_url");
    let url = blocks[1]["image_url"]["url"].as_str().unwrap();
    assert!(url.starts_with("data:image/png;base64,"));
    assert!(url.ends_with("AAAA"));
}

/// If the model doesn't do vision, we don't emit the follow-up
/// user message — just a text note on the tool result.
#[test]
fn build_request_skips_follow_up_for_text_only_model() {
    let mut ctx = Context::default();
    ctx.push_tool_result_with_images(
        "call_A",
        "Read image file [image/png]",
        false,
        vec![crate::tool::ImageAttachment {
            media_type: "image/png".into(),
            data_base64: "AAAA".into(),
        }],
    );
    let req = build_request(&ctx, "some-text-only-model", false);
    assert_eq!(
        req.messages.len(),
        1,
        "no follow-up user for non-vision model"
    );
    assert_eq!(req.messages[0].role, "tool");
    let text = req.messages[0].content.as_str().unwrap();
    assert!(text.contains("image(s) omitted"), "got {text:?}");
}

#[test]
fn build_request_with_tools() {
    let mut ctx = Context::default();
    ctx.push_user_text("hi");
    ctx.tools.push(ToolSpec {
        name: "bash".into(),
        description: "shell".into(),
        parameters: json!({"type":"object","properties":{"command":{"type":"string"}}}),
    });
    let req = build_request(&ctx, "m", false);
    assert_eq!(req.tools.len(), 1);
    assert_eq!(req.tools[0].function.name, "bash");
}

/// End-to-end wire-format regression for the `--continue` bug:
///
///   load_session (drops tools) → hydrate_resumed (must repopulate)
///   → build_request (must emit non-empty `tools`)
///
/// Under the bug, `hydrate_resumed` left `ctx.tools` empty, so
/// `WireRequest.tools` was `[]` — and because the field is marked
/// `skip_serializing_if = Vec::is_empty`, the `tools` key was
/// omitted from the outgoing JSON entirely. That's what made
/// minimax-M3 leak its native tool-call sentinel tokens
/// (`<]minimax[>`) into `content` as visible text after resume.
#[test]
fn resumed_session_outgoing_request_has_tools() {
    use crate::agent::build::SkillLoadPolicy;
    use crate::agent::loop_::{Agent, HooksConfig};
    use crate::agent::permission::PermissionGate;
    use crate::session::SessionEntry;
    use crate::tool::ToolRegistry;
    use crate::util::{time, uuid};

    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();

    let cwd = std::env::temp_dir().join(format!("nanopi-resume-cwd-{}", uuid::v7()));
    std::fs::create_dir_all(&cwd).unwrap();

    // Mint a session that already exercised a tool — this mirrors the
    // real 3.jsonl repro: prior turn made a tool_call, tool_result
    // returned, then the user asks a new question and hits --continue.
    let (path, _hdr) =
        crate::session::new_session(&cwd, "minimax-M3", "https://api.minimaxi.com/v1")
            .expect("new session");
    crate::session::append_entry(
        &path,
        &SessionEntry::Message {
            id: uuid::v7().to_string(),
            timestamp: time::now_iso8601(),
            role: "user".into(),
            content: "list this folder".into(),
            model: None,
            origin: None,
        },
    )
    .unwrap();
    crate::session::append_entry(
        &path,
        &SessionEntry::ToolCall {
            id: "call_prior".into(),
            timestamp: time::now_iso8601(),
            tool_name: "ls".into(),
            arguments: json!({"path": "."}),
        },
    )
    .unwrap();
    crate::session::append_entry(
        &path,
        &SessionEntry::ToolResult {
            tool_call_id: "call_prior".into(),
            timestamp: time::now_iso8601(),
            content: "".into(),
            is_error: false,
            images: Vec::new(),
        },
    )
    .unwrap();

    // Full --continue pipeline: load + hydrate.
    let mut agent = Agent::load_session(&path, &cwd).expect("load");
    let registry = ToolRegistry::standard();
    let expected_tools = registry.all_specs().len();
    let _ = agent.hydrate_resumed(
        Box::new(OpenAiProvider::new(
            "https://api.minimaxi.com/v1",
            "",
            "minimax-M3",
        )),
        registry,
        PermissionGate::from_cli(false, None),
        HooksConfig::default(),
        "minimax-M3".into(),
        "https://api.minimaxi.com/v1".into(),
        "".into(),
        SkillLoadPolicy::default(),
        true,
        crate::agent::prompt_override::PromptOverrides::default(),
        &[],
    );

    // Wire body — serialize to JSON to actually exercise the
    // `skip_serializing_if` path that hid the bug.
    let req = build_request(&agent.context, "minimax-M3", false);
    let body = serde_json::to_value(&req).expect("serialize wire body");
    assert_eq!(body["stream_options"]["include_usage"], true);
    let tools = body.get("tools").expect(
        "outgoing request after --continue must include a `tools` key \
             (empty Vec is dropped by skip_serializing_if, which caused \
             minimax-M3 to leak sentinel tokens into content)",
    );
    let arr = tools.as_array().expect("`tools` must be a JSON array");
    assert_eq!(arr.len(), expected_tools);
    for t in arr {
        assert_eq!(t.get("type").and_then(|v| v.as_str()), Some("function"));
        assert!(t
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(|n| n.as_str())
            .is_some());
    }

    std::fs::remove_dir_all(&home).ok();
    std::fs::remove_dir_all(&cwd).ok();
}

#[test]
fn build_request_includes_tool_messages() {
    let mut ctx = Context::default();
    ctx.push_user_text("do it");
    ctx.messages.push(ContextMessage::Tool {
        tool_call_id: "call_1".into(),
        content: "ok".into(),
        is_error: false,
        images: Vec::new(),
    });
    let req = build_request(&ctx, "m", false);
    assert_eq!(req.messages.len(), 2);
    assert_eq!(req.messages[1].role, "tool");
    assert_eq!(req.messages[1].tool_call_id.as_deref(), Some("call_1"));
}

#[test]
fn wire_chunk_parses_content_delta() {
    let json =
        r#"{"id":"x","choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":null}]}"#;
    let chunk: WireChunk = serde_json::from_str(json).unwrap();
    assert_eq!(chunk.id.as_deref(), Some("x"));
    assert_eq!(chunk.choices[0].delta.content.as_deref(), Some("hello"));
}

#[test]
fn wire_chunk_parses_tool_call_delta() {
    let json = r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"bash","arguments":"{\"comma"}}]}}]}"#;
    let chunk: WireChunk = serde_json::from_str(json).unwrap();
    let tc = &chunk.choices[0].delta.tool_calls[0];
    assert_eq!(tc.id.as_deref(), Some("call_1"));
    assert_eq!(tc.function.as_ref().unwrap().name.as_deref(), Some("bash"));
    assert_eq!(
        tc.function.as_ref().unwrap().arguments.as_deref(),
        Some("{\"comma")
    );
}

/// Regression: Xiaomi MiMo's OpenAI-compat endpoint sends an
/// explicit `"tool_calls": null` (and `"content": null`) on chunks
/// that carry only reasoning text. That used to kill the stream with
/// `JSON parse error: invalid type: null, expected a sequence`.
#[test]
fn wire_chunk_tolerates_explicit_null_tool_calls() {
    let json = r#"{"id":"x","choices":[{"delta":{"content":null,"role":null,"tool_calls":null,"reasoning_content":"Hmm"},"finish_reason":null,"index":0}]}"#;
    let chunk: WireChunk = serde_json::from_str(json).unwrap();
    let delta = &chunk.choices[0].delta;
    assert!(delta.tool_calls.is_empty());
    assert_eq!(delta.content, None);
    assert_eq!(delta.reasoning_content.as_deref(), Some("Hmm"));

    // An absent field must still work (the `default` path).
    let chunk: WireChunk =
        serde_json::from_str(r#"{"choices":[{"delta":{"content":"hi"},"index":0}]}"#).unwrap();
    assert!(chunk.choices[0].delta.tool_calls.is_empty());
}

/// Regression: a gateway that streams the tool name only in the
/// first delta, then keeps sending `function.arguments` chunks
/// (some also carrying `function: { name: "" }` as a continuation
/// marker), must not have its final name clobbered to "" and end
/// up as `"unknown tool: "` at the router. Repro of the
/// minimax-M3 empty-tool-name retry loop observed in the wild.
#[test]
fn pending_tool_call_preserves_name_across_deltas() {
    let mut p = PendingToolCall::default();

    // Chunk 1: id + name + start of args
    let d1: WireToolCall = serde_json::from_str(
        r#"{"index":0,"id":"call_1","function":{"name":"bash","arguments":"{\"co"}}"#,
    )
    .unwrap();
    p.apply_delta(&d1);

    // Chunk 2: continuation delta — name reappears as empty string
    // (this is what triggered the bug). Must NOT overwrite "bash".
    let d2: WireToolCall =
        serde_json::from_str(r#"{"index":0,"function":{"name":"","arguments":"mmand"}}"#).unwrap();
    p.apply_delta(&d2);

    // Chunk 3: more args, no name field at all
    let d3: WireToolCall =
        serde_json::from_str(r#"{"index":0,"function":{"arguments":"\":\"ls\"}"}}"#).unwrap();
    p.apply_delta(&d3);

    assert_eq!(p.name.as_deref(), Some("bash"));
    assert_eq!(p.id.as_deref(), Some("call_1"));
    assert_eq!(p.args_buf, r#"{"command":"ls"}"#);
}

/// If the gateway never sends a non-empty name AT ALL (also
/// observed on minimax when args-only tool_calls arrive without a
/// leading name delta), the flush path must not emit an empty
/// name — replace it with "unknown" so the downstream error is
/// legible as `"unknown tool: unknown"` and downstream loop-cap
/// logic has a real name to fingerprint on.
#[tokio::test]
async fn flush_replaces_empty_name_with_unknown() {
    let mut pending: std::collections::HashMap<u32, PendingToolCall> = Default::default();
    pending.insert(
        0,
        PendingToolCall {
            id: Some("call_x".into()),
            name: Some(String::new()),
            args_buf: r#"{"command":"ls"}"#.into(),
        },
    );
    let mut emitted: std::collections::HashSet<String> = Default::default();
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(4);
    flush_pending_tool_calls(&mut pending, &mut emitted, &tx, 0).await;
    drop(tx);
    let ev = rx.recv().await.expect("expected a ToolCall event");
    match ev {
        AgentEvent::ToolCall { call, .. } => {
            assert_eq!(call.name, "unknown");
            assert_eq!(call.id, "call_x");
            assert_eq!(call.arguments, serde_json::json!({"command": "ls"}));
        }
        other => panic!("expected ToolCall, got {other:?}"),
    }
}

/// Regression: a gateway that put the tool NAME under index 0 and
/// the ARGUMENTS under index 1 used to flush as two calls — a `bash`
/// with empty args ("command must be a string") plus a nameless
/// "unknown" call carrying the real command. They must coalesce into
/// one well-formed `bash` call.
#[tokio::test]
async fn flush_coalesces_index_split_call() {
    let mut pending: std::collections::HashMap<u32, PendingToolCall> = Default::default();
    pending.insert(
        0,
        PendingToolCall {
            id: Some("call_1".into()),
            name: Some("bash".into()),
            args_buf: String::new(),
        },
    );
    pending.insert(
        1,
        PendingToolCall {
            id: None,
            name: None,
            args_buf: r#"{"command":"ls"}"#.into(),
        },
    );
    let mut emitted: std::collections::HashSet<String> = Default::default();
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(4);
    flush_pending_tool_calls(&mut pending, &mut emitted, &tx, 0).await;
    drop(tx);
    let ev = rx.recv().await.expect("expected a ToolCall event");
    match ev {
        AgentEvent::ToolCall { call, .. } => {
            assert_eq!(call.name, "bash");
            assert_eq!(call.id, "call_1");
            assert_eq!(call.arguments, serde_json::json!({"command": "ls"}));
        }
        other => panic!("expected ToolCall, got {other:?}"),
    }
    // Exactly one call — the orphan must not surface separately.
    assert!(rx.recv().await.is_none());
}

/// Two genuine parallel tool calls (both named) must NOT be merged
/// by the coalescing recovery, even if one legitimately has no args.
#[tokio::test]
async fn flush_does_not_merge_parallel_named_calls() {
    let mut pending: std::collections::HashMap<u32, PendingToolCall> = Default::default();
    pending.insert(
        0,
        PendingToolCall {
            id: Some("call_a".into()),
            name: Some("ls".into()),
            args_buf: String::new(),
        },
    );
    pending.insert(
        1,
        PendingToolCall {
            id: Some("call_b".into()),
            name: Some("bash".into()),
            args_buf: r#"{"command":"pwd"}"#.into(),
        },
    );
    let mut emitted: std::collections::HashSet<String> = Default::default();
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(4);
    flush_pending_tool_calls(&mut pending, &mut emitted, &tx, 0).await;
    drop(tx);
    let mut names = Vec::new();
    while let Some(AgentEvent::ToolCall { call, .. }) = rx.recv().await {
        names.push(call.name);
    }
    names.sort();
    assert_eq!(names, vec!["bash".to_string(), "ls".to_string()]);
}

#[test]
fn wire_chunk_parses_reasoning_content() {
    let json = r#"{"choices":[{"index":0,"delta":{"reasoning_content":"hmm"}}]}"#;
    let chunk: WireChunk = serde_json::from_str(json).unwrap();
    assert_eq!(
        chunk.choices[0].delta.reasoning_content.as_deref(),
        Some("hmm")
    );
}

/// The account's `vision` override wins over the model-name answer.
#[test]
fn account_vision_overrides_model_rule() {
    use crate::agent::context::{Context, ContextMessage};
    let ctx = Context {
        messages: vec![ContextMessage::Tool {
            tool_call_id: "t1".into(),
            content: "read x.png".into(),
            is_error: false,
            images: vec![crate::tool::ImageAttachment {
                media_type: "image/png".into(),
                data_base64: "aGVsbG8=".into(),
            }],
        }],
        ..Default::default()
    };
    for (model, vision, sent) in [
        ("acme-mystery-model-1", None, false),
        ("acme-mystery-model-1", Some(true), true),
        ("claude-opus-4-5", None, true),
        ("claude-opus-4-5", Some(false), false),
    ] {
        let body = OpenAiProvider::new("http://x", "k", model)
            .with_vision(vision)
            .wire_body(&ctx)
            .to_string();
        assert_eq!(
            body.contains("aGVsbG8="),
            sent,
            "{model} {vision:?}: {body}"
        );
        assert_eq!(
            body.contains("does not support vision"),
            !sent,
            "{model} {vision:?}: {body}"
        );
    }
}
