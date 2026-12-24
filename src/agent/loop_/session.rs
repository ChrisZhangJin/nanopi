//! Session loading and the session lifecycle hooks of [`Agent`].

use super::*;

use crate::agent::checkpoint::CheckpointSource;
use crate::agent::context::{AssistantBlock, ContextMessage, ToolCallBlock};
use std::collections::BTreeSet;

/// Session line numbers of original records before the retained tail.
/// Include the evidence already represented by earlier summaries.
pub(super) fn checkpoint_evidence(entries: &[(u64, SessionEntry)], cut: u64) -> BTreeSet<u64> {
    entries
        .iter()
        .take_while(|(line, _)| *line < cut)
        .filter_map(|(line, entry)| {
            matches!(
                entry,
                SessionEntry::Message { .. }
                    | SessionEntry::ToolCall { .. }
                    | SessionEntry::ToolResult { .. }
            )
            .then_some(*line)
        })
        .collect()
}

/// Replay the presentation along with each message's originating line.
/// Synthetic summaries have no raw line, so cannot be kept-tail anchors.
pub(super) fn replay_session(entries: &[(u64, SessionEntry)]) -> (Context, Vec<Option<u64>>) {
    let mut context = Context::default();
    let mut lines = Vec::new();

    // Assistant turns are written to the JSONL in split form:
    //   Message(assistant, text)? then ToolCall* then ToolResult*
    // Anthropic requires a single Assistant message per turn that
    // holds the text AND the tool_use blocks together, so on replay
    // we hold the assistant "open" and merge ToolCall entries into
    // it before flushing. Anything else (User / Tool result /
    // Compaction / BranchSummary) closes the pending block.
    let mut pending: Option<(u64, Vec<AssistantBlock>)> = None;
    let flush = |pending: &mut Option<(u64, Vec<AssistantBlock>)>,
                 context: &mut Context,
                 lines: &mut Vec<Option<u64>>| {
        if let Some((line, blocks)) = pending.take() {
            context
                .messages
                .push(ContextMessage::Assistant { content: blocks });
            lines.push(Some(line));
        }
    };

    for (index, (line, entry)) in entries.iter().enumerate() {
        match entry {
            SessionEntry::Message { role, content, .. } => match role.as_str() {
                "user" => {
                    flush(&mut pending, &mut context, &mut lines);
                    context.push_user_text(content);
                    lines.push(Some(*line));
                }
                "assistant" => {
                    flush(&mut pending, &mut context, &mut lines);
                    pending = Some((
                        *line,
                        vec![AssistantBlock::Text {
                            text: content.clone(),
                        }],
                    ));
                }
                _ => {}
            },
            SessionEntry::ToolCall {
                id,
                tool_name,
                arguments,
                ..
            } => {
                let (_, blocks) = pending.get_or_insert_with(|| (*line, Vec::new()));
                blocks.push(AssistantBlock::ToolCall {
                    call: ToolCallBlock {
                        id: id.clone(),
                        name: tool_name.clone(),
                        arguments: arguments.clone(),
                    },
                });
            }
            SessionEntry::ToolResult {
                tool_call_id,
                content,
                is_error,
                images,
                ..
            } => {
                flush(&mut pending, &mut context, &mut lines);
                context.push_tool_result_with_images(
                    tool_call_id,
                    content,
                    *is_error,
                    images.clone(),
                );
                lines.push(Some(*line));
            }
            SessionEntry::Compaction {
                summary,
                replaced_count,
                ..
            } => {
                flush(&mut pending, &mut context, &mut lines);
                let n = (*replaced_count).min(context.messages.len());
                replace_head(
                    &mut context,
                    &mut lines,
                    n,
                    format!("{}{summary}", crate::agent::compact::PRIOR_SUMMARY_PREFIX),
                );
            }
            SessionEntry::Checkpoint {
                cut_index,
                replaced_count,
                payload: Some(payload),
                ..
            } => {
                // Validate before flushing: an inert marker must not split
                // an assistant message from its tool calls.
                if *replaced_count == 0
                    || payload.summary.trim().is_empty()
                    || payload.state.source != Some(CheckpointSource::ModelSummary)
                    || payload.state.original_message_refs.is_empty()
                    || payload.state.original_message_refs
                        != checkpoint_evidence(&entries[..index], *cut_index)
                {
                    continue;
                }
                let cut = lines
                    .iter()
                    .position(|origin| *origin == Some(*cut_index))
                    .filter(|&i| !matches!(context.messages[i], ContextMessage::Tool { .. }))
                    .or_else(|| {
                        pending
                            .as_ref()
                            .filter(|(line, _)| line == cut_index)
                            .map(|_| lines.len())
                    });
                if let Some(cut) = cut.filter(|&i| i > 0) {
                    flush(&mut pending, &mut context, &mut lines);
                    replace_head(&mut context, &mut lines, cut, payload.presentation());
                }
            }
            SessionEntry::BranchSummary { summary, .. } => {
                flush(&mut pending, &mut context, &mut lines);
                // Written by the fork picker's "Summarize branch"
                // action to carry over what happened on the branch
                // we abandoned. Replayed at its position (in order),
                // NOT dropped/inserted like Compaction — it belongs
                // where the user placed it in the new branch.
                context.push_user_text(format!(
                    "[Branch summary from the abandoned line of \
                        history]\n\n{summary}"
                ));
                lines.push(Some(*line));
            }
            SessionEntry::ThinkingChange { to, .. } => match to {
                None => context.thinking = None,
                Some(level) => {
                    if let Ok(level) = level.parse() {
                        context.thinking = Some(level);
                    }
                }
            },
            _ => {}
        }
    }
    flush(&mut pending, &mut context, &mut lines);
    (context, lines)
}

/// Rough size of a transcript as the next model will read it (tokens), and
/// whether it carries images.
pub(crate) fn transcript_needs(entries: &[session::SessionEntry]) -> (u64, bool) {
    let numbered: Vec<_> = (2u64..).zip(entries.iter().cloned()).collect();
    let (context, _) = replay_session(&numbered);
    let images = context
        .messages
        .iter()
        .map(|m| match m {
            ContextMessage::Tool { images, .. } => images.len() as u64,
            _ => 0,
        })
        .sum::<u64>();
    (
        (context.estimate_chars() as u64).div_ceil(4) + images * 1_600,
        images > 0,
    )
}

fn replace_head(context: &mut Context, lines: &mut Vec<Option<u64>>, cut: usize, summary: String) {
    use crate::agent::context::ContentBlock;
    context.messages.splice(
        ..cut,
        [ContextMessage::User {
            content: vec![ContentBlock::Text { text: summary }],
        }],
    );
    lines.splice(..cut, [None]);
}

impl Agent {
    /// Reconstruct the provider-facing context from the session JSONL.
    pub fn load_session(session_path: &Path, cwd: &Path) -> Result<Self, AgentError> {
        let (header, entries) = session::read_numbered_session(session_path)?;
        // Keep worker timeline call ordinals based on all raw calls.
        if let Ok(base) = u32::try_from(
            entries
                .iter()
                .filter(|(_, entry)| matches!(entry, SessionEntry::ToolCall { .. }))
                .count(),
        ) {
            crate::agent::worker_timeline::set_call_base(base);
        }
        let (mut context, _) = replay_session(&entries);
        let mut compact_gate = crate::agent::loop_::compact_gate::CompactGate::new();
        // ISSUE #5: an idle pass already considered (committed, failed or
        // cancelled) this version before the restart; do not re-request.
        compact_gate.restore_idle(
            session::last_idle_compact_version(entries.iter().map(|(_, e)| e)),
            session::last_local_activity(entries.iter().map(|(_, e)| e)),
        );
        repair_orphaned_tool_calls(&mut context);
        note_if_session_ended_mid_turn(&context);
        Ok(Self {
            context,
            provider: Box::new(OpenAiProvider::new("", "", "")),
            registry: ToolRegistry::standard(),
            session_path: session_path.to_path_buf(),
            session_id: header.id,
            cwd: cwd.to_path_buf(),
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
            // Populated by `hydrate_resumed`, which is what loads the
            // plugins — `load_session` only replays JSONL and knows
            // nothing about config.
            plugin_commands: Vec::new(),
            plugin_grants: Vec::new(),
            event_subscribers: Default::default(),
            prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
            // `None`, and `hydrate_resumed` composes it. The session
            // file records messages and tool calls only, never the
            // system prompt, so there is nothing to restore here — and
            // that absence is precisely what makes deriving
            // `context.system` safe: a plugin's contribution cannot
            // reach the transcript and bake itself into every later
            // `--continue`.
            system_base: None,
            compact_gate,
            // `read_numbered_session` replays `PersonalityChange`
            // entries into the header, so a resumed session loads with
            // the value in force when it was last used. Old sessions
            // (and fresh ones) have no switch yet: unset.
            personality: header.personality,
        })
    }

    /// Fire all `session_start` hooks. Advisory — outcome is not enforced.
    /// Call once, after Agent construction, before the first turn.
    ///
    /// `reason` is the session-start vocabulary: `startup|new|resume|fork|
    /// import`. Diverges from PI (which has no `import`) because nanopi
    /// supports importing a session from an external source; matches PI's
    /// `startup|new|resume|fork` otherwise.
    ///
    /// v0.9.1 fix: honors `--no-hooks` — previously session lifecycle
    /// hooks leaked through the emergency switch because only the
    /// tool-facing sites gated on `hooks_active()`.
    pub async fn fire_session_start(&self, reason: &str) {
        if !self.permission.hooks_active() {
            return;
        }
        let arguments = serde_json::json!({"reason": reason});
        run_session_hooks(
            &self.hooks.session_start,
            HookEvent::SessionStart,
            arguments.clone(),
            &self.session_id.to_string(),
            &self.session_id.to_string(),
            &self.cwd,
        )
        .await;
        let session_id = self.session_id.to_string();
        let cwd = self.cwd.clone();
        self.event_subscribers
            .deliver_with(HookEvent::SessionStart, || {
                event_payload_json(
                    HookEvent::SessionStart,
                    None,
                    None,
                    &arguments,
                    &cwd,
                    Some(&session_id),
                )
            })
            .await;
    }

    /// Fire all `session_shutdown` hooks. Advisory. Call before the process
    /// exits (or before Agent is dropped in the interactive loop).
    ///
    /// `reason` is the session-shutdown vocabulary: `quit|new|resume|fork|
    /// import`. Diverges from PI (which has no `reload` and no `import`)
    /// — nanopi has no `reload` reason, and adds `import` for the same
    /// reason as `fire_session_start`.
    ///
    /// See `fire_session_start` for the `--no-hooks` note.
    pub async fn fire_session_shutdown(&self, reason: &str) {
        if !self.permission.hooks_active() {
            return;
        }
        let arguments = serde_json::json!({"reason": reason});
        run_session_hooks(
            &self.hooks.session_shutdown,
            HookEvent::SessionShutdown,
            arguments.clone(),
            &self.session_id.to_string(),
            &self.session_id.to_string(),
            &self.cwd,
        )
        .await;
        let session_id = self.session_id.to_string();
        let cwd = self.cwd.clone();
        self.event_subscribers
            .deliver_with(HookEvent::SessionShutdown, || {
                event_payload_json(
                    HookEvent::SessionShutdown,
                    None,
                    None,
                    &arguments,
                    &cwd,
                    Some(&session_id),
                )
            })
            .await;
    }
}
