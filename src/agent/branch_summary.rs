//! Summarize a session branch (the tail of history that got cut off
//! when the user forked backward to an earlier point) via one LLM
//! call.
//!
//! Mirrors PI's `generateBranchSummary` (see
//! `packages/coding-agent/src/core/compaction/branch-summarization.ts`).
//! Ships as a small module rather than folding into `agent::compact`
//! because the framing prompt is different: compaction summarizes
//! "the conversation so far", branch summary summarizes "an
//! abandoned line of work" and its output is meant to be read by
//! the user as much as by the model.

use tokio::sync::mpsc;

use crate::agent::context::{ContentBlock, Context, ContextMessage};
use crate::agent::loop_::Provider;
use crate::event::AgentEvent;
use crate::session::SessionEntry;

/// Default system prompt when the user picks "Summarize" (no custom
/// instructions). Aimed at leaving a useful pointer in the new
/// branch for future turns.
const DEFAULT_SUMMARIZER_SYSTEM: &str = "You summarize an abandoned branch of a coding conversation so the user can pick up the thread later. Cover: what the user was trying to do, what was tried, what worked, what didn't, files/functions touched, and any open questions or pending TODOs. Aim for 200-400 words. Output only the summary — no preamble.";

/// Flatten a slice of SessionEntries into a plaintext transcript.
/// Format is intentionally close to `Context::flatten_range`'s so the
/// model gets the same shape it saw during the original turns.
fn flatten_entries(entries: &[SessionEntry]) -> String {
    let mut out = String::new();
    for e in entries {
        match e {
            SessionEntry::Message { role, content, .. } => {
                let tag = match role.as_str() {
                    "user" => "USER",
                    "assistant" => "ASSISTANT",
                    other => other,
                };
                out.push_str(&format!("{tag}: {content}\n\n"));
            }
            SessionEntry::ToolCall {
                tool_name,
                arguments,
                ..
            } => {
                let args_line = arguments.to_string();
                let trimmed: String = args_line.chars().take(500).collect();
                out.push_str(&format!("[tool_call {tool_name}] {trimmed}\n"));
            }
            SessionEntry::ToolResult {
                content, is_error, ..
            } => {
                let tag = if *is_error {
                    "tool_error"
                } else {
                    "tool_result"
                };
                let trimmed: String = content.chars().take(500).collect();
                out.push_str(&format!("[{tag}] {trimmed}\n\n"));
            }
            SessionEntry::Compaction { summary, .. } => {
                out.push_str(&format!("[earlier summary] {summary}\n\n"));
            }
            SessionEntry::BranchSummary { summary, .. } => {
                out.push_str(&format!("[branch summary] {summary}\n\n"));
            }
            SessionEntry::SkillInvocation {
                name, user_message, ..
            } => {
                let extra = user_message.as_deref().unwrap_or("");
                out.push_str(&format!("[skill {name}] {extra}\n\n"));
            }
            // Neither is conversation content: a branch summary is
            // about what was discussed, not about knob positions.
            SessionEntry::Header { .. }
            | SessionEntry::ModelChange { .. }
            | SessionEntry::ThinkingChange { .. }
            | SessionEntry::PersonalityChange { .. }
            | SessionEntry::QuitState { .. }
            | SessionEntry::IdleCompactAttempt { .. }
            | SessionEntry::Checkpoint { .. } => {}
        }
    }
    out
}

/// Ask `provider` to summarize `entries`. `custom_instructions`, when
/// Some, replaces the default system prompt entirely (matches PI's
/// `replaceInstructions` flag). Returns None on any provider error
/// or empty response — the caller can decide whether to fall back
/// to a placeholder or skip the summary insertion.
/// Summarize an abandoned branch.
///
/// `Ok(None)` means "nothing worth summarizing" — no entries, or the
/// model returned only whitespace. `Err` means the request itself
/// failed; the caller reports it and forks without a summary rather
/// than silently pretending there was nothing to say.
pub async fn summarize_branch(
    entries: &[SessionEntry],
    custom_instructions: Option<&str>,
    provider: &dyn Provider,
) -> Result<Option<String>, String> {
    if entries.is_empty() {
        return Ok(None);
    }
    let transcript = flatten_entries(entries);
    let system = custom_instructions.unwrap_or(DEFAULT_SUMMARIZER_SYSTEM);

    let ctx = Context {
        system: Some(system.to_string()),
        messages: vec![ContextMessage::User {
            content: vec![ContentBlock::Text { text: transcript }],
        }],
        thinking: None,
        tools: vec![],
    };

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let collect = tokio::spawn(async move {
        let mut text = String::new();
        while let Some(ev) = rx.recv().await {
            if let AgentEvent::TextDelta { text: t, .. } = ev {
                text.push_str(&t);
            }
        }
        text
    });

    let stream_res = provider.stream_turn(&ctx, tx).await;
    let text = collect
        .await
        .map_err(|e| format!("summarizer task failed: {e}"))?;
    stream_res?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_string()))
    }
}

#[cfg(test)]
mod tests;
