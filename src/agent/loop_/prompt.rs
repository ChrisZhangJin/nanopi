//! Prompt preparation for a turn (`prepare_prompt`).

use super::*;

impl Agent {
    /// Build the prompt this turn submits: BeforeAgentStart, then the Input
    /// hook, then `/skill:name` expansion — each may rewrite what the next
    /// one sees, and any of them may end the turn outright.
    pub(super) async fn prepare_prompt(
        &mut self,
        user_msg: &str,
        chat: Option<&ChatCommit>,
        tx: &mpsc::Sender<AgentEvent>,
        withdrawn: impl Fn() -> bool,
    ) -> Result<PromptPlan, AgentError> {
        // ── BeforeAgentStart hook (v0.11.0; mirrors PI's before_agent_start) ─
        // Fires once per turn, after compaction + turn-count bump but
        // BEFORE the user message enters context. The only new lifecycle
        // hook that supports Block (early return) and Transform (rewrite
        // the prompt); the others are advisory.
        // matcher applies to the turn_count string so users can scope
        // audit hooks (e.g. "^1$" to log only the first turn).
        //
        // A rewritten prompt lands in `pre_start_msg` rather than being
        // applied directly: `effective_msg` is only born below, and
        // seeding it from here is what makes the two prompt hooks chain
        // — BeforeAgentStart's output is Input's input.
        let mut pre_start_msg: Option<String> = None;
        if self.permission.hooks_active() {
            let turn_label = self.turn_count.to_string();
            let arguments = serde_json::json!({
                "turn_count": self.turn_count,
                "prompt": user_msg,
            });
            // A Block is stashed rather than returned from inside the
            // match, so the WASM delivery below still runs. Observe-only
            // subscribers must not have a blind spot exactly where a
            // shell hook refuses something — an audit plugin cares most
            // about the refused turns. Matches what the
            // ToolExecutionStart site does with its own block.
            let mut blocked: Option<String> = None;
            if !self.hooks.before_agent_start.is_empty() {
                let (outcome, new_args) = run_hooks_boxed(
                    &self.hooks.before_agent_start,
                    HookEvent::BeforeAgentStart,
                    &turn_label,
                    None,
                    arguments.clone(),
                    &self.cwd,
                    Some(&self.session_id.to_string()),
                )
                .await;
                match outcome {
                    HookOutcome::Block { reason } => {
                        blocked = Some(reason);
                    }
                    HookOutcome::Transform { new_arguments } => {
                        // Only the `prompt` key is honored — the payload
                        // also carries `turn_count`, which is ours, not the
                        // hook's, to rewrite.
                        if let Some(v) = new_arguments.get("prompt").and_then(|v| v.as_str()) {
                            pre_start_msg = Some(v.to_string());
                        }
                    }
                    HookOutcome::Allow => {
                        // `run_hooks` folds transforms into its accumulated
                        // args and still reports Allow when no hook blocked,
                        // so a rewrite usually arrives here rather than in
                        // the Transform arm. Same fallback the Input hook
                        // uses; compare against `user_msg` so an unchanged
                        // echo doesn't count as a rewrite.
                        if let Some(v) = new_args
                            .as_ref()
                            .and_then(|a| a.get("prompt"))
                            .and_then(|v| v.as_str())
                        {
                            if v != user_msg {
                                pre_start_msg = Some(v.to_string());
                            }
                        }
                    }
                }
            }
            let session_id = self.session_id.to_string();
            let cwd = self.cwd.clone();
            deliver_boxed(&self.event_subscribers, HookEvent::BeforeAgentStart, || {
                event_payload_json(
                    HookEvent::BeforeAgentStart,
                    Some(&turn_label),
                    None,
                    &arguments,
                    &cwd,
                    Some(&session_id),
                )
            })
            .await;
            if let Some(reason) = blocked {
                let marker = format!("[BeforeAgentStart hook blocked the turn: {reason}]");
                let _ = tx
                    .send(AgentEvent::Error {
                        error: marker.clone(),
                    })
                    .await;
                return Ok(PromptPlan::Stop(marker));
            }
        }

        // ── Input hook (mirrors PI's beforeUserMessage) ────
        // Allow user hooks to inspect / transform the raw prompt before
        // any skill-command expansion, and to block outright. Same
        // Allow/Block/Transform semantics as tool_execution_start hooks;
        // Block aborts the turn with a synthetic assistant marker so the
        // user sees why. Transform mutates the prompt in place.
        if withdrawn() {
            return Ok(PromptPlan::Stop(String::new()));
        }
        let mut effective_msg = pre_start_msg.unwrap_or_else(|| user_msg.to_string());
        if self.permission.hooks_active() {
            // Pre-transform arguments — shared byte-for-byte by the
            // shell-hook call and the WASM delivery below, per §4.1.
            let arguments = serde_json::json!({ "prompt": effective_msg });
            // Stashed, not returned from inside the match — same
            // reasoning as the BeforeAgentStart site above: an
            // observe-only subscriber must still see a prompt that a
            // shell hook refused.
            let mut blocked: Option<String> = None;
            if !self.hooks.input.is_empty() {
                let (outcome, new_args) = run_hooks_boxed(
                    &self.hooks.input,
                    HookEvent::Input,
                    // No tool name here, so `matcher` is tested against ""
                    // — only `*` (or an omitted matcher) can ever match.
                    // This is `MatcherSubject::Nothing`, and since T2.7 a
                    // config that puts a real regex here is a load-time
                    // error rather than a hook that silently never fires
                    // (`hook::validate_hooks`). Anything reaching here
                    // therefore has `*`.
                    "",
                    None,
                    arguments.clone(),
                    &self.cwd,
                    Some(&self.session_id.to_string()),
                )
                .await;
                match outcome {
                    HookOutcome::Block { reason } => {
                        blocked = Some(reason);
                    }
                    HookOutcome::Transform { new_arguments } => {
                        if let Some(v) = new_arguments.get("prompt").and_then(|v| v.as_str()) {
                            effective_msg = v.to_string();
                        }
                    }
                    HookOutcome::Allow => {
                        if let Some(v) = new_args
                            .as_ref()
                            .and_then(|a| a.get("prompt"))
                            .and_then(|v| v.as_str())
                        {
                            if v != effective_msg {
                                effective_msg = v.to_string();
                            }
                        }
                    }
                }
            }
            let session_id = self.session_id.to_string();
            let cwd = self.cwd.clone();
            deliver_boxed(&self.event_subscribers, HookEvent::Input, || {
                event_payload_json(
                    HookEvent::Input,
                    Some(""),
                    None,
                    &arguments,
                    &cwd,
                    Some(&session_id),
                )
            })
            .await;
            if let Some(reason) = blocked {
                // NOT bracketed: both renderers wrap `AgentEvent::Error`
                // in `[error: …]` themselves, so a self-bracketing
                // message came out as
                // `[error: [Input hook blocked the prompt: …]]`.
                //
                // And it says whose decision this was. A prompt refused
                // by the user's own `[[hooks.input]]` entry is a policy
                // outcome, not a malfunction — the bare
                // `Input hook blocked the prompt` under a red `error:`
                // reads like nanopi broke, which is the same confusion
                // the tool-block message was reworded to avoid.
                let notice = format!(
                    "your `input` hook refused this prompt (policy, not a \
                     failure) — {reason}"
                );
                let _ = tx
                    .send(AgentEvent::Error {
                        error: notice.clone(),
                    })
                    .await;
                // The returned text stands alone in `--output json` and
                // in the session record, so it carries the same prose
                // rather than a bracketed marker.
                return Ok(PromptPlan::Stop(notice));
            }
        }

        // ── /skill:name expansion (mirrors PI's _expandSkillCommand) ──
        // Runs AFTER the Input hook so a hook that rewrites
        // the prompt into a /skill: call still triggers expansion.
        // Emits SkillInvocation so the TUI can render its own card.
        if withdrawn() {
            return Ok(PromptPlan::Stop(String::new()));
        }
        let mut skill: Option<(AgentEvent, SessionEntry)> = None;
        if let Some(expansion) = crate::resources::expand_skill_command_in(
            &effective_msg,
            &self.skills,
            self.system_base.as_deref(),
        ) {
            let event = AgentEvent::SkillInvocation {
                name: expansion.name.clone(),
                location: expansion.location.display().to_string(),
                base_dir: expansion.base_dir.display().to_string(),
                body: expansion.body.clone(),
                user_message: expansion.user_args.clone(),
            };
            let entry = SessionEntry::SkillInvocation {
                id: uuid::v7().to_string(),
                timestamp: time::now_iso8601(),
                name: expansion.name,
                location: expansion.location.display().to_string(),
                base_dir: expansion.base_dir.display().to_string(),
                body: expansion.body,
                user_message: expansion.user_args,
            };
            if chat.is_some() {
                skill = Some((event, entry));
            } else {
                let _ = tx.send(event).await;
                // Keep the original replay order for explicit /skill turns.
                session::append_entry(&self.session_path, &entry)?;
            }
            effective_msg = expansion.expanded_text;
        }
        Ok(PromptPlan::Submit {
            effective_msg,
            skill,
        })
    }
}
