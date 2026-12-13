//! Session loading and the session lifecycle hooks of [`Agent`].

use super::*;

impl Agent {
    /// Reconstruct an Agent from an existing session JSONL file.
    /// Replays message entries into the Context so a new turn can build
    /// on prior history. Used by `--continue` and the v0.6 multi-turn
    /// TUI.
    pub fn load_session(session_path: &Path, cwd: &Path) -> Result<Self, AgentError> {
        use crate::agent::context::{
            AssistantBlock, ContentBlock, ContextMessage, ToolCallBlock,
        };
        let (header, entries) = crate::session::read_session(session_path)?;
        // Timeline: a child resuming an existing transcript continues the
        // `call` ordinal above the `tool_call` entries already in it, so a
        // span's `call` still indexes the right call (design §1.2, §5.3).
        // A no-op outside a worker.
        if let Ok(base) = u32::try_from(
            entries
                .iter()
                .filter(|entry| matches!(entry, SessionEntry::ToolCall { .. }))
                .count(),
        ) {
            crate::agent::worker_timeline::set_call_base(base);
        }
        let mut context = Context::default();

        // Assistant turns are written to the JSONL in split form:
        //   Message(assistant, text)? then ToolCall* then ToolResult*
        // Anthropic requires a single Assistant message per turn that
        // holds the text AND the tool_use blocks together, so on replay
        // we hold the assistant "open" and merge ToolCall entries into
        // it before flushing. Anything else (User / Tool result /
        // Compaction / BranchSummary) closes the pending block.
        let mut pending: Option<Vec<AssistantBlock>> = None;
        let flush = |pending: &mut Option<Vec<AssistantBlock>>, context: &mut Context| {
            if let Some(blocks) = pending.take() {
                if !blocks.is_empty() {
                    context
                        .messages
                        .push(ContextMessage::Assistant { content: blocks });
                }
            }
        };

        for entry in entries {
            match entry {
                SessionEntry::Message { role, content, .. } => match role.as_str() {
                    "user" => {
                        flush(&mut pending, &mut context);
                        context.push_user_text(content);
                    }
                    "assistant" => {
                        flush(&mut pending, &mut context);
                        pending = Some(vec![AssistantBlock::Text { text: content }]);
                    }
                    _ => {}
                },
                SessionEntry::ToolCall {
                    id,
                    tool_name,
                    arguments,
                    ..
                } => {
                    let blocks = pending.get_or_insert_with(Vec::new);
                    blocks.push(AssistantBlock::ToolCall {
                        call: ToolCallBlock {
                            id,
                            name: tool_name,
                            arguments,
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
                    flush(&mut pending, &mut context);
                    context.push_tool_result_with_images(
                        tool_call_id,
                        content,
                        is_error,
                        images,
                    );
                }
                SessionEntry::Compaction {
                    summary,
                    replaced_count,
                    ..
                } => {
                    flush(&mut pending, &mut context);
                    // On replay: the first N messages we've pushed so far
                    // are the ones that were summarized. Drop them and
                    // insert the summary at index 0 so the surviving tail
                    // stays in order.
                    let n = replaced_count.min(context.messages.len());
                    context.messages.drain(0..n);
                    let summary_msg = ContextMessage::User {
                        content: vec![ContentBlock::Text {
                            text: format!("[Prior conversation summary]\n\n{summary}"),
                        }],
                    };
                    context.messages.insert(0, summary_msg);
                }
                SessionEntry::BranchSummary { summary, .. } => {
                    flush(&mut pending, &mut context);
                    // Written by the fork picker's "Summarize branch"
                    // action to carry over what happened on the branch
                    // we abandoned. Replayed at its position (in order),
                    // NOT dropped/inserted like Compaction — it belongs
                    // where the user placed it in the new branch.
                    context.push_user_text(format!(
                        "[Branch summary from the abandoned line of \
                        history]\n\n{summary}"
                    ));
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
        flush(&mut pending, &mut context);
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
        self.event_subscribers.deliver_with(HookEvent::SessionStart, || {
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
        self.event_subscribers.deliver_with(HookEvent::SessionShutdown, || {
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
