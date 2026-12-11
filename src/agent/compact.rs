//! Deterministic, local conversation compaction inspired by pi-vcc.
//! Preserve a structured brief and recent transcript, keep a verbatim tail,
//! and leave the complete JSONL history searchable with session_recall.

use std::collections::HashMap;

use tokio::sync::mpsc;

use crate::agent::context::{AssistantBlock, ContentBlock, Context, ContextMessage};
use crate::agent::loop_::Provider;
use crate::event::{AgentEvent, Usage};

/// Fallback char-count threshold used when we don't know the model's
/// context window (unknown model id). Roughly 25k tokens. Prefer the
/// token-based check in `should_auto_compact` when a window is known.
pub const MAX_CONTEXT_CHARS: usize = 100_000;

/// Space (in tokens) to keep between "current context" and the model's
/// hard window when auto-compacting. Matches PI (see
/// `packages/coding-agent/src/core/compaction/compaction.ts:134`).
pub const RESERVE_TOKENS: u32 = 16_384;

/// Rough chars-per-token used to convert a char estimate into tokens
/// when we haven't yet seen a real Usage number for this session.
/// PI's tokenizer is more accurate; 4 chars ≈ 1 token is the industry
/// rule of thumb and lands within ~30% for English + code.
pub const CHARS_PER_TOKEN_ESTIMATE: usize = 4;

/// Approximate token budget for the trailing "keep verbatim" tail.
/// Matches PI's `keepRecentTokens = 20000`
/// (`packages/coding-agent/src/core/compaction/compaction.ts:135`). We
/// walk backwards from the newest message, accumulating estimated
/// tokens, and cut once we've kept ~this many.
///
/// Sizing by tokens (not message count) is what lets us cut in the
/// middle of a long tool-heavy turn — a fixed message-count tail would
/// never land on a User message when the last few turns are all
/// `assistant tool_call → tool result` pairs, and `find_compact_boundary`
/// would return None (bug #: `/compact` reported `before == after` in
/// that shape).
pub const KEEP_RECENT_TOKENS: usize = 20_000;

/// Decide whether an auto-compact should fire.
///
/// - When `context_window` is `Some(w)`: fire if
///   `estimated_tokens + RESERVE_TOKENS > w`. This matches PI.
/// - When it's `None` (unknown model): fall back to
///   `estimated_chars >= MAX_CONTEXT_CHARS`.
pub fn should_auto_compact(estimated_chars: usize, context_window: Option<u32>) -> bool {
    match context_window {
        Some(window) => {
            let est_tokens = (estimated_chars / CHARS_PER_TOKEN_ESTIMATE) as u32;
            est_tokens.saturating_add(RESERVE_TOKENS) > window
        }
        None => estimated_chars >= MAX_CONTEXT_CHARS,
    }
}

/// System prompt used to drive the summarization LLM call.
///
/// Ported from PI's SUMMARIZATION_PROMPT
/// (`packages/coding-agent/src/core/compaction/compaction.ts:467-498`).
/// The structured sections encourage the model to preserve the specific
/// dimensions that matter for continuing work: what the user wants,
/// what's been done, what's next, what to keep verbatim. A free-form
/// "write a summary" prompt tends to lose exact file paths and task
/// state on long conversations.
const SUMMARIZER_SYSTEM: &str = "You compress conversations. \
The messages provided are a conversation to summarize. Create a \
structured context checkpoint summary that another LLM will use to \
continue the work.\n\n\
Use this EXACT format:\n\n\
## Goal\n\
[What is the user trying to accomplish? Can be multiple items if the \
session covers different tasks.]\n\n\
## Constraints & Preferences\n\
- [Any constraints, preferences, or requirements mentioned by user]\n\
- [Or \"(none)\" if none were mentioned]\n\n\
## Progress\n\
### Done\n\
- [x] [Completed tasks/changes]\n\n\
### In Progress\n\
- [ ] [Current work]\n\n\
### Blocked\n\
- [Issues preventing progress, if any]\n\n\
## Key Decisions\n\
- **[Decision]**: [Brief rationale]\n\n\
## Next Steps\n\
1. [Ordered list of what should happen next]\n\n\
## Critical Context\n\
- [Any data, examples, or references needed to continue]\n\
- [Or \"(none)\" if not applicable]\n\n\
Keep each section concise. Preserve exact file paths, function \
names, and error messages. Output only the summary — no preamble, no \
meta-commentary.";

/// System prompt for INCREMENTAL compaction — when the context already
/// contains a prior summary from an earlier compact pass, merge the
/// new range into it instead of overwriting. Ported from PI's
/// `UPDATE_SUMMARIZATION_PROMPT` (`compaction.ts:500-537`). The caller
/// supplies the previous summary in a `<previous-summary>...</previous-
/// summary>` block appended to the transcript.
const SUMMARIZER_UPDATE_SYSTEM: &str = "You compress conversations. \
The messages provided are NEW conversation messages to incorporate \
into the existing summary provided in <previous-summary> tags.\n\n\
Update the existing structured summary with new information. RULES:\n\
- PRESERVE all existing information from the previous summary\n\
- ADD new progress, decisions, and context from the new messages\n\
- UPDATE the Progress section: move items from \"In Progress\" to \
\"Done\" when completed\n\
- UPDATE \"Next Steps\" based on what was accomplished\n\
- PRESERVE exact file paths, function names, and error messages\n\
- If something is no longer relevant, you may remove it\n\n\
Use this EXACT format:\n\n\
## Goal\n\
[Preserve existing goals, add new ones if the task expanded]\n\n\
## Constraints & Preferences\n\
- [Preserve existing, add new ones discovered]\n\n\
## Progress\n\
### Done\n\
- [x] [Include previously done items AND newly completed items]\n\n\
### In Progress\n\
- [ ] [Current work - update based on progress]\n\n\
### Blocked\n\
- [Current blockers - remove if resolved]\n\n\
## Key Decisions\n\
- **[Decision]**: [Brief rationale] (preserve all previous, add new)\n\n\
## Next Steps\n\
1. [Update based on current state]\n\n\
## Critical Context\n\
- [Preserve important context, add new if needed]\n\n\
Keep each section concise. Preserve exact file paths, function \
names, and error messages. Output only the updated summary.";

/// Result of one successful compaction pass.
#[derive(Debug, Clone)]
pub struct CompactionResult {
    /// The generated summary text.
    pub summary: String,
    /// How many messages the summary replaced.
    pub replaced_count: usize,
    /// True for a model-generated summary; false for a deterministic local brief.
    pub used_llm: bool,
    /// Context size (in chars) before compaction.
    pub chars_before: usize,
    /// Context size (in chars) after compaction.
    pub chars_after: usize,
    /// Token usage of the summarization LLM call itself — this is
    /// what the compaction pass actually cost to run (not to be
    /// confused with `chars_before`/`chars_after`, which describe the
    /// context it produced). `None` when `used_llm` is false (the
    /// placeholder fallback made no LLM call). Matches PI's
    /// `CompactionCostNotice` (`interactive-mode.ts`'s
    /// `addCompactionCostNotice`, "Compaction: N tokens billed").
    pub usage: Option<Usage>,
}

/// Approximate token cost of a single message. Chars/4, matching
/// `Context::estimate_chars` on the whole context. Used by
/// `find_compact_boundary` to accumulate a tail budget.
fn message_tokens(m: &ContextMessage) -> usize {
    let mut n = 0usize;
    match m {
        ContextMessage::User { content } => {
            for b in content {
                if let ContentBlock::Text { text } = b {
                    n += text.len();
                }
            }
        }
        ContextMessage::Assistant { content } => {
            for b in content {
                match b {
                    AssistantBlock::Text { text } | AssistantBlock::Thinking { text } => {
                        n += text.len();
                    }
                    AssistantBlock::ToolCall { call } => {
                        n += call.name.len();
                        n += call.arguments.to_string().len();
                    }
                }
            }
        }
        ContextMessage::Tool { content, .. } => n += content.len(),
    }
    n / CHARS_PER_TOKEN_ESTIMATE
}

/// True when it's safe to start the KEPT segment at this message. A
/// User or Assistant message is a valid cut point; a Tool result is not
/// (it must follow its Assistant tool_call, so cutting there would
/// leave the tool_call in the summarized head and its result orphaned
/// in the kept tail). Ported from PI's `isCutPointMessage`
/// (`compaction.ts:308-321`).
fn is_valid_cut_point(m: &ContextMessage) -> bool {
    !matches!(m, ContextMessage::Tool { .. })
}

const BRIEF_USER_MESSAGES: usize = 15;
const BRIEF_FILES_PER_KIND: usize = 12;
const BRIEF_TRANSCRIPT_LINES: usize = 40;
const BRIEF_TOOL_ERRORS: usize = 8;

#[derive(Default)]
struct Brief {
    written: Vec<String>,
    read: Vec<String>,
    user: Vec<String>,
    transcript: Vec<String>,
    tool_errors: Vec<String>,
    earlier: Vec<String>,
}

fn add_recent(items: &mut Vec<String>, value: String, keep: usize) {
    if value.is_empty() {
        return;
    }
    if let Some(i) = items.iter().position(|item| *item == value) {
        items.remove(i);
    }
    items.push(value);
    if items.len() > keep {
        items.drain(..items.len() - keep);
    }
}

fn clip_chars(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let clipped: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{clipped}…")
    } else {
        clipped
    }
}

fn one_line(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            space = !out.is_empty();
            continue;
        }
        if c.is_control() {
            continue;
        }
        if space {
            if count >= max {
                out.push('…');
                break;
            }
            out.push(' ');
            count += 1;
            space = false;
        }
        if count >= max {
            out.push('…');
            break;
        }
        out.push(c);
        count += 1;
    }
    out
}

fn section_items(summary: &str, title: &str) -> Vec<String> {
    let heading = format!("[{title}]");
    let mut lines = summary.lines();
    if !lines.any(|line| line.trim() == heading) {
        return Vec::new();
    }
    let mut items = Vec::new();
    for line in lines {
        if line.starts_with('[') && line.ends_with(']') {
            break;
        }
        if let Some(item) = line.strip_prefix("- ") {
            items.push(item.to_string());
        } else if !line.trim().is_empty() {
            items.push(line.trim().to_string());
        }
    }
    items
}

fn context_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            ContentBlock::Image { .. } => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn message_path(value: &serde_json::Value) -> Option<&str> {
    ["path", "file_path", "file"]
        .iter()
        .find_map(|key| value.get(*key).and_then(serde_json::Value::as_str))
}

fn collect_brief(messages: &[ContextMessage], previous: Option<&str>) -> String {
    let mut brief = Brief::default();
    if let Some(previous) = previous {
        for item in section_items(previous, "User Messages") {
            add_recent(&mut brief.user, one_line(&item, 240), BRIEF_USER_MESSAGES);
        }
        for item in section_items(previous, "Recent Transcript") {
            add_recent(
                &mut brief.transcript,
                one_line(&item, 260),
                BRIEF_TRANSCRIPT_LINES,
            );
        }
        for item in section_items(previous, "Recent Tool Errors") {
            add_recent(
                &mut brief.tool_errors,
                one_line(&item, 420),
                BRIEF_TOOL_ERRORS,
            );
        }
        brief.earlier = section_items(previous, "Earlier Summary");
        if !previous.contains("[Session Recall]") {
            brief.earlier = vec![one_line(previous, 3000)];
        }
        for item in section_items(previous, "Files And Changes") {
            if let Some(items) = item.strip_prefix("Written: ") {
                for path in items.split(", ") {
                    add_recent(
                        &mut brief.written,
                        clip_chars(path, 160),
                        BRIEF_FILES_PER_KIND,
                    );
                }
            } else if let Some(items) = item.strip_prefix("Read: ") {
                for path in items.split(", ") {
                    add_recent(&mut brief.read, clip_chars(path, 160), BRIEF_FILES_PER_KIND);
                }
            }
        }
    }

    let mut tool_calls = HashMap::new();
    for message in messages {
        match message {
            ContextMessage::User { content } => {
                let text = one_line(&context_text(content), 240);
                if !text.is_empty() {
                    add_recent(&mut brief.user, text.clone(), BRIEF_USER_MESSAGES);
                    add_recent(
                        &mut brief.transcript,
                        format!("[user] {text}"),
                        BRIEF_TRANSCRIPT_LINES,
                    );
                }
            }
            ContextMessage::Assistant { content } => {
                for block in content {
                    match block {
                        AssistantBlock::Text { text } if !text.trim().is_empty() => {
                            add_recent(
                                &mut brief.transcript,
                                format!("[assistant] {}", one_line(text, 240)),
                                BRIEF_TRANSCRIPT_LINES,
                            );
                        }
                        AssistantBlock::ToolCall { call } => {
                            let args = &call.arguments;
                            let name = call.name.to_ascii_lowercase();
                            tool_calls
                                .insert(call.id.clone(), (call.name.clone(), args.to_string()));
                            if let Some(path) = message_path(args) {
                                match name.as_str() {
                                    "edit" | "write" | "apply_patch" => add_recent(
                                        &mut brief.written,
                                        clip_chars(path, 160),
                                        BRIEF_FILES_PER_KIND,
                                    ),
                                    "read" => add_recent(
                                        &mut brief.read,
                                        clip_chars(path, 160),
                                        BRIEF_FILES_PER_KIND,
                                    ),
                                    _ => {}
                                }
                            }
                            let detail = if name == "bash" {
                                args.get("command")
                                    .and_then(serde_json::Value::as_str)
                                    .map(|s| one_line(s, 220))
                            } else {
                                message_path(args).map(str::to_string)
                            }
                            .unwrap_or_else(|| one_line(&args.to_string(), 180));
                            add_recent(
                                &mut brief.transcript,
                                format!("[{name}] {detail}"),
                                BRIEF_TRANSCRIPT_LINES,
                            );
                        }
                        _ => {}
                    }
                }
            }
            ContextMessage::Tool {
                tool_call_id,
                content,
                is_error,
                ..
            } => {
                let tag = if *is_error {
                    "tool error"
                } else {
                    "tool result"
                };
                add_recent(
                    &mut brief.transcript,
                    format!("[{tag}] {}", one_line(content, 180)),
                    BRIEF_TRANSCRIPT_LINES,
                );
                if *is_error {
                    let (name, args) = tool_calls
                        .remove(tool_call_id)
                        .unwrap_or_else(|| ("unknown tool".into(), "{}".into()));
                    add_recent(
                        &mut brief.tool_errors,
                        one_line(&format!("{name} {args} -> {content}"), 420),
                        BRIEF_TOOL_ERRORS,
                    );
                }
            }
        }
    }

    let mut out = String::new();
    if !brief.earlier.is_empty() {
        out.push_str("[Earlier Summary]\n- ");
        out.push_str(&one_line(&brief.earlier.join(" "), 3000));
        out.push_str("\n\n");
    }
    if !brief.written.is_empty() || !brief.read.is_empty() {
        out.push_str("[Files And Changes]\n");
        if !brief.written.is_empty() {
            out.push_str(&format!("- Written: {}\n", brief.written.join(", ")));
        }
        if !brief.read.is_empty() {
            out.push_str(&format!("- Read: {}\n", brief.read.join(", ")));
        }
        out.push('\n');
    }
    if !brief.user.is_empty() {
        out.push_str("[User Messages]\n");
        for item in &brief.user {
            out.push_str(&format!("- {item}\n"));
        }
        out.push('\n');
    }
    if !brief.transcript.is_empty() {
        out.push_str("[Recent Transcript]\n");
        for item in &brief.transcript {
            out.push_str(&format!("- {item}\n"));
        }
        out.push('\n');
    }
    if !brief.tool_errors.is_empty() {
        out.push_str("[Recent Tool Errors]\n");
        for item in &brief.tool_errors {
            out.push_str(&format!("- {item}\n"));
        }
        out.push_str("- Correct the arguments using the error above; do not repeat an identical failing call.\n\n");
    }
    out.push_str("[Session Recall]\n");
    out.push_str("- The complete earlier transcript, including original user text, tool arguments, and results, remains in this session file. Use session_recall with {} to read the 5 most recent entries, {\"limit\":N} to choose 1–10 recent entries, {\"query\":\"keyword\"} to search, or {\"entry\":42,\"offset\":0} to read a referenced entry.");
    out
}

fn extract_prior_summary(messages: &[ContextMessage]) -> Option<String> {
    let ContextMessage::User { content } = messages.first()? else {
        return None;
    };
    let ContentBlock::Text { text } = content.first()? else {
        return None;
    };
    text.strip_prefix(PRIOR_SUMMARY_PREFIX).map(str::to_string)
}

/// Find the boundary index where compaction should split messages.
/// Returns `Some(i)` such that `messages[0..i]` should be summarized
/// and `messages[i..]` kept. Returns `None` if no clean boundary
/// exists.
///
/// Algorithm (matches PI's `findCutPoint`
/// `compaction.ts:388-448`): walk backwards from the newest message,
/// accumulating token estimates. Once the accumulated size crosses
/// `keep_recent_tokens`, snap forward to the nearest valid cut point
/// (a User or Assistant message — never a Tool result) at or after the
/// current index. Everything before that becomes the head to
/// summarize; everything from that index on is kept verbatim.
///
/// Note: PI's algorithm can split a turn in the middle. Ours does the
/// same shape — if the cut lands on an Assistant with a following
/// tool_result, the result is kept as part of the tail and the
/// tool_call summary is what future turns reference. The one thing we
/// preserve is the invariant that the kept segment never STARTS on a
/// Tool message.
pub fn find_compact_boundary(
    messages: &[ContextMessage],
    keep_recent_tokens: usize,
) -> Option<usize> {
    if messages.len() < 2 {
        // Nothing to compact — need at least one head + one tail message.
        return None;
    }

    // Precompute all valid cut-point indices, ascending.
    let cut_points: Vec<usize> = (0..messages.len())
        .filter(|&i| is_valid_cut_point(&messages[i]))
        .collect();
    if cut_points.is_empty() {
        return None;
    }

    // Walk backwards from newest, accumulating tokens. Stop once we've
    // kept at least `keep_recent_tokens` worth of tail.
    let mut accumulated = 0usize;
    let mut cut_at_or_after: Option<usize> = None;
    for i in (0..messages.len()).rev() {
        accumulated += message_tokens(&messages[i]);
        if accumulated >= keep_recent_tokens {
            cut_at_or_after = Some(i);
            break;
        }
    }

    // If we never hit the budget, the whole context fits in the tail —
    // there's nothing worth compacting.
    let target = cut_at_or_after?;

    // Snap to the nearest valid cut point at or after `target`. That's
    // the first message in the KEPT segment.
    let cut = *cut_points.iter().find(|&&c| c >= target)?;

    // Refuse to compact if the cut leaves nothing in the head (or only
    // metadata) — the caller has nothing to summarize.
    if cut == 0 || (cut == 1 && extract_prior_summary(messages).is_some()) {
        return None;
    }
    Some(cut)
}

/// Ask `provider` to summarize `transcript`. Returns None on any failure
/// (network, empty response) so the caller can fall back to a
/// placeholder without erroring the turn.
pub async fn summarize_via_provider(
    provider: &dyn Provider,
    transcript: &str,
    previous_summary: Option<&str>,
) -> Option<(String, Usage)> {
    // Pick the fresh vs. update prompt based on whether we've compacted
    // before this session. On update, append the prior summary as a
    // <previous-summary> block so the model has explicit access to
    // what it must preserve — matches PI's shape (see UPDATE_SUMMARIZATION_PROMPT
    // in `compaction.ts:500`).
    let (system, user_text) = match previous_summary {
        Some(prev) => (
            SUMMARIZER_UPDATE_SYSTEM,
            format!("{transcript}\n\n<previous-summary>\n{prev}\n</previous-summary>"),
        ),
        None => (SUMMARIZER_SYSTEM, transcript.to_string()),
    };

    let ctx = Context {
        system: Some(system.into()),
        messages: vec![ContextMessage::User {
            content: vec![ContentBlock::Text { text: user_text }],
        }],
        tools: vec![],
        thinking: None,
    };

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let collect = tokio::spawn(async move {
        let mut text = String::new();
        let mut usage = Usage::default();
        while let Some(ev) = rx.recv().await {
            match ev {
                AgentEvent::TextDelta { text: t, .. } => {
                    crate::agent::compact_progress::push(&t);
                    text.push_str(&t);
                }
                // The summarization call's own billed usage — this is
                // what actually costs money to run compaction, as
                // opposed to `chars_before`/`chars_after` which
                // describe the context shape it produced. Previously
                // dropped entirely (only `TextDelta` was collected),
                // so nanopi had no way to report it, unlike PI's
                // "Compaction: N tokens billed" notice.
                AgentEvent::Done { usage: u, .. } => usage = u,
                _ => {}
            }
        }
        (text, usage)
    });

    let stream_res = provider.stream_turn(&ctx, tx).await;
    // tx dropped inside stream_turn; rx.recv returns None; collect completes.
    let (text, usage) = collect.await.ok()?;
    stream_res.ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some((trimmed.to_string(), usage))
    }
}

/// Persisted marker shared with session replay. Retained for compatibility
/// with sessions written by earlier versions that generated model summaries.
pub(crate) const PRIOR_SUMMARY_PREFIX: &str = "[Prior conversation summary]\n\n";

/// Compact `ctx` in place: extract a local brief from the head, keep the tail.
/// Returns `Some(CompactionResult)` if anything was compacted, `None`
/// if no boundary was found (in which case ctx is unchanged).
///
/// The provider parameter is retained for callers of the existing API, but
/// is never used: a slow or unavailable model cannot delay compaction.
pub async fn compact(ctx: &mut Context, _provider: &dyn Provider) -> Option<CompactionResult> {
    let chars_before = ctx.estimate_chars();
    let cut = find_compact_boundary(&ctx.messages, KEEP_RECENT_TOKENS)?;

    let prior = extract_prior_summary(&ctx.messages);
    let start = usize::from(prior.is_some());
    let replaced_count = cut;
    let summary = collect_brief(&ctx.messages[start..cut], prior.as_deref());

    crate::agent::compact_progress::rebuilding();
    let kept: Vec<ContextMessage> = ctx.messages.drain(cut..).collect();
    ctx.messages.clear();
    ctx.messages.push(ContextMessage::User {
        content: vec![ContentBlock::Text {
            text: format!("{PRIOR_SUMMARY_PREFIX}{summary}"),
        }],
    });
    ctx.messages.extend(kept);

    let chars_after = ctx.estimate_chars();

    Some(CompactionResult {
        summary,
        replaced_count,
        used_llm: false,
        chars_before,
        chars_after,
        usage: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::context::{AssistantBlock, ToolCallBlock};
    use crate::event::Usage;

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
    fn tool_error(id: &str, content: &str) -> ContextMessage {
        ContextMessage::Tool {
            tool_call_id: id.into(),
            content: content.into(),
            is_error: true,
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
    async fn compact_truncates_locally_without_calling_provider_and_preserves_tail() {
        // A request would fail this test immediately, even with a provider
        // that would otherwise hang forever or require network access.
        struct Fake;
        #[async_trait::async_trait]
        impl Provider for Fake {
            fn id(&self) -> &'static str {
                "fake"
            }
            async fn stream_turn(
                &self,
                _ctx: &Context,
                _tx: mpsc::Sender<AgentEvent>,
            ) -> Result<Usage, String> {
                panic!("local compaction must never call the provider");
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
        assert!(!res.used_llm);
        assert!(res.usage.is_none(), "local truncation has no billed usage");
        assert!(res.summary.contains("[User Messages]"));
        assert!(res.summary.contains("u1-"));
        assert!(res.summary.contains("session_recall"));
        // First message is the summary user.
        match &ctx.messages[0] {
            ContextMessage::User { content } => match &content[0] {
                ContentBlock::Text { text } => {
                    assert!(text.contains("[Prior conversation summary]"));
                    assert!(text.contains("[User Messages]"));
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
    async fn compact_works_with_an_unavailable_provider() {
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
        assert!(res.summary.contains("[Recent Transcript]"));
    }

    #[tokio::test]
    async fn repeated_local_compaction_keeps_system_tools_and_complete_tool_pairs() {
        struct NoRequests;
        #[async_trait::async_trait]
        impl Provider for NoRequests {
            fn id(&self) -> &'static str {
                "no-requests"
            }
            async fn stream_turn(
                &self,
                _: &Context,
                _: mpsc::Sender<AgentEvent>,
            ) -> Result<Usage, String> {
                panic!("compaction must not request a model summary");
            }
        }
        let mut ctx = Context {
            system: Some("project instructions".into()),
            tools: vec![crate::agent::context::ToolSpec {
                name: "bash".into(),
                description: "run".into(),
                parameters: serde_json::json!({"type":"object"}),
            }],
            ..Default::default()
        };
        ctx.push_user_text("old task");
        for pass in 0..2 {
            for i in 0..12 {
                let id = format!("p{pass}-t{i}");
                ctx.messages.push(assistant_tool_call(&id, "bash"));
                ctx.messages.push(tool_result(&id, &"中".repeat(8_000)));
            }
            let result = compact(&mut ctx, &NoRequests).await.unwrap();
            assert!(result.chars_after < result.chars_before);
            assert_eq!(ctx.system.as_deref(), Some("project instructions"));
            assert_eq!(ctx.tools[0].name, "bash");
            for (i, m) in ctx.messages.iter().enumerate() {
                if let ContextMessage::Tool { tool_call_id, .. } = m {
                    assert!(ctx.messages[..i].iter().any(|m| matches!(m,
                        ContextMessage::Assistant { content } if content.iter().any(|b| matches!(b,
                            AssistantBlock::ToolCall { call } if &call.id == tool_call_id)))));
                }
            }
        }
    }

    #[test]
    fn vcc_brief_extracts_user_requests_files_and_recent_tools_then_merges() {
        let old = vec![
            user("Please keep the launch checklist"),
            assistant_tool_call("read-1", "read"),
            tool_result("read-1", "contents"),
        ];
        let mut old = old;
        if let ContextMessage::Assistant { content } = &mut old[1] {
            if let AssistantBlock::ToolCall { call } = &mut content[0] {
                call.arguments = serde_json::json!({"path":"src/checklist.rs"});
            }
        }
        let previous = collect_brief(&old, None);
        let new = vec![
            ContextMessage::Assistant {
                content: vec![AssistantBlock::ToolCall {
                    call: ToolCallBlock {
                        id: "edit-1".into(),
                        name: "edit".into(),
                        arguments: serde_json::json!({"path":"src/launch.rs"}),
                    },
                }],
            },
            user("Also update the retry behavior"),
        ];
        let merged = collect_brief(&new, Some(&previous));
        assert!(
            merged.contains("Please keep the launch checklist"),
            "{merged}"
        );
        assert!(
            merged.contains("Also update the retry behavior"),
            "{merged}"
        );
        assert!(merged.contains("Read: src/checklist.rs"), "{merged}");
        assert!(merged.contains("Written: src/launch.rs"), "{merged}");
        assert!(merged.contains("[read]"), "{merged}");
        assert!(merged.contains("session_recall"), "{merged}");
        assert!(merged.contains("{\"query\":\"keyword\"}"), "{merged}");
    }

    #[test]
    fn brief_preserves_failed_tool_arguments_and_error_across_compactions() {
        let mut failed_call = assistant_tool_call("recall-1", "session_recall");
        if let ContextMessage::Assistant { content } = &mut failed_call {
            if let AssistantBlock::ToolCall { call } = &mut content[0] {
                call.arguments = serde_json::json!({});
            }
        }
        let first = collect_brief(
            &[
                failed_call,
                tool_error("recall-1", "invalid arguments: query must contain a word"),
            ],
            None,
        );
        assert!(
            first.contains("session_recall {} -> invalid arguments"),
            "{first}"
        );
        assert!(
            first.contains("do not repeat an identical failing call"),
            "{first}"
        );

        let merged = collect_brief(&[user("continue")], Some(&first));
        assert!(
            merged.contains("session_recall {} -> invalid arguments"),
            "{merged}"
        );
        assert!(
            merged.contains("session_recall with {} to read the 5 most recent entries"),
            "{merged}"
        );
    }
}
