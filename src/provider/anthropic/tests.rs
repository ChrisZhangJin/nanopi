use super::*;
use crate::agent::context::ToolSpec;
use crate::agent::loop_::Provider as _;
use serde_json::json;

fn cache_ctx() -> Context {
    let mut ctx = Context::default();
    ctx.system = Some("sys".into());
    ctx.push_user_text("hi");
    ctx.messages
        .push(crate::agent::context::ContextMessage::Assistant {
            content: vec![crate::agent::context::AssistantBlock::ToolCall {
                call: crate::agent::context::ToolCallBlock {
                    id: "c1".into(),
                    name: "bash".into(),
                    arguments: json!({"command": "ls"}),
                },
            }],
        });
    ctx.push_tool_result("c1", "out", false);
    ctx.push_tool_result("c2", "more", false);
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
    let p = AnthropicProvider::new("http://x", "k", model).with_prompt_cache(account);
    serde_json::to_string(&p.request_body(ctx)).unwrap()
}

/// Claude gets exactly three breakpoints: last tool, system block,
/// and the last block of the last message (a `tool_result` here).
#[test]
fn claude_request_carries_three_cache_breakpoints() {
    for model in [
        "claude-sonnet-4-5",
        "anthropic/claude-sonnet-4-5",
        "office/anthropic/claude-sonnet-4-5",
    ] {
        let body = wire(&cache_ctx(), model, None);
        assert_eq!(body.matches("cache_control").count(), 3, "{model}: {body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        let marker = json!({"type": "ephemeral"});
        assert_eq!(
            v["system"],
            json!([{"type": "text", "text": "sys", "cache_control": marker}])
        );
        assert_eq!(v["tools"][1]["cache_control"], marker);
        let last = v["messages"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(last["content"][1]["tool_use_id"], "c2");
        assert_eq!(last["content"][1]["cache_control"], marker);
        assert!(last["content"][0].get("cache_control").is_none());
    }
    // A plain-string last message becomes one marked text block.
    let mut ctx = Context::default();
    ctx.push_user_text("hi");
    let v = build_request(&ctx, "claude-sonnet-4-5", true);
    assert_eq!(
        v["messages"][0]["content"],
        json!([{"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}])
    );
    assert_eq!(
        serde_json::to_string(&v)
            .unwrap()
            .matches("cache_control")
            .count(),
        1
    );
}

/// Without breakpoints the body is exactly the pre-cache format.
#[test]
fn non_claude_request_is_unchanged() {
    const BEFORE: &str = r#"{"max_tokens":4096,"messages":[{"content":"hi","role":"user"},{"content":[{"id":"c1","input":{"command":"ls"},"name":"bash","type":"tool_use"}],"role":"assistant"},{"content":[{"content":"out","is_error":false,"tool_use_id":"c1","type":"tool_result"},{"content":"more","is_error":false,"tool_use_id":"c2","type":"tool_result"}],"role":"user"}],"model":"MiniMax-M2.7","stream":true,"system":"sys","tools":[{"description":"d","input_schema":{"type":"object"},"name":"bash"},{"description":"d","input_schema":{"type":"object"},"name":"read"}]}"#;
    for model in ["MiniMax-M2.7", "office/glm-5"] {
        let body = wire(&cache_ctx(), model, None);
        assert_eq!(body.matches("cache_control").count(), 0, "{model}");
        assert_eq!(body, BEFORE.replace("MiniMax-M2.7", model));
    }
}

/// The account override wins over the model rule both ways.
#[test]
fn account_prompt_cache_overrides_model_rule() {
    let off = wire(&cache_ctx(), "claude-sonnet-4-5", Some(false));
    assert_eq!(off.matches("cache_control").count(), 0);
    let v: Value = serde_json::from_str(&off).unwrap();
    assert_eq!(v["system"], "sys");
    let plain = build_request(&cache_ctx(), "claude-sonnet-4-5", false);
    assert_eq!(off, serde_json::to_string(&plain).unwrap());
    assert_eq!(
        wire(&cache_ctx(), "MiniMax-M2.7", Some(true))
            .matches("cache_control")
            .count(),
        3
    );
}

/// Array content: the mark sits on the last block only.
#[test]
fn array_last_message_marks_last_block() {
    let mut ctx = Context::default();
    ctx.push_tool_result_with_images(
        "c1",
        "img",
        false,
        vec![crate::tool::ImageAttachment {
            media_type: "image/png".into(),
            data_base64: "AAAA".into(),
        }],
    );
    let v = build_request(&ctx, "claude-sonnet-4-5", true);
    assert_eq!(
        serde_json::to_string(&v)
            .unwrap()
            .matches("cache_control")
            .count(),
        1
    );
    let block = &v["messages"][0]["content"][0];
    assert_eq!(block["type"], "tool_result");
    assert_eq!(block["cache_control"], json!({"type": "ephemeral"}));
    assert!(block["content"][0].get("cache_control").is_none());
}

fn tmp() -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-anthropic-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn new_provider_has_id_anthropic() {
    let p = AnthropicProvider::new("http://x", "k", "claude-3");
    assert_eq!(p.id(), "anthropic");
}

/// Regression: a corporate LiteLLM-style gateway returned HTTP 200
/// with an SSE `event: error` payload
///   {"error":"Claude API error","status":401,"details":"..."}
/// The Anthropic parser silently skipped it (schema didn't match
/// Anthropic's own `{"type":"error","error":{"message":"..."}}`),
/// so the stream ended with no content and no Done — the user saw
/// nothing printed at all. Fix: `extract_gateway_error` catches
/// this shape and turns it into a real error the caller propagates.
#[test]
fn extract_gateway_error_recognizes_litellm_shape() {
    let v: Value =
        serde_json::from_str(r#"{"error":"Claude API error","status":401,"details":"nope"}"#)
            .unwrap();
    let msg = extract_gateway_error(&v).expect("should extract");
    assert!(msg.contains("Claude API error"));
    assert!(msg.contains("401"));
    assert!(msg.contains("nope"));
}

/// Same gateway shape but `details` is a JSON-encoded string
/// carrying the real Anthropic error underneath (the actual case
/// observed on 10.0.3.248 during smoke-testing). The extractor
/// should peel one layer of JSON and surface the underlying
/// message so the user sees "OAuth access token has expired"
/// instead of a raw JSON blob.
#[test]
fn extract_gateway_error_unwraps_nested_details() {
    let v: Value = serde_json::from_str(r#"{
            "error":"Claude API error",
            "status":401,
            "details":"{\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"OAuth access token has expired.\"},\"request_id\":null}"
        }"#).unwrap();
    let msg = extract_gateway_error(&v).expect("should extract");
    assert!(
        msg.contains("OAuth access token has expired"),
        "expected inner Anthropic message to be surfaced: {msg}"
    );
}

/// Anthropic's own error shape must still work — this is the
/// non-gateway happy path where the object under `error` has a
/// `message`. Extractor should just pass it through.
#[test]
fn extract_gateway_error_handles_anthropic_native_shape() {
    let v: Value =
        serde_json::from_str(r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#)
            .unwrap();
    assert_eq!(extract_gateway_error(&v).as_deref(), Some("slow down"));
}

/// Non-error events (heartbeats, unknown types) must not trip a
/// false positive — otherwise every unknown SSE event turns into
/// a spurious error.
#[test]
fn extract_gateway_error_ignores_non_error_events() {
    let v: Value = serde_json::from_str(r#"{"type":"ping","time":123}"#).unwrap();
    assert_eq!(extract_gateway_error(&v), None);
    let v: Value = serde_json::from_str(r#"{}"#).unwrap();
    assert_eq!(extract_gateway_error(&v), None);
}

#[test]
fn build_request_serializes_system_messages_and_tools() {
    let mut ctx = Context::default();
    ctx.system = Some("be helpful".into());
    ctx.push_user_text("hi");
    ctx.tools.push(ToolSpec {
        name: "bash".into(),
        description: "shell".into(),
        parameters: json!({"type":"object"}),
    });
    let v = build_request(&ctx, "claude-3", false);
    assert_eq!(v["model"], "claude-3");
    assert_eq!(v["system"], "be helpful");
    assert_eq!(v["stream"], true);
    assert!(v["messages"].as_array().unwrap().len() == 1);
    assert_eq!(v["tools"][0]["name"], "bash");
}

#[test]
fn xiaomi_flash_wire_cap_survives_thinking_override() {
    use crate::agent::thinking::ThinkingLevel;

    let base = "https://token-plan-cn.xiaomimimo.com/anthropic";
    let model = "mimo-v2.6-flash";
    let vendor = crate::vendor::pick_vendor(None, Some(base), model);
    assert_eq!(
        vendor.transport_for(base),
        crate::provider::ApiKind::Anthropic
    );
    let provider = AnthropicProvider::new(base, "unused", model).with_vendor(vendor);
    let mut ctx = Context::default();
    ctx.push_user_text("hi");

    let body = provider.request_body(&ctx);
    assert_eq!(body["max_tokens"], 32_768);
    assert!(body.get("reasoning_effort").is_none());
    assert!(body.get("thinking").is_none());

    ctx.thinking = Some(ThinkingLevel::High);
    let body = provider.request_body(&ctx);
    assert_eq!(body["max_tokens"], 32_768);
    assert_eq!(body["reasoning_effort"], "high");
    assert!(body.get("thinking").is_none());
}

#[test]
fn anthropic_wire_caps_keep_other_vendors_and_models_unchanged() {
    use crate::agent::thinking::ThinkingLevel;
    use crate::vendor::{AnthropicVendor, MinimaxVendor, XiaomiVendor};

    let mut ctx = Context::default();
    let anthropic = |model| {
        AnthropicProvider::new("http://x", "unused", model).with_vendor(Box::new(AnthropicVendor))
    };
    let claude_budget = anthropic("claude-opus-4-5");
    let claude_adaptive = anthropic("claude-opus-4-7");
    let other_mimo = AnthropicProvider::new("http://x", "unused", "mimo-v2.5-pro")
        .with_vendor(Box::new(XiaomiVendor));
    let no_vendor = AnthropicProvider::new("http://x", "unused", "mimo-v2.6-flash");
    assert_eq!(claude_budget.request_body(&ctx)["max_tokens"], 4096);
    assert_eq!(claude_adaptive.request_body(&ctx)["max_tokens"], 64_000);
    assert_eq!(other_mimo.request_body(&ctx)["max_tokens"], 4096);
    assert_eq!(no_vendor.request_body(&ctx)["max_tokens"], 4096);

    ctx.thinking = Some(ThinkingLevel::Medium);
    let body = claude_budget.request_body(&ctx);
    assert_eq!(body["thinking"]["budget_tokens"], 8192);
    assert_eq!(body["max_tokens"], 8192 + 4096);
    let body = claude_adaptive.request_body(&ctx);
    assert_eq!(body["thinking"]["type"], "adaptive");
    assert_eq!(body["max_tokens"], 64_000);
    assert_eq!(other_mimo.request_body(&ctx)["max_tokens"], 4096);

    let minimax = AnthropicProvider::new("http://x", "unused", "MiniMax-M2.7")
        .with_vendor(Box::new(MinimaxVendor));
    let body = minimax.request_body(&ctx);
    assert_eq!(body["thinking"]["budget_tokens"], 8192);
    assert_eq!(body["max_tokens"], 4096);
}

#[test]
fn minimax_m3_wire_uses_model_specific_adaptive_controls_and_cap() {
    use crate::agent::thinking::ThinkingLevel;

    let base = "https://api.minimaxi.com/anthropic";
    let m3 = "MiniMax-M3";
    let flash = "minimax-m3.1-flash";
    for model in [m3, flash] {
        let vendor = crate::vendor::pick_vendor(None, Some(base), model);
        assert_eq!(
            vendor.transport_for(base),
            crate::provider::ApiKind::Anthropic
        );
        let provider = AnthropicProvider::new(base, "unused", model).with_vendor(vendor);
        let mut ctx = Context::default();
        let body = provider.request_body(&ctx);
        assert_eq!(body["max_tokens"], 32_768);
        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());

        for (level, effort) in [
            (ThinkingLevel::Medium, "medium"),
            (ThinkingLevel::Xhigh, "xhigh"),
        ] {
            ctx.thinking = Some(level);
            let body = provider.request_body(&ctx);
            assert_eq!(body["max_tokens"], 32_768);
            assert_eq!(body["thinking"], json!({"type": "adaptive"}));
            if model == flash {
                assert_eq!(body["output_config"], json!({"effort": effort}));
            } else {
                assert!(body.get("output_config").is_none());
            }
        }
    }
}

#[test]
fn wire_message_start_extracts_message_id() {
    let json = r#"{"type":"message_start","message":{"id":"msg_abc","model":"claude-3"}}"#;
    let ev: WireEvent = serde_json::from_str(json).unwrap();
    assert_eq!(ev.kind, "message_start");
    assert_eq!(ev.message.unwrap().id.unwrap(), "msg_abc");
}

#[test]
fn wire_text_delta_extracted() {
    let json =
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}"#;
    let ev: WireEvent = serde_json::from_str(json).unwrap();
    let delta = ev.delta.unwrap();
    assert_eq!(delta.kind.as_deref(), Some("text_delta"));
    assert_eq!(delta.text.as_deref(), Some("hello"));
}

#[test]
fn wire_input_json_delta_accumulates() {
    let json = r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"command\":"}}"#;
    let ev: WireEvent = serde_json::from_str(json).unwrap();
    let delta = ev.delta.unwrap();
    assert_eq!(delta.kind.as_deref(), Some("input_json_delta"));
    assert!(delta.partial_json.unwrap().contains("command"));
}

#[test]
fn build_request_omits_thinking_block_when_off() {
    let ctx = Context::default();
    let v = build_request(&ctx, "claude-opus-4-7", false);
    assert!(v.get("thinking").is_none());
}

#[test]
fn build_request_includes_thinking_when_set_and_model_supports() {
    let mut ctx = Context::default();
    ctx.thinking = Some(crate::agent::thinking::ThinkingLevel::Medium);
    // An older model: a token budget.
    let v = build_request(&ctx, "claude-opus-4-5", false);
    let t = v.get("thinking").expect("thinking block should be present");
    assert_eq!(t["type"], "enabled");
    assert_eq!(t["budget_tokens"], 8192); // medium
                                          // max_tokens must exceed the budget or Anthropic will reject.
    assert!(v["max_tokens"].as_u64().unwrap() > 8192);
    // A current one: adaptive thinking + effort, never budget_tokens.
    let v = build_request(&ctx, "claude-opus-5-5", false);
    assert_eq!(v["thinking"], serde_json::json!({"type": "adaptive"}));
    assert_eq!(v["output_config"]["effort"], "medium");
    assert_eq!(v["max_tokens"], crate::agent::thinking::ADAPTIVE_MAX_TOKENS);
}

/// No level set: nothing about thinking is sent, but an adaptive
/// model still gets room to think and answer.
#[test]
fn effort_model_without_a_level_gets_room_but_no_thinking_fields() {
    let ctx = Context::default();
    let v = build_request(&ctx, "claude-opus-5-5", false);
    assert!(v.get("thinking").is_none());
    assert!(v.get("output_config").is_none());
    assert_eq!(v["max_tokens"], crate::agent::thinking::ADAPTIVE_MAX_TOKENS);
    let v = build_request(&ctx, "claude-opus-4-5", false);
    assert_eq!(v["max_tokens"], 4096, "older models unchanged");
}

#[test]
fn build_request_skips_thinking_for_unsupported_model() {
    let mut ctx = Context::default();
    ctx.thinking = Some(crate::agent::thinking::ThinkingLevel::High);
    let v = build_request(&ctx, "claude-haiku-4-5", false);
    // Haiku doesn't support extended thinking → block must not be sent.
    assert!(v.get("thinking").is_none());
}

#[test]
fn tool_result_with_images_on_vision_model_emits_content_array() {
    let mut ctx = Context::default();
    ctx.push_tool_result_with_images(
        "call_1",
        "Read image file [image/png]",
        false,
        vec![crate::tool::ImageAttachment {
            media_type: "image/png".into(),
            data_base64: "AAAA".into(),
        }],
    );
    let v = build_request(&ctx, "claude-opus-4-7", false);
    let msgs = v["messages"].as_array().unwrap();
    let tr = msgs
        .iter()
        .flat_map(|m| m["content"].as_array())
        .flatten()
        .find(|b| b["type"] == "tool_result")
        .expect("tool_result block present");
    let inner = tr["content"]
        .as_array()
        .expect("content array on multimodal");
    assert_eq!(inner[0]["type"], "text");
    assert_eq!(inner[0]["text"], "Read image file [image/png]");
    assert_eq!(inner[1]["type"], "image");
    assert_eq!(inner[1]["source"]["type"], "base64");
    assert_eq!(inner[1]["source"]["media_type"], "image/png");
    assert_eq!(inner[1]["source"]["data"], "AAAA");
}

#[test]
fn tool_result_with_images_on_text_model_downgrades_to_placeholder() {
    let mut ctx = Context::default();
    ctx.push_tool_result_with_images(
        "call_1",
        "Read image file [image/png]",
        false,
        vec![crate::tool::ImageAttachment {
            media_type: "image/png".into(),
            data_base64: "AAAA".into(),
        }],
    );
    // Made-up id nobody supports — supports_vision returns false.
    let v = build_request(&ctx, "some-text-only-model-2100", false);
    let msgs = v["messages"].as_array().unwrap();
    let tr = msgs
        .iter()
        .flat_map(|m| m["content"].as_array())
        .flatten()
        .find(|b| b["type"] == "tool_result")
        .unwrap();
    let text = tr["content"].as_str().expect("downgraded to string");
    assert!(text.contains("image omitted"), "got {text:?}");
    // Original text preserved for context.
    assert!(text.contains("image/png"), "got {text:?}");
}

#[test]
fn tool_result_without_images_still_emits_string_content() {
    let mut ctx = Context::default();
    ctx.push_tool_result("call_1", "ok", false);
    let v = build_request(&ctx, "claude-opus-4-7", false);
    let msgs = v["messages"].as_array().unwrap();
    let tr = msgs
        .iter()
        .flat_map(|m| m["content"].as_array())
        .flatten()
        .find(|b| b["type"] == "tool_result")
        .unwrap();
    // Compact string form — no unnecessary array wrapping.
    assert_eq!(tr["content"], "ok");
}

#[test]
fn tool_result_block_serializes_with_is_error() {
    let mut ctx = Context::default();
    ctx.push_tool_result("call_1", "ok", false);
    ctx.push_tool_result("call_2", "err", true);
    let v = build_request(&ctx, "claude-3", false);
    let msgs = v["messages"].as_array().unwrap();
    // Both tool results land in user messages with tool_result blocks.
    let tool_blocks: Vec<_> = msgs
        .iter()
        .filter(|m| m["role"] == "user")
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|b| b["type"] == "tool_result")
        .collect();
    assert_eq!(tool_blocks.len(), 2);
    assert_eq!(tool_blocks[0]["tool_use_id"], "call_1");
    assert_eq!(tool_blocks[0]["is_error"], false);
    assert_eq!(tool_blocks[1]["tool_use_id"], "call_2");
    assert_eq!(tool_blocks[1]["is_error"], true);
    let _ = std::fs::remove_dir_all(&tmp()); // silence unused warning
}

/// A parallel batch's results must arrive as ONE user message
/// holding one `tool_result` block per call.
///
/// The test above flattens content across every user message, so it
/// is satisfied by either shape and could not see this. Emitting a
/// user message per result made Anthropic merge the consecutive user
/// turns and then reject the merge —
/// "each tool_use must have a single result. Found multiple
/// `tool_result` blocks with id: ..." — so every batch of two or
/// more tools failed after the tools had already run. Assert the
/// message COUNT and the per-message block count, which is the part
/// that distinguishes the two shapes.
#[test]
fn a_parallel_batch_of_tool_results_rides_in_one_user_message() {
    let mut ctx = Context::default();
    ctx.push_tool_result("call_1", "first", false);
    ctx.push_tool_result("call_2", "second", false);
    let v = build_request(&ctx, "claude-3", false);
    let msgs = v["messages"].as_array().unwrap();

    let user_msgs: Vec<_> = msgs.iter().filter(|m| m["role"] == "user").collect();
    assert_eq!(
        user_msgs.len(),
        1,
        "two results answering one turn must not become two user messages: {msgs:?}"
    );
    let blocks = user_msgs[0]["content"].as_array().unwrap();
    assert_eq!(
        blocks.len(),
        2,
        "both results belong in one array: {blocks:?}"
    );
    assert_eq!(blocks[0]["tool_use_id"], "call_1");
    assert_eq!(blocks[1]["tool_use_id"], "call_2");
}

/// The coalescing must not glue a tool result onto an ordinary user
/// message. Only a run of tool results merges; a real user turn
/// stays its own message, or the model loses the turn boundary.
#[test]
fn a_tool_result_does_not_merge_into_a_plain_user_message() {
    let mut ctx = Context::default();
    ctx.push_user_text("hello");
    ctx.push_tool_result("call_1", "ok", false);
    let v = build_request(&ctx, "claude-3", false);
    let msgs = v["messages"].as_array().unwrap();
    assert_eq!(
        msgs.len(),
        2,
        "user text and tool result stay separate: {msgs:?}"
    );
    assert_eq!(msgs[0]["content"], "hello");
    assert_eq!(msgs[1]["content"][0]["type"], "tool_result");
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
        let body = AnthropicProvider::new("http://x", "k", model)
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
