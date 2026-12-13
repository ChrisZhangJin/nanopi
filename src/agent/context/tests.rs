use super::*;

#[test]
fn push_user_text_creates_correct_message() {
    let mut ctx = Context::default();
    ctx.push_user_text("hello");
    assert_eq!(ctx.messages.len(), 1);
    match &ctx.messages[0] {
        ContextMessage::User { content } => {
            assert_eq!(content.len(), 1);
            match &content[0] {
                ContentBlock::Text { text } => assert_eq!(text, "hello"),
                _ => panic!("expected text"),
            }
        }
        _ => panic!("expected user message"),
    }
}

#[test]
fn has_assistant_tool_call_id_finds_prior_use() {
    let mut ctx = Context::default();
    ctx.messages.push(ContextMessage::Assistant {
        content: vec![AssistantBlock::ToolCall {
            call: ToolCallBlock {
                id: "X".into(),
                name: "bash".into(),
                arguments: serde_json::json!({}),
            },
        }],
    });
    assert!(ctx.has_assistant_tool_call_id("X"));
    assert!(!ctx.has_assistant_tool_call_id("Y"));
}

#[test]
fn serialize_roundtrips() {
    let mut ctx = Context::default();
    ctx.system = Some("You are helpful.".into());
    ctx.push_user_text("hi");
    ctx.push_assistant_text("hello!");
    ctx.push_tool_result("call_1", "ok", false);

    let s = serde_json::to_string(&ctx).unwrap();
    let back: Context = serde_json::from_str(&s).unwrap();
    assert_eq!(back.system.as_deref(), Some("You are helpful."));
    assert_eq!(back.messages.len(), 3);
}

#[test]
fn estimate_chars_sums_all_content() {
    let mut ctx = Context::default();
    ctx.system = Some("hi".into()); // 2
    ctx.push_user_text("hello"); // 5
    ctx.push_assistant_text("world"); // 5
    ctx.push_tool_result("id", "output", false); // 6
    assert_eq!(ctx.estimate_chars(), 2 + 5 + 5 + 6);
}

#[test]
fn flatten_range_labels_roles() {
    let mut ctx = Context::default();
    ctx.push_user_text("hi");
    ctx.push_assistant_text("hello");
    ctx.push_tool_result("id", "output", false);
    let s = ctx.flatten_range(0, 3);
    assert!(s.contains("USER: hi"));
    assert!(s.contains("ASSISTANT: hello"));
    assert!(s.contains("TOOL: output"));
}

#[test]
fn tool_spec_serializes_with_parameters() {
    let spec = ToolSpec {
        name: "bash".into(),
        description: "Run a shell command".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "command": {"type": "string"}
            },
            "required": ["command"]
        }),
    };
    let s = serde_json::to_string(&spec).unwrap();
    assert!(s.contains("\"name\":\"bash\""));
    assert!(s.contains("\"parameters\""));
}
