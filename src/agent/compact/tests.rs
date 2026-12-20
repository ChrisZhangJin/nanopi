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
    let cut = find_compact_boundary(&ctx.messages, KEEP_RECENT_TOKENS).unwrap();
    let tail = serde_json::to_vec(&ctx.messages[cut..]).unwrap();
    let res = compact_with_pin(&mut ctx, &Fake, None).await;
    let res = res.expect("compaction should occur");
    assert!(res.used_llm);
    assert!(
        res.usage.is_some(),
        "used_llm=true should carry the summarization call's billed usage"
    );
    assert_eq!(res.summary, "SUMMARY");
    assert_eq!(res.replaced_count, cut);
    assert_eq!(serde_json::to_vec(&ctx.messages[1..]).unwrap(), tail);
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
async fn compact_leaves_context_unchanged_on_provider_error_after_partial_text() {
    struct Broken;
    #[async_trait::async_trait]
    impl Provider for Broken {
        fn id(&self) -> &'static str {
            "broken"
        }
        async fn stream_turn(
            &self,
            _ctx: &Context,
            tx: mpsc::Sender<AgentEvent>,
        ) -> Result<Usage, String> {
            tx.send(AgentEvent::TextDelta {
                content_index: 0,
                text: "partial summary".into(),
            })
            .await
            .unwrap();
            Err("network down".into())
        }
    }
    let mut ctx = tool_heavy_ctx();
    let before = serde_json::to_vec(&ctx).unwrap();
    assert!(compact_with_pin(&mut ctx, &Broken, Some(&pin_text()))
        .await
        .is_none());
    assert_eq!(serde_json::to_vec(&ctx).unwrap(), before);
}

struct Fixed(Option<&'static str>);
#[async_trait::async_trait]
impl Provider for Fixed {
    fn id(&self) -> &'static str {
        // Provider wrappers may forward this id without being the adapter.
        "openai"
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

fn tool_heavy_ctx() -> Context {
    Context {
        system: Some("System prompt".into()),
        messages: vec![
            user_of_tokens(12_000),
            assistant_tool_call("older", "read"),
            tool_result_of_tokens("older", 12_000),
            assistant_tool_call("kept", "read"),
            tool_result_of_tokens("kept", 12_000),
            assistant_of_tokens(1_000),
        ],
        tools: vec![crate::agent::context::ToolSpec {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({"type": "object"}),
        }],
        thinking: Some(crate::agent::thinking::ThinkingLevel::Low),
    }
}

#[tokio::test]
async fn compact_keeps_tool_call_and_result_at_legal_boundary() {
    let mut ctx = tool_heavy_ctx();
    let cut = find_compact_boundary(&ctx.messages, KEEP_RECENT_TOKENS).unwrap();
    // The budget crosses on the older result: keep the next call and
    // its result together, as well as every subsequent message.
    assert_eq!(cut, 3);
    let mut expected = ctx.clone();
    expected.messages = vec![user(&format!("{PRIOR_SUMMARY_PREFIX}SUMMARY"))];
    expected.messages.extend_from_slice(&ctx.messages[cut..]);
    let res = compact_with_pin(&mut ctx, &Fixed(Some("SUMMARY")), None)
        .await
        .unwrap();
    assert_eq!(res.replaced_count, cut);
    assert!(!res.same_prefix_path);
    assert_eq!(
        serde_json::to_vec(&ctx).unwrap(),
        serde_json::to_vec(&expected).unwrap()
    );
}

struct PrefixFake {
    append: Result<Option<&'static str>, &'static str>,
    fallback: Option<&'static str>,
    calls: std::sync::Mutex<Vec<&'static str>>,
}

#[async_trait::async_trait]
impl Provider for PrefixFake {
    fn id(&self) -> &'static str {
        "prefix-fake"
    }
    async fn stream_prefix_append(
        &self,
        _base: &Context,
        instruction: &str,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Option<Usage>, String> {
        assert!(instruction.contains("entire conversation above"));
        self.calls.lock().unwrap().push("append");
        let Some(text) = self.append.map_err(str::to_string)? else {
            return Ok(None);
        };
        tx.send(AgentEvent::TextDelta {
            content_index: 0,
            text: text.into(),
        })
        .await
        .unwrap();
        tx.send(AgentEvent::Done {
            finish_reason: FinishReason::Stop,
            usage: Usage::default(),
        })
        .await
        .unwrap();
        Ok(Some(Usage::default()))
    }
    async fn stream_turn(
        &self,
        ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        self.calls.lock().unwrap().push("fallback");
        Fixed(self.fallback).stream_turn(ctx, tx).await
    }
}

fn prefix_fake(append: Result<Option<&'static str>, &'static str>) -> PrefixFake {
    PrefixFake {
        append,
        fallback: Some("FALLBACK"),
        calls: Default::default(),
    }
}

#[tokio::test]
async fn compact_uses_checked_append_summary_and_keeps_tail() {
    let mut ctx = tool_heavy_ctx();
    let cut = find_compact_boundary(&ctx.messages, KEEP_RECENT_TOKENS).unwrap();
    let tail = serde_json::to_vec(&ctx.messages[cut..]).unwrap();
    let p = prefix_fake(Ok(Some("APPENDED")));
    let res = compact_with_pin(&mut ctx, &p, None).await.unwrap();
    assert!(res.same_prefix_path);
    assert_eq!(res.summary, "APPENDED");
    assert_eq!(serde_json::to_vec(&ctx.messages[1..]).unwrap(), tail);
    assert_eq!(*p.calls.lock().unwrap(), ["append"]);
}

#[tokio::test]
async fn compact_falls_back_only_when_append_is_declined() {
    let mut ctx = tool_heavy_ctx();
    let p = prefix_fake(Ok(None));
    let res = compact_with_pin(&mut ctx, &p, None).await.unwrap();
    assert!(!res.same_prefix_path);
    assert_eq!(res.summary, "FALLBACK");
    assert_eq!(*p.calls.lock().unwrap(), ["append", "fallback"]);
}

#[tokio::test]
async fn failed_append_is_not_retried_or_replaced() {
    for append in [Err("sent and failed"), Ok(Some(" \n"))] {
        let mut ctx = tool_heavy_ctx();
        let before = serde_json::to_vec(&ctx).unwrap();
        let p = prefix_fake(append);
        assert!(compact_with_pin(&mut ctx, &p, None).await.is_none());
        assert_eq!(serde_json::to_vec(&ctx).unwrap(), before);
        assert_eq!(*p.calls.lock().unwrap(), ["append"]);
    }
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
async fn compact_leaves_context_unchanged_on_blank_summary() {
    let mut ctx = tool_heavy_ctx();
    let before = serde_json::to_vec(&ctx).unwrap();
    assert!(
        compact_with_pin(&mut ctx, &Fixed(Some(" \n\t")), Some(&pin_text()))
            .await
            .is_none()
    );
    assert_eq!(serde_json::to_vec(&ctx).unwrap(), before);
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
    let before = serde_json::to_vec(&ctx).unwrap();
    assert!(compact_with_pin(&mut ctx, &Fixed(None), Some(&pin_text()))
        .await
        .is_none());
    assert_eq!(serde_json::to_vec(&ctx).unwrap(), before);
    let res = compact_with_pin(&mut ctx, &Fixed(Some("MERGED")), Some(&pin_text()))
        .await
        .unwrap();
    assert_eq!(first_text(&ctx).matches("1. alpha step").count(), 1);
    assert!(res.summary.contains("2. beta step"));
}

#[tokio::test]
async fn no_pin_leaves_summary_untouched() {
    let mut ctx = long_ctx();
    let res = compact_with_pin(&mut ctx, &Fixed(Some("SUMMARY")), None)
        .await
        .unwrap();
    assert_eq!(res.summary, "SUMMARY");
}
