use super::*;
use crate::agent::context::{AssistantBlock, ToolCallBlock};
use crate::event::{FinishReason, Usage};

fn user(text: &str) -> ContextMessage {
    ContextMessage::User {
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}
fn assistant(text: &str) -> ContextMessage {
    ContextMessage::Assistant {
        content: vec![AssistantBlock::Text { text: text.into() }],
    }
}
fn assistant_tool_call(id: &str, name: &str) -> ContextMessage {
    ContextMessage::Assistant {
        content: vec![AssistantBlock::ToolCall {
            call: ToolCallBlock {
                id: id.into(),
                name: name.into(),
                arguments: serde_json::json!({}),
            },
        }],
    }
}
fn tool_result(id: &str, content: &str) -> ContextMessage {
    ContextMessage::Tool {
        tool_call_id: id.into(),
        content: content.into(),
        is_error: false,
        images: Vec::new(),
    }
}

#[test]
fn should_auto_compact_fires_when_close_to_window() {
    // Claude Opus window ≈ 200_000 tokens. Estimated 190k tokens ≈
    // 760_000 chars. With 16k reserve, 190k + 16k = 206k > 200k → fire.
    assert!(should_auto_compact(760_000, Some(200_000)));
}

#[test]
fn should_auto_compact_holds_when_below_reserve() {
    // 150k tokens = 600k chars. 150k + 16k = 166k < 200k → hold.
    assert!(!should_auto_compact(600_000, Some(200_000)));
}

#[test]
fn should_auto_compact_falls_back_to_char_check_for_unknown_model() {
    assert!(!should_auto_compact(99_000, None));
    assert!(should_auto_compact(100_001, None));
}

/// Build a text message with a target token size (approx). One
/// token ≈ 4 chars.
fn user_of_tokens(t: usize) -> ContextMessage {
    user(&"x".repeat(t * CHARS_PER_TOKEN_ESTIMATE))
}
fn assistant_of_tokens(t: usize) -> ContextMessage {
    assistant(&"y".repeat(t * CHARS_PER_TOKEN_ESTIMATE))
}
fn tool_result_of_tokens(id: &str, t: usize) -> ContextMessage {
    tool_result(id, &"z".repeat(t * CHARS_PER_TOKEN_ESTIMATE))
}

#[test]
fn boundary_none_when_tail_alone_fits_budget() {
    // Two tiny messages, budget 100 tokens. Whole context fits in
    // the tail → nothing to compact.
    let msgs = vec![user("a"), assistant("b")];
    assert_eq!(find_compact_boundary(&msgs, 100), None);
}

#[test]
fn boundary_snaps_to_user_after_budget_crossed() {
    // 10 alternating u/a, each 30 tokens. Budget 100 tokens.
    // Walking back: a5(30) + u5(30) + a4(30) + u4(30) = 120 → crosses
    // at index 6 (u4). u4 is a valid cut point → cut at 6.
    let mut msgs = Vec::new();
    for _ in 0..5 {
        msgs.push(user_of_tokens(30));
        msgs.push(assistant_of_tokens(30));
    }
    let cut = find_compact_boundary(&msgs, 100).unwrap();
    assert!(matches!(&msgs[cut], ContextMessage::User { .. }));
    assert_eq!(cut, 6);
}

#[test]
fn boundary_snaps_forward_off_tool_result() {
    // Tool result MUST NOT be the first kept message. When the
    // budget crosses on a tool_result, snap forward to the next
    // valid cut point.
    //
    // Sequence (tokens):
    //   0: user "u1"           (30)
    //   1: assistant call t1   (10)
    //   2: tool_result t1      (30)  ← budget crosses HERE going back
    //   3: assistant "done"    (10)
    //   4: user "u2"           (30)
    //   5: assistant "bye"     (10)
    //
    // Budget 40 tokens. Walking back: bye(10)+u2(30)=40 → cross at
    // idx 4 (u2). u2 is a valid cut point → cut at 4.
    //
    // The stronger case: budget 60. Walking back:
    // bye(10)+u2(30)+done(10)+tr(30) = 80 → cross at idx 2 (tool
    // result). Must snap forward to next valid cut, which is idx 3
    // (assistant "done"). NEVER stay at 2.
    let msgs = vec![
        user_of_tokens(30),
        assistant_tool_call("t1", "bash"),
        tool_result_of_tokens("t1", 30),
        assistant_of_tokens(10),
        user_of_tokens(30),
        assistant_of_tokens(10),
    ];
    let cut = find_compact_boundary(&msgs, 60).unwrap();
    assert!(
        !matches!(&msgs[cut], ContextMessage::Tool { .. }),
        "cut must never land on a tool result"
    );
    assert_eq!(cut, 3, "should snap forward to assistant, not the tool");
}

/// Regression for the `/compact` "before == after" bug: when the
/// tail is dense with tool_call / tool_result pairs and no User
/// message appears near the end, the OLD algorithm returned None
/// and compaction silently no-op'd. The new algorithm cuts at the
/// nearest Assistant instead.
#[test]
fn boundary_can_cut_mid_tool_heavy_turn() {
    // One user turn kicked off, then many tool iterations with no
    // fresh user message. Total: 1 user + 20 (assistant_call +
    // tool_result) pairs = 41 messages.
    let mut msgs = vec![user_of_tokens(50)];
    for i in 0..20 {
        msgs.push(assistant_tool_call(&format!("t{i}"), "bash"));
        msgs.push(tool_result_of_tokens(&format!("t{i}"), 200));
    }
    // Tail budget 500 tokens ≈ 2-3 tool_results. No User exists in
    // the tail — the OLD boundary logic would return None. The NEW
    // logic must find an Assistant cut point.
    let cut = find_compact_boundary(&msgs, 500)
        .expect("tool-heavy tail should still admit a boundary — this is the /compact bug");
    assert!(cut > 0);
    assert!(cut < msgs.len());
    assert!(
        !matches!(&msgs[cut], ContextMessage::Tool { .. }),
        "cut must not start the kept segment on a tool_result"
    );
}

#[tokio::test]
async fn compact_replaces_with_summary_and_preserves_tail() {
    // Use a fake provider that always returns "SUMMARY".
    struct Fake;
    #[async_trait::async_trait]
    impl Provider for Fake {
        fn id(&self) -> &'static str {
            "fake"
        }
        async fn stream_turn(
            &self,
            _ctx: &Context,
            tx: mpsc::Sender<AgentEvent>,
        ) -> Result<Usage, String> {
            let _ = tx
                .send(AgentEvent::TextDelta {
                    content_index: 0,
                    text: "SUMMARY".into(),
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
    // Each message ~10k tokens (40k chars) so a handful of them
    // easily exceeds the 20k-token tail budget.
    let big = "x".repeat(10_000 * CHARS_PER_TOKEN_ESTIMATE);
    let mut ctx = Context::default();
    for i in 1..=10 {
        ctx.push_user_text(format!("u{i}-{big}"));
        ctx.push_assistant_text(format!("a{i}-{big}"));
    }
    // 20 messages, ~200k tokens total. Boundary should snap
    // somewhere past the head; tail should keep the newest ~20k
    // tokens (roughly the last 2-3 messages).
    let res = compact(&mut ctx, &Fake).await;
    let res = res.expect("compaction should occur");
    assert!(res.used_llm);
    assert!(
        res.usage.is_some(),
        "used_llm=true should carry the summarization call's billed usage"
    );
    assert_eq!(res.summary, "SUMMARY");
    // First message is the summary user.
    match &ctx.messages[0] {
        ContextMessage::User { content } => match &content[0] {
            ContentBlock::Text { text } => {
                assert!(text.contains("[Prior conversation summary]"));
                assert!(text.contains("SUMMARY"));
            }
            _ => panic!("expected text"),
        },
        _ => panic!("expected summary user message"),
    }
    // Total messages: 1 (summary) + kept tail. Must be < 20.
    assert!(ctx.messages.len() < 20);
    // And the tail must include the very last assistant message.
    match ctx.messages.last().unwrap() {
        ContextMessage::Assistant { content } => match &content[0] {
            AssistantBlock::Text { text } => assert!(text.starts_with("a10-")),
            _ => panic!("expected assistant text"),
        },
        _ => panic!("expected assistant"),
    }
}

#[tokio::test]
async fn compact_falls_back_to_placeholder_on_provider_error() {
    struct Broken;
    #[async_trait::async_trait]
    impl Provider for Broken {
        fn id(&self) -> &'static str {
            "broken"
        }
        async fn stream_turn(
            &self,
            _ctx: &Context,
            _tx: mpsc::Sender<AgentEvent>,
        ) -> Result<Usage, String> {
            Err("network down".into())
        }
    }
    let big = "x".repeat(10_000 * CHARS_PER_TOKEN_ESTIMATE);
    let mut ctx = Context::default();
    for i in 1..=10 {
        ctx.push_user_text(format!("u{i}-{big}"));
        ctx.push_assistant_text(format!("a{i}-{big}"));
    }
    let res = compact(&mut ctx, &Broken)
        .await
        .expect("compaction should still occur with fallback");
    assert!(!res.used_llm);
    assert!(
        res.usage.is_none(),
        "placeholder fallback made no LLM call, so there's nothing to bill"
    );
    assert!(res.summary.contains("earlier messages truncated"));
}

struct Fixed(Option<&'static str>);
#[async_trait::async_trait]
impl Provider for Fixed {
    fn id(&self) -> &'static str {
        "fixed"
    }
    async fn stream_turn(
        &self,
        _ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        match self.0 {
            None => Err("network down".into()),
            Some(t) => {
                let _ = tx
                    .send(AgentEvent::TextDelta {
                        content_index: 0,
                        text: t.into(),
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
    }
}

fn long_ctx() -> Context {
    let big = "x".repeat(10_000 * CHARS_PER_TOKEN_ESTIMATE);
    let mut ctx = Context::default();
    for i in 1..=10 {
        ctx.push_user_text(format!("u{i}-{big}"));
        ctx.push_assistant_text(format!("a{i}-{big}"));
    }
    ctx
}

fn first_text(ctx: &Context) -> String {
    match &ctx.messages[0] {
        ContextMessage::User { content } => match &content[0] {
            ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        },
        _ => panic!("expected summary user"),
    }
}

fn pin_text() -> String {
    format!(
        "{}\n\n## Plan\n\n1. alpha step\n2. beta step\nCall `step_done` immediately.\n",
        crate::agent::brief::PINNED_HEADER
    )
}

#[tokio::test]
async fn pinned_plan_survives_failed_summary() {
    let mut ctx = long_ctx();
    let res = compact_with_pin(&mut ctx, &Fixed(None), Some(&pin_text()))
        .await
        .unwrap();
    assert!(!res.used_llm);
    let head = first_text(&ctx);
    assert!(head.contains("earlier messages truncated"));
    assert!(head.contains("1. alpha step") && head.contains("Call `step_done` immediately"));
    // The session entry replays the same text.
    assert!(res.summary.contains("2. beta step"));
}

#[tokio::test]
async fn pin_is_not_duplicated_or_resummarised_on_second_pass() {
    let mut ctx = long_ctx();
    compact_with_pin(&mut ctx, &Fixed(Some("SUMMARY")), Some(&pin_text()))
        .await
        .unwrap();
    assert_eq!(first_text(&ctx).matches("1. alpha step").count(), 1);
    assert_eq!(
        extract_prior_summary(&ctx.messages).as_deref(),
        Some("SUMMARY")
    );
    let big = "y".repeat(10_000 * CHARS_PER_TOKEN_ESTIMATE);
    for i in 11..=20 {
        ctx.push_user_text(format!("u{i}-{big}"));
        ctx.push_assistant_text(format!("a{i}-{big}"));
    }
    compact_with_pin(&mut ctx, &Fixed(None), Some(&pin_text()))
        .await
        .unwrap();
    assert_eq!(first_text(&ctx).matches("1. alpha step").count(), 1);
}

#[tokio::test]
async fn no_pin_leaves_summary_untouched() {
    let mut ctx = long_ctx();
    let res = compact_with_pin(&mut ctx, &Fixed(Some("SUMMARY")), None)
        .await
        .unwrap();
    assert_eq!(res.summary, "SUMMARY");
}
