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

/// Maximum space (in tokens) to keep between "current context" and the
/// model's hard window when auto-compacting. Small windows reserve a
/// quarter instead so the output reserve cannot consume all input.
/// Matches PI's upper bound (see
/// `packages/coding-agent/src/core/compaction/compaction.ts:134`).
pub const RESERVE_TOKENS: u32 = 16_384;

/// Rough chars-per-token used to convert a char estimate into tokens
/// when we haven't yet seen a real Usage number for this session.
/// PI's tokenizer is more accurate; 4 chars ≈ 1 token is the industry
/// rule of thumb and lands within ~30% for English + code.
pub const CHARS_PER_TOKEN_ESTIMATE: usize = 4;

/// Approximate token budget for the trailing "keep verbatim" tail.
/// The manual default and automatic upper bound. Matches PI's
/// `keepRecentTokens = 20000`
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

/// Remove bulky, superseded tool payloads before collapsing conversation
/// turns. Newer results stay available in context; session JSONL remains the
/// recovery source for omitted results.
pub const PRUNE_TOOL_KEEP_TOKENS: usize = 40_000;
pub const PRUNE_TOOL_MIN_RECLAIM_TOKENS: usize = 20_000;
const PRUNED_TOOL_MARKER_PREFIX: &str = "[older successful tool output omitted;";
const MAX_USER_VERBATIM_CHARS: usize = 32_000;
const SUMMARIZER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Decide whether an auto-compact should fire.
///
/// - When `context_window` is `Some(w)`: reserve at most a quarter of
///   the window, capped at `RESERVE_TOKENS` for larger models.
/// - When it's `None` (unknown model): fall back to
///   `estimated_chars >= MAX_CONTEXT_CHARS`.
pub fn should_auto_compact(estimated_chars: usize, context_window: Option<u32>) -> bool {
    estimated_chars / CHARS_PER_TOKEN_ESTIMATE >= auto_compact_threshold(context_window)
}

pub(crate) fn auto_compact_threshold(context_window: Option<u32>) -> usize {
    match context_window {
        Some(window) => window.saturating_sub(RESERVE_TOKENS.min(window / 4)).max(1) as usize,
        None => MAX_CONTEXT_CHARS / CHARS_PER_TOKEN_ESTIMATE,
    }
}

/// Use the same Unicode-aware estimate for triggering and splitting.
/// Include tool definitions: they occupy input space on every request.
pub(crate) fn estimate_context_tokens(ctx: &Context) -> usize {
    fixed_context_tokens(ctx) + ctx.messages.iter().map(message_tokens).sum::<usize>()
}

fn fixed_context_tokens(ctx: &Context) -> usize {
    let system = ctx.system.as_deref().map_or(0, estimate_text_tokens);
    system
        + ctx
            .tools
            .iter()
            .map(|tool| {
                estimate_text_tokens(&tool.name)
                    + estimate_text_tokens(&tool.description)
                    + estimate_text_tokens(&tool.parameters.to_string())
            })
            .sum::<usize>()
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
## User Requests (verbatim)\n\
- [Quote load-bearing user requests exactly; preserve language and negations]\n\n\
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
Keep each section concise. Write the summary in the primary language used \
by the user. Do not translate or normalize user requirements, negations, \
preferences, code, paths, commands, or error messages. Preserve exact file \
paths, function names, and error messages. Do not create or alter the \
\"## Exact User Messages (source quotes)\" section; it is appended verbatim \
by the runtime. Output only the summary — no \
preamble, no meta-commentary.";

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
## User Requests (verbatim)\n\
- [Preserve existing exact user requests and add new load-bearing ones]\n\n\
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
Keep each section concise. Write the summary in the primary language used \
by the user. Do not translate or normalize user requirements, negations, \
preferences, code, paths, commands, or error messages. Preserve exact file \
paths, function names, and error messages. Preserve the runtime-appended \
\"## Exact User Messages (source quotes)\" section verbatim. Output only the \
updated summary.";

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

/// Approximate token cost of a single message, using the same
/// Unicode-aware estimate as the automatic trigger. Used by
/// `find_compact_boundary` to accumulate a tail budget.
fn message_tokens(m: &ContextMessage) -> usize {
    let mut n = 0usize;
    match m {
        ContextMessage::User { content } => {
            for b in content {
                if let ContentBlock::Text { text } = b {
                    n += estimate_text_tokens(text);
                }
            }
        }
        ContextMessage::Assistant { content } => {
            for b in content {
                match b {
                    AssistantBlock::Text { text } | AssistantBlock::Thinking { text } => {
                        n += estimate_text_tokens(text);
                    }
                    AssistantBlock::ToolCall { call } => {
                        n += estimate_text_tokens(&call.name);
                        n += estimate_text_tokens(&call.arguments.to_string());
                    }
                }
            }
        }
        ContextMessage::Tool { content, .. } => n += estimate_text_tokens(content),
    }
    n
}

/// Estimate English/code at four ASCII characters per token while counting
/// each non-ASCII scalar as at least one token. The old byte-length estimate
/// undercounted Chinese and other multibyte scripts in the pruning window.
fn estimate_text_tokens(text: &str) -> usize {
    let (ascii, non_ascii) = text.chars().fold((0usize, 0usize), |(ascii, other), c| {
        if c.is_ascii() {
            (ascii.saturating_add(1), other)
        } else {
            (ascii, other.saturating_add(1))
        }
    });
    ascii
        .div_ceil(CHARS_PER_TOKEN_ESTIMATE)
        .saturating_add(non_ascii)
}

#[derive(Debug, Clone, Copy)]
pub struct ToolPruneResult {
    pub outputs: usize,
    pub reclaimed_chars: usize,
}

fn prunable_tool_indices(messages: &[ContextMessage]) -> (Vec<usize>, usize, usize) {
    let mut protected_tokens = 0usize;
    let mut candidates = Vec::new();
    let mut reclaim_chars = 0usize;
    let mut reclaim_tokens = 0usize;
    for (index, message) in messages.iter().enumerate().rev() {
        let ContextMessage::Tool {
            tool_call_id,
            content,
            is_error,
            images,
        } = message
        else {
            continue;
        };
        // Errors are load-bearing: the model needs the failure and its
        // surrounding arguments to avoid repeating a bad call.
        if *is_error || !images.is_empty() || content.starts_with(PRUNED_TOOL_MARKER_PREFIX) {
            continue;
        }
        let tokens = estimate_text_tokens(content).max(1);
        if protected_tokens < PRUNE_TOOL_KEEP_TOKENS {
            protected_tokens = protected_tokens.saturating_add(tokens);
        } else {
            candidates.push(index);
            reclaim_chars = reclaim_chars.saturating_add(
                content
                    .len()
                    .saturating_sub(pruned_tool_marker(tool_call_id).len()),
            );
            reclaim_tokens = reclaim_tokens.saturating_add(
                tokens.saturating_sub(estimate_text_tokens(&pruned_tool_marker(tool_call_id))),
            );
        }
    }
    (candidates, reclaim_chars, reclaim_tokens)
}

pub fn prunable_tool_output_count(messages: &[ContextMessage]) -> usize {
    let (indices, _, reclaim_tokens) = prunable_tool_indices(messages);
    if reclaim_tokens >= PRUNE_TOOL_MIN_RECLAIM_TOKENS {
        indices.len()
    } else {
        0
    }
}

/// Elide old successful tool payloads while keeping every message boundary,
/// user request, assistant response, tool call, and error result intact.
/// The session JSONL remains the lossless source for the omitted text.
pub fn prune_tool_outputs(ctx: &mut Context) -> Option<ToolPruneResult> {
    let (indices, reclaim_chars, reclaim_tokens) = prunable_tool_indices(&ctx.messages);
    if reclaim_tokens < PRUNE_TOOL_MIN_RECLAIM_TOKENS {
        return None;
    }
    for index in &indices {
        if let ContextMessage::Tool {
            tool_call_id,
            content,
            ..
        } = &mut ctx.messages[*index]
        {
            *content = pruned_tool_marker(tool_call_id);
        }
    }
    Some(ToolPruneResult {
        outputs: indices.len(),
        reclaimed_chars: reclaim_chars,
    })
}

fn pruned_tool_marker(tool_call_id: &str) -> String {
    format!(
        "{PRUNED_TOOL_MARKER_PREFIX} tool_call_id={tool_call_id}; retrieve the original result from session_recall]\n"
    )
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

fn add_user_verbatim(items: &mut Vec<String>, value: String) {
    if value.is_empty()
        || items
            .iter()
            .any(|item| item == "(additional user messages omitted; use session_recall)")
    {
        return;
    }
    let used: usize = items.iter().map(String::len).sum();
    if used.saturating_add(value.len()) <= MAX_USER_VERBATIM_CHARS {
        items.push(value);
    } else {
        items.push("(additional user messages omitted; use session_recall)".into());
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
    let legacy_heading = format!("[{title}]");
    let markdown_heading = format!("## {title}");
    let mut lines = summary.lines();
    if !lines.any(|line| {
        let line = line.trim();
        line == legacy_heading || line == markdown_heading
    }) {
        return Vec::new();
    }
    let mut items = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if (trimmed.starts_with('[') && trimmed.ends_with(']')) || trimmed.starts_with("## ") {
            break;
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            items.push(item.to_string());
        } else if !trimmed.is_empty() {
            items.push(trimmed.to_string());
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
        for item in section_items(previous, "User Messages")
            .into_iter()
            .chain(section_items(
                previous,
                "Exact User Messages (source quotes)",
            ))
        {
            if let Some(encoded) = item.strip_prefix("[verbatim] ") {
                if let Ok(text) = serde_json::from_str::<String>(encoded) {
                    add_user_verbatim(&mut brief.user, text);
                    continue;
                }
            }
            add_user_verbatim(&mut brief.user, one_line(&item, 240));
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
                let text = context_text(content);
                if !text.is_empty() {
                    add_user_verbatim(&mut brief.user, text.clone());
                    let preview = one_line(&text, 240);
                    add_recent(
                        &mut brief.transcript,
                        format!("[user] {preview}"),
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
            if item == "(additional user messages omitted; use session_recall)" {
                out.push_str(&format!("- {item}\n"));
            } else {
                let encoded = serde_json::to_string(item).unwrap_or_else(|_| format!("{item:?}"));
                out.push_str(&format!("- [verbatim] {encoded}\n"));
            }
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
    out.push_str("- The complete earlier transcript, including original user text, tool arguments, and results, remains in this session file. Use session_recall with {} to read the 3 most recent entries, {\"limit\":N} to choose 1–10 recent entries, {\"query\":\"keyword\"} to search, or {\"entry\":42,\"offset\":0} to read a referenced entry. Search previews preserve a matching sentence when possible; they are excerpts, so read the full entry before relying on omitted context. Continue detail pages using the exact next offset returned.");
    out
}

fn attach_verbatim_user_requests(summary: String, local_summary: &str) -> String {
    let requests = section_items(local_summary, "User Messages");
    if requests.is_empty() {
        return summary;
    }
    let mut out = summary;
    out.push_str("\n\n## Exact User Messages (source quotes)\n");
    for request in requests {
        if request == "(additional user messages omitted; use session_recall)" {
            out.push_str(&format!("- {request}\n"));
        } else {
            out.push_str("- ");
            out.push_str(&request);
            out.push('\n');
        }
    }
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
    let cut = *cut_points.iter().find(|&&c| c >= target)
        // A large newest tool result still needs its originating call.
        // There may be no valid point after it, so keep the whole pair.
        .or_else(|| cut_points.iter().rev().find(|&&c| c <= target))?;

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

pub(crate) struct CompactionPlan {
    pub replaced_count: usize,
    chars_before: usize,
    pruned: Option<ToolPruneResult>,
    local_summary: Option<String>,
    max_after_tokens: Option<usize>,
}

/// Plan once, before hooks/progress events. A threshold pass must make
/// meaningful room; re-summarizing the same checkpoint after one tiny
/// tool result cannot resolve an oversized fixed prompt.
pub(crate) fn prepare_compaction(
    ctx: &mut Context,
    auto_threshold: Option<usize>,
) -> Option<CompactionPlan> {
    let chars_before = ctx.estimate_chars();
    let pruned = prune_tool_outputs(ctx);
    let fixed = fixed_context_tokens(ctx) + estimate_text_tokens(PRIOR_SUMMARY_PREFIX);
    let keep_recent = auto_threshold.map_or(KEEP_RECENT_TOKENS, |threshold| {
        KEEP_RECENT_TOKENS.min((threshold * 3 / 4).saturating_sub(fixed).max(1))
    });
    let Some(mut cut) = find_compact_boundary(&ctx.messages, keep_recent) else {
        return pruned.map(|pruned| CompactionPlan {
            replaced_count: pruned.outputs,
            chars_before,
            pruned: Some(pruned),
            local_summary: None,
            max_after_tokens: None,
        });
    };
    let prior = extract_prior_summary(&ctx.messages);
    let start = usize::from(prior.is_some());
    let mut local_summary = collect_brief(&ctx.messages[start..cut], prior.as_deref());
    let mut max_after_tokens = None;
    if let Some(threshold) = auto_threshold {
        let target = threshold * 3 / 4;
        let current = estimate_context_tokens(ctx);
        let min_reclaim = (threshold / 10).clamp(512, 8_000);
        loop {
            let tail: usize = ctx.messages[cut..].iter().map(message_tokens).sum();
            let projected = fixed + estimate_text_tokens(&local_summary) + tail;
            max_after_tokens = Some(projected.max(target));
            if projected <= target {
                break;
            }
            let keep = tail.saturating_sub(projected - target).max(1);
            let next_cut = find_compact_boundary(&ctx.messages, keep).filter(|&next| next > cut);
            let Some(next_cut) = next_cut else {
                // Fixed prompts, exact user requests, or the latest
                // indivisible message may exceed the target. Preserve
                // them rather than clipping their meaning to fit.
                break;
            };
            cut = next_cut;
            local_summary = collect_brief(&ctx.messages[start..cut], prior.as_deref());
        }
        if max_after_tokens? >= current.saturating_sub(min_reclaim) {
            return None;
        }
    }
    Some(CompactionPlan {
        replaced_count: cut,
        chars_before,
        pruned,
        local_summary: Some(local_summary),
        max_after_tokens,
    })
}

/// Compact `ctx` in place: first prune old tool payloads, then summarize the
/// remaining evicted range while keeping the newest tail verbatim.
/// Returns `Some(CompactionResult)` if anything was compacted, `None`
/// if no boundary was found (in which case ctx is unchanged).
///
/// A provider failure falls back to the deterministic local brief, so a slow
/// or unavailable summarizer never makes compaction fail.
pub async fn compact(ctx: &mut Context, provider: &dyn Provider) -> Option<CompactionResult> {
    let plan = prepare_compaction(ctx, None)?;
    Some(compact_prepared(ctx, provider, plan).await)
}

pub(crate) async fn compact_prepared(
    ctx: &mut Context,
    provider: &dyn Provider,
    plan: CompactionPlan,
) -> CompactionResult {
    let CompactionPlan {
        replaced_count: cut,
        chars_before,
        pruned,
        local_summary,
        max_after_tokens,
    } = plan;
    let Some(local_summary) = local_summary else {
        let pruned = pruned.expect("a pruning-only plan contains the pruning result");
        let chars_after = ctx.estimate_chars();
        let summary = format!(
            "[Tool output pruning]\n- Omitted {} older successful tool outputs ({} characters reclaimed).\n- User messages, assistant text, tool calls, and tool errors were preserved verbatim.\n- Original results remain in session history and can be retrieved with session_recall.",
            pruned.outputs, pruned.reclaimed_chars
        );
        return CompactionResult {
            summary,
            replaced_count: pruned.outputs,
            used_llm: false,
            chars_before,
            chars_after,
            usage: None,
        };
    };

    let prior = extract_prior_summary(&ctx.messages);
    let start = usize::from(prior.is_some());
    let replaced_count = cut;
    let transcript = ctx.flatten_range(start, cut);
    let summarized = tokio::time::timeout(
        SUMMARIZER_TIMEOUT,
        summarize_via_provider(provider, &transcript, prior.as_deref()),
    )
    .await
    .ok()
    .flatten();
    let (mut summary, used_llm, usage) = match summarized {
        Some((summary, usage)) => {
            let summary = attach_verbatim_user_requests(summary, &local_summary);
            let projected = fixed_context_tokens(ctx)
                + estimate_text_tokens(PRIOR_SUMMARY_PREFIX)
                + estimate_text_tokens(&summary)
                + ctx.messages[cut..]
                    .iter()
                    .map(message_tokens)
                    .sum::<usize>();
            if max_after_tokens.is_some_and(|max| projected > max) {
                // A verbose model summary must not undo the headroom
                // established by the plan. The local brief retains the
                // exact requests; account for the billed attempt anyway.
                (local_summary, false, Some(usage))
            } else {
                (summary, true, Some(usage))
            }
        }
        None => (local_summary, false, None),
    };
    if let Some(pruned) = pruned {
        summary.push_str(&format!(
            "\n\n[Tool output pruning]\n- Also omitted {} older successful tool outputs ({} characters reclaimed); their call IDs remain in the conversation and the original results remain in session history.",
            pruned.outputs, pruned.reclaimed_chars
        ));
    }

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

    CompactionResult {
        summary,
        replaced_count,
        used_llm,
        chars_before,
        chars_after,
        usage,
    }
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

    #[test]
    fn pruning_removes_old_success_payloads_but_keeps_structure_and_errors() {
        let old = "old output ".repeat(10_000);
        let recent = "recent output ".repeat(4_800);
        let newest = "newest output ".repeat(7_000);
        let mut ctx = Context::default();
        ctx.messages.push(user("请保留这条要求，不要改变含义"));
        ctx.messages.push(assistant_tool_call("old", "bash"));
        ctx.messages.push(tool_result("old", &old));
        ctx.messages.push(assistant_tool_call("recent", "read"));
        ctx.messages.push(tool_result("recent", &recent));
        ctx.messages.push(assistant_tool_call("newest", "read"));
        ctx.messages.push(tool_result("newest", &newest));
        ctx.messages.push(assistant_tool_call("failed", "bash"));
        ctx.messages.push(tool_error("failed", "permission denied"));

        let before = ctx.estimate_chars();
        let result = prune_tool_outputs(&mut ctx).expect("old output should be pruned");
        assert_eq!(result.outputs, 1);
        assert!(ctx.estimate_chars() < before);
        assert!(ctx.messages.iter().any(|message| matches!(
            message,
            ContextMessage::Tool { content, .. } if content.starts_with(PRUNED_TOOL_MARKER_PREFIX)
        )));
        assert!(ctx.messages.iter().any(|message| matches!(
            message,
            ContextMessage::Tool { content, is_error: true, .. } if content == "permission denied"
        )));
        assert!(ctx.messages.iter().any(|message| matches!(
            message,
            ContextMessage::Assistant { content } if content.iter().any(|block| matches!(
                block,
                AssistantBlock::ToolCall { call } if call.id == "old"
            ))
        )));
        assert!(ctx.messages.iter().any(|message| matches!(
            message,
            ContextMessage::Tool { tool_call_id, content, .. }
                if tool_call_id == "recent" && content.starts_with("recent output ")
        )));
        assert!(ctx.messages.iter().any(|message| matches!(
            message,
            ContextMessage::Tool { tool_call_id, content, .. }
                if tool_call_id == "newest" && content.starts_with("newest output ")
        )));
    }

    #[test]
    fn unicode_output_token_estimate_does_not_treat_utf8_bytes_as_characters() {
        assert!(estimate_text_tokens(&"中".repeat(1_000)) >= 1_000);
        assert_eq!(estimate_text_tokens(&"a".repeat(1_000)), 250);
    }

    #[test]
    fn local_brief_keeps_user_language_and_negation_in_verbatim_checkpoint() {
        let summary = collect_brief(
            &[user(
                "请保留中文，不要翻译这条约束。\n下一步只修改 src/main.rs",
            )],
            None,
        );
        assert!(summary.contains("请保留中文"), "{summary}");
        assert!(summary.contains("不要翻译"), "{summary}");
        assert!(summary.contains("src/main.rs"), "{summary}");
        assert!(summary.contains("[verbatim]"), "{summary}");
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

    #[test]
    fn should_auto_compact_leaves_room_for_input_on_small_models() {
        assert!(!should_auto_compact(4_000, Some(8_192)));
        assert!(should_auto_compact(25_000, Some(8_192)));
    }

    #[test]
    fn auto_compact_counts_chinese_and_tool_definitions_in_its_budget() {
        let mut ctx = Context::default();
        ctx.push_user_text("中".repeat(24_000));
        assert!(estimate_context_tokens(&ctx) < auto_compact_threshold(None));
        ctx.tools.push(crate::agent::context::ToolSpec {
            name: "read".into(),
            description: "工具".repeat(1_000),
            parameters: serde_json::json!({"type":"object"}),
        });
        assert!(estimate_context_tokens(&ctx) > auto_compact_threshold(None));
    }

    #[test]
    fn auto_compact_avoids_low_yield_rewrites_when_fixed_prompt_dominates() {
        let mut ctx = Context {
            system: Some("s".repeat(120_000)),
            ..Default::default()
        };
        ctx.push_user_text(format!("{PRIOR_SUMMARY_PREFIX}[User Messages]\n- [verbatim] \"不要改变原意\"\n\n[Session Recall]"));
        for _ in 0..3 {
            ctx.push_assistant_text("small update");
        }
        ctx.push_assistant_text("latest indivisible message ".repeat(4_000));
        assert!(find_compact_boundary(&ctx.messages, KEEP_RECENT_TOKENS).is_some());
        let before = serde_json::to_string(&ctx).unwrap();
        assert!(prepare_compaction(&mut ctx, Some(auto_compact_threshold(None))).is_none());
        assert_eq!(serde_json::to_string(&ctx).unwrap(), before);
    }

    #[test]
    fn auto_compact_of_small_window_keeps_large_newest_tool_call_and_result_together() {
        let mut ctx = Context::default();
        ctx.push_user_text("不要改变原意");
        ctx.push_assistant_text("old explanation ".repeat(4_000));
        ctx.messages.push(assistant_tool_call("latest", "read"));
        ctx.messages
            .push(tool_result("latest", &"x".repeat(40_000)));
        let plan = prepare_compaction(&mut ctx, Some(auto_compact_threshold(Some(8_192)))).unwrap();
        assert_eq!(plan.replaced_count, 2);
        assert!(matches!(
            &ctx.messages[plan.replaced_count],
            ContextMessage::Assistant { .. }
        ));
        assert!(plan.local_summary.unwrap().contains("不要改变原意"));
    }

    #[tokio::test]
    async fn auto_compact_rejects_a_model_summary_that_refills_the_context() {
        struct Verbose;
        #[async_trait::async_trait]
        impl Provider for Verbose {
            fn id(&self) -> &'static str {
                "verbose"
            }
            async fn stream_turn(
                &self,
                _: &Context,
                tx: mpsc::Sender<AgentEvent>,
            ) -> Result<Usage, String> {
                tx.send(AgentEvent::TextDelta {
                    content_index: 0,
                    text: "太长的摘要".repeat(20_000),
                })
                .await
                .unwrap();
                tx.send(AgentEvent::Done {
                    finish_reason: crate::event::FinishReason::Stop,
                    usage: Usage {
                        output_tokens: 123,
                        ..Default::default()
                    },
                })
                .await
                .unwrap();
                Ok(Usage::default())
            }
        }
        let mut ctx = Context::default();
        ctx.push_user_text("请保留中文，不要改变原意。");
        for _ in 0..20 {
            ctx.push_assistant_text("x".repeat(8_000));
        }
        let threshold = auto_compact_threshold(None);
        let plan = prepare_compaction(&mut ctx, Some(threshold)).unwrap();
        let result = compact_prepared(&mut ctx, &Verbose, plan).await;
        assert!(
            !result.used_llm,
            "oversized summary must fall back to the planned local brief"
        );
        assert_eq!(result.usage.unwrap().output_tokens, 123);
        assert!(estimate_context_tokens(&ctx) < threshold);
        assert!(ctx
            .flatten_range(0, 1)
            .contains("请保留中文，不要改变原意。"));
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
    async fn compact_uses_a_structured_provider_summary_and_preserves_tail() {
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
                tx.send(AgentEvent::TextDelta {
                    content_index: 0,
                    text: "[User Messages]\n- u1-原始请求\n[Constraints & Preferences]\n- preserve language\n[Session Recall]\n- use session_recall".into(),
                })
                .await
                .unwrap();
                tx.send(AgentEvent::Done {
                    finish_reason: crate::event::FinishReason::Stop,
                    usage: Usage::default(),
                })
                .await
                .unwrap();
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
        assert!(res.usage.is_some(), "provider summary usage is recorded");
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
    async fn repeated_compaction_prunes_then_summarizes_and_keeps_complete_tool_pairs() {
        struct Fake;
        #[async_trait::async_trait]
        impl Provider for Fake {
            fn id(&self) -> &'static str {
                "fake"
            }
            async fn stream_turn(
                &self,
                _: &Context,
                tx: mpsc::Sender<AgentEvent>,
            ) -> Result<Usage, String> {
                tx.send(AgentEvent::TextDelta {
                    content_index: 0,
                    text: "## Goal\ncontinue\n## User Requests (verbatim)\n- keep meaning".into(),
                })
                .await
                .unwrap();
                tx.send(AgentEvent::Done {
                    finish_reason: crate::event::FinishReason::Stop,
                    usage: Usage::default(),
                })
                .await
                .unwrap();
                Ok(Usage::default())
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
            let result = compact(&mut ctx, &Fake).await.unwrap();
            assert!(result.chars_after < result.chars_before);
            if result.used_llm {
                assert!(result.summary.contains("## Goal"));
            } else {
                assert!(result.summary.contains("[Tool output pruning]"));
            }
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
            merged.contains("session_recall with {} to read the 3 most recent entries"),
            "{merged}"
        );
    }
}
