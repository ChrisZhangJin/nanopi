//! Context compaction — condense old messages into a summary so long
//! conversations stay under the model's context window.
//!
//! Trigger: `Context::estimate_chars() > MAX_CONTEXT_CHARS`.
//! Strategy: keep the last N messages verbatim, summarize everything
//! before that via a one-shot LLM call, replace the summarized range
//! with a single "[Prior conversation summary]" user message.
//!
//! If summarization fails or returns empty, leave the context unchanged.

use tokio::sync::mpsc;

use crate::agent::checkpoint::WorkCheckpoint;
use crate::agent::context::{AssistantBlock, ContentBlock, Context, ContextMessage};
use crate::agent::loop_::Provider;
use crate::event::{AgentEvent, FinishReason, Usage};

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

/// Process-wide `[compaction] auto_compact` (default on). Set once at
/// start-up from config; read by every compaction gate.
static AUTO_COMPACT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_auto_compact(on: bool) {
    AUTO_COMPACT.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn auto_compact_enabled() -> bool {
    AUTO_COMPACT.load(std::sync::atomic::Ordering::Relaxed)
}

/// Process-wide `[compaction] resume_min_tokens`: estimated context
/// tokens below which a resume / model-switch pass is skipped.
static RESUME_MIN_TOKENS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(crate::config::DEFAULT_RESUME_MIN_TOKENS);

pub fn set_resume_min_tokens(tokens: u64) {
    RESUME_MIN_TOKENS.store(tokens, std::sync::atomic::Ordering::Relaxed);
}

pub fn resume_min_tokens() -> u64 {
    RESUME_MIN_TOKENS.load(std::sync::atomic::Ordering::Relaxed)
}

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
    /// True on a committed pass: a model summary is required.
    pub used_llm: bool,
    /// Context size (in chars) before compaction.
    pub chars_before: usize,
    /// Context size (in chars) after compaction.
    pub chars_after: usize,
    /// Token usage of the summarization LLM call itself — this is
    /// what the compaction pass actually cost to run (not to be
    /// confused with `chars_before`/`chars_after`, which describe the
    /// context it produced). Matches PI's
    /// `CompactionCostNotice` (`interactive-mode.ts`'s
    /// `addCompactionCostNotice`, "Compaction: N tokens billed").
    pub usage: Option<Usage>,
    /// True when this pass used the same-prefix (checkpoint-append)
    /// path: model/system/tools/messages order kept, only a legal
    /// boundary message appended. Currently always false: only the
    /// classic rebuild is enabled.
    pub same_prefix_path: bool,
    /// True when a structured checkpoint block was parsed from the
    /// summary (five-field check). A free-form summary can still commit.
    pub checkpoint_complete: bool,
    /// Constraint count of the emitted checkpoint.
    pub constraint_count: usize,
    /// Number of original messages the summary replaced. The raw history
    /// keeps every entry; this is what was summarized (ISSUE #4).
    pub replaced_raw_messages: usize,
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

/// Same measure without the token division: per-message char count. Used
/// by the eligibility gate's context fingerprint (no new constants).
pub(crate) fn message_size(m: &ContextMessage) -> usize {
    message_tokens(m) * CHARS_PER_TOKEN_ESTIMATE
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
    if cut == 0 {
        return None;
    }
    Some(cut)
}

/// Ask `provider` to summarize `transcript`. Returns None on failure
/// or empty output so the caller can leave the context unchanged.
pub async fn summarize_via_provider(
    provider: &dyn Provider,
    transcript: &str,
    previous_summary: Option<&str>,
) -> Option<(String, Usage)> {
    summarize_via_provider_with_hint(provider, transcript, previous_summary, String::new()).await
}

/// Same as [`summarize_via_provider`] with an optional structure hint
/// (the periodic-table block instructions for the fresh path). An empty
/// hint keeps the historical prompt byte-identical — nothing downstream
/// changes its behavior when the hint is absent.
pub async fn summarize_via_provider_with_hint(
    provider: &dyn Provider,
    transcript: &str,
    previous_summary: Option<&str>,
    structure_hint: String,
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
        None => (
            SUMMARIZER_SYSTEM,
            if structure_hint.is_empty() {
                transcript.to_string()
            } else {
                format!("{transcript}{structure_hint}")
            },
        ),
    };

    let ctx = Context {
        system: Some(system.into()),
        messages: vec![ContextMessage::User {
            content: vec![ContentBlock::Text { text: user_text }],
        }],
        tools: vec![],
        thinking: None,
    };

    collect_summary(|tx| async { provider.stream_turn(&ctx, tx).await.map(Some) })
        .await
        .ok()
        .flatten()
}

// Only a provider's explicit decline permits fallback. A sent request
// with an unusable response is an error, even when transport succeeded.
async fn collect_summary<F>(
    stream: impl FnOnce(mpsc::Sender<AgentEvent>) -> F,
) -> Result<Option<(String, Usage)>, String>
where
    F: std::future::Future<Output = Result<Option<Usage>, String>>,
{
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let collect = async move {
        let mut text = String::new();
        let mut failed = false;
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
                AgentEvent::Done { finish_reason, .. } => {
                    failed |= finish_reason != FinishReason::Stop;
                }
                AgentEvent::Error { .. } | AgentEvent::ToolCall { .. } => failed = true,
                _ => {}
            }
        }
        (text, failed)
    };

    let (result, (text, failed)) = tokio::join!(stream(tx), collect);
    let Some(usage) = result? else {
        return Ok(None);
    };
    let text = text.trim();
    if failed || text.is_empty() {
        return Err("provider returned no usable summary".into());
    }
    Ok(Some((text.to_string(), usage)))
}

/// Marker prefix that identifies a compaction-generated summary
/// message inserted at the head of the context. `compact()` uses this
/// to detect a prior summary on second and later passes and feed it
/// into the UPDATE prompt for incremental compaction.
pub(crate) const PRIOR_SUMMARY_PREFIX: &str = "[Prior conversation summary]\n\n";

/// Begin/end markers framing the structured checkpoint block the
/// summarizer emits (one per pass). The block is what
/// [`WorkCheckpoint::parse_block`] parses; the free-form prose around it
/// still travels for the model's continuity.
pub(crate) const CHECKPOINT_BEGIN: &str =
    "[Work checkpoint — model-generated summary, not authoritative; original history wins on conflict]\n```";
pub(crate) const CHECKPOINT_END: &str =
    "```\n\nContinue from this checkpoint. Older detail is still in session history (use session_recall to look it up).";

/// Personality header inside the periodic-table block: fixed key fields
/// the model is told to fill (count prefixes optional).
pub(crate) const PERIODIC_HEADER: &str = "## Working state (periodic table — fill key fields)";

/// One-command resume instruction the appended block ends with.
pub(crate) const RESUME_INSTRUCTION: &str = "Resume from this checkpoint.";

/// Server-rendered checkpoint + resume instruction for the periodic-table
/// family: the structured block is machine-checkable (field lines +
/// evidence anchor), the instruction never varies. Used when no prior
/// summary exists to merge into; with one, the free-form merged text
/// already carries the same information (the UPDATE prompt's rules keep
/// it), so the periodic block is skipped to avoid doubling the context.
/// Kept for the deferred checkpoint-append path.
#[allow(dead_code)]
pub(crate) fn periodic_checkpoint_block(cp: &WorkCheckpoint) -> String {
    format!(
        "{PERIODIC_HEADER}\n{CHECKPOINT_BEGIN}\n{}\n{CHECKPOINT_END}\n{RESUME_INSTRUCTION}",
        cp.render_periodic()
    )
}

/// Brief file of a delegated worker whose dispatch plan and step delivery
/// instruction must survive every compaction. Set once per worker process by
/// `--brief` runs; unset everywhere else.
static PINNED_BRIEF: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

/// Pin the worker's brief: every later compaction re-reads it (and the
/// `plan.json` beside it) and appends the plan block to the summary, whatever
/// the summary says (or fails to say).
pub fn set_pinned_brief(path: Option<std::path::PathBuf>) {
    *PINNED_BRIEF.lock().unwrap_or_else(|p| p.into_inner()) = path;
}

fn pinned_context() -> Option<String> {
    let path = PINNED_BRIEF
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()?;
    crate::agent::brief::pinned_context(&path)
}

/// Separator between a summary body and the pinned block appended to it.
fn pin_separator() -> String {
    format!("\n\n{}", crate::agent::brief::PINNED_HEADER)
}

/// Drop a previously appended pinned block from a summary, so it is
/// neither fed back to the summariser nor duplicated on the next pass.
pub(crate) fn strip_pin(summary: &str) -> &str {
    match summary.find(&pin_separator()) {
        Some(i) => &summary[..i],
        None => summary,
    }
}

/// If the first context message is a `[Prior conversation summary]`,
/// return its body without the marker or pinned block.
fn extract_prior_summary(messages: &[ContextMessage]) -> Option<String> {
    let ContextMessage::User { content, .. } = messages.first()? else {
        return None;
    };
    let ContentBlock::Text { text } = content.first()? else {
        return None;
    };
    text.strip_prefix(PRIOR_SUMMARY_PREFIX)
        .map(|s| {
            s.strip_prefix(crate::agent::checkpoint::MODEL_SUMMARY_NOTICE)
                .unwrap_or(s)
        })
        .map(|s| strip_pin(s).to_string())
}

/// Compact `ctx` in place: summarize the head, keep the tail.
/// Returns `Some(CompactionResult)` if anything was compacted, `None`
/// if no boundary was found or summarization failed. `ctx` is unchanged
/// on `None`.
///
/// On the first pass, the whole head range is summarized fresh. On
/// subsequent passes, the prior "[Prior conversation summary]" message
/// is detected and passed as `previous_summary` so the LLM MERGES the
/// new range into the existing summary rather than starting over.
/// Matches PI's `runSessionCompaction` update path.
///
/// When a pinned context is set (see [`set_pinned_brief`]) it is appended
/// to the summary after the model has written it, so the plan is never
/// at the mercy of the summary.
pub async fn compact(ctx: &mut Context, provider: &dyn Provider) -> Option<CompactionResult> {
    compact_with_pin(ctx, provider, pinned_context().as_deref()).await
}

/// Rebuild the presentation context without touching raw history. The
/// provider may reuse the observed prefix for the summary request only.
pub(crate) async fn compact_with_pin(
    ctx: &mut Context,
    provider: &dyn Provider,
    pin: Option<&str>,
) -> Option<CompactionResult> {
    let chars_before = ctx.estimate_chars();
    let cut = find_compact_boundary(&ctx.messages, KEEP_RECENT_TOKENS)?;

    // Detect a prior summary at position 0 so we can drive incremental
    // merge. If present, the messages being summarized are 1..cut
    // (skipping the summary itself); the prior text is fed as context
    // rather than re-summarized.
    let prior = extract_prior_summary(&ctx.messages);
    let structure_hint = if prior.is_some() {
        String::new()
    } else {
        format!(
            "\n\n{PERIODIC_HEADER}: goal, constraints (include rejected options), progress, next steps, \
            critical context. Fill the key fields:\n{CHECKPOINT_BEGIN}\n- goal: \n- constraint: \n- done: \n- in_progress: \n- next_step_1: \n- evidence_entries: <session entry numbers>\n{CHECKPOINT_END}"
        )
    };

    let system = if prior.is_some() {
        SUMMARIZER_UPDATE_SYSTEM
    } else {
        SUMMARIZER_SYSTEM
    };
    // Wire message counts differ between protocols, so do not try to
    // describe the cut in the prompt. The retained tail may also appear
    // in the summary; it is never removed from the candidate.
    let instruction = format!(
        "Summarize the entire conversation above, excluding this instruction. \
         If present, use the leading prior conversation summary as the previous summary.\n\n{system}{structure_hint}"
    );
    let appended = collect_summary(|tx| provider.stream_prefix_append(ctx, &instruction, tx))
        .await
        .ok()?;
    let same_prefix_path = appended.is_some();
    let (summary, usage) = match appended {
        Some(summary) => summary,
        None => {
            let transcript = ctx.flatten_range(usize::from(prior.is_some()), cut);
            summarize_via_provider_with_hint(
                provider,
                &transcript,
                prior.as_deref(),
                structure_hint,
            )
            .await?
        }
    };
    // The pin rides inside the summary text, so the session's Compaction
    // entry carries it too and a resumed session replays it.
    let summary = match pin {
        Some(pin) => format!("{summary}{}\n{}", pin_separator(), pin_body(pin)),
        None => summary,
    };
    // Parse for bookkeeping; a degraded parse keeps the free
    // text — it still travels and the raw history keeps everything.
    let checkpoint = WorkCheckpoint::parse_block(&summary);

    // Build with the same boundary used for the transcript. Until the
    // single assignment below, the live context has not been modified.
    let mut candidate = Context {
        system: ctx.system.clone(),
        tools: ctx.tools.clone(),
        thinking: ctx.thinking,
        messages: Vec::with_capacity(ctx.messages.len() - cut + 1),
    };
    candidate.messages.push(ContextMessage::User {
        content: vec![ContentBlock::Text {
            text: format!("{PRIOR_SUMMARY_PREFIX}{summary}"),
        }],
    });
    candidate.messages.extend_from_slice(&ctx.messages[cut..]);
    let result = CompactionResult {
        summary,
        replaced_count: cut,
        used_llm: true,
        chars_before,
        chars_after: candidate.estimate_chars(),
        usage: Some(usage),
        same_prefix_path,
        checkpoint_complete: checkpoint.is_complete(),
        constraint_count: checkpoint.constraint_count(),
        replaced_raw_messages: cut,
    };
    crate::agent::compact_progress::rebuilding();
    *ctx = candidate;
    Some(result)
}

/// The pin without its own header line (the separator already carries it).
fn pin_body(pin: &str) -> &str {
    let rest = pin
        .strip_prefix(crate::agent::brief::PINNED_HEADER)
        .unwrap_or(pin);
    rest.trim_start_matches('\n')
}

#[cfg(test)]
mod tests;
