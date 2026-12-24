//! The provider/tool round loop of a turn (`run_iterations`).

use super::*;
use crate::agent::compact_metrics::{self as metrics, RoundMetrics};

// Some adapters report counts in Done; OpenAI may send a later usage chunk.
fn merge_round_usage(mut usage: Usage, early: Option<&Usage>) -> Usage {
    if let Some(early) = early {
        usage.input_tokens = usage.input_tokens.max(early.input_tokens);
        usage.output_tokens = usage.output_tokens.max(early.output_tokens);
        usage.cache_read_tokens = usage.cache_read_tokens.max(early.cache_read_tokens);
        usage.cache_write_tokens = usage.cache_write_tokens.max(early.cache_write_tokens);
        usage.cache_sample = usage.cache_sample.or(early.cache_sample);
    }
    usage
}

impl Agent {
    /// One worker-pause checkpoint inside `run_iterations`: wait while the
    /// worker is paused and, when it resumes with a brief, re-arm the steer
    /// channel on it. Returns `true` when the worker paused and resumed.
    async fn pause_point(
        &mut self,
        worker_pause: Option<&WorkerPause>,
        cancel: Option<&tokio_util::sync::CancellationToken>,
        steer_rx: &mut Option<mpsc::Receiver<SteerMessage>>,
    ) -> Result<bool, AgentError> {
        let Some(pause) = worker_pause else {
            return Ok(false);
        };
        match self.worker_pause_checkpoint(Some(pause), cancel).await? {
            Some(brief) => {
                *steer_rx = Some(pause.watch(&brief));
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// One turn's provider/tool rounds: stream a reply, run its tool calls,
    /// and repeat until the model stops, a limit bites, or the turn is
    /// withdrawn.
    ///
    /// Returns `true` when the turn ended inside the loop — `final_text`
    /// then already holds the text `run_turn_inner` returns.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_iterations(
        &mut self,
        effective_msg: String,
        chat: Option<&ChatCommit>,
        tx: &mpsc::Sender<AgentEvent>,
        cancel: Option<tokio_util::sync::CancellationToken>,
        steer_rx: &mut Option<mpsc::Receiver<SteerMessage>>,
        worker_pause: Option<&WorkerPause>,
        run_scoped: bool,
        token_budget: Option<u64>,
        max_turns: u32,
        final_text: &mut String,
        submission: &mut Option<ChatSubmission>,
        turn_tokens: &mut u64,
        follow_up_queue: &mut Vec<String>,
        mut continuation: Option<&mut Vec<RoundMetrics>>,
    ) -> Result<bool, AgentError> {
        let withdrawn = || chat.is_some_and(ChatCommit::withdrawn);
        // Tripwire for "stuck retrying the same failing tool_call" —
        // observed in the wild with minimax-M3 through an OpenAI-compat
        // gateway that streamed tool_calls with an empty `name` field:
        // every iteration got an "unknown tool: unknown" tool_result,
        // the model responded with the identical empty-name call, and
        // max_turns would let it burn ~50 rounds before quitting.
        // Break out after `STUCK_LIMIT` consecutive rounds where the
        // tool_call fingerprints match AND every call errored. Args
        // are stringified so `{"command":"ls"}` compares byte-for-byte
        // regardless of internal Value ordering.
        const STUCK_LIMIT: u32 = 3;
        let mut stuck_streak: u32 = 0;
        let mut last_error_sig: Option<Vec<(String, String)>> = None;
        for iteration_idx in 0..max_turns {
            self.pause_point(worker_pause, cancel.as_ref(), steer_rx)
                .await?;
            if run_scoped {
                self.limits.run_turns = self.limits.run_turns.saturating_add(1);
            }
            // If a cancel token was provided, bail before starting a new
            // LLM turn. The user's accumulated context is preserved.
            if let Some(ct) = cancel.as_ref() {
                if ct.is_cancelled() {
                    self.drain_steer_to_follow_ups(steer_rx, &mut *follow_up_queue);
                    return Ok(true);
                }
            }

            // ── Steer pump (v0.11.0) ───────────────────────────────
            // Drain any pending `SteerMessage::Steering` messages
            // from the channel and push them as fresh user messages
            // into context so the next LLM call sees them. `FollowUp`
            // messages are queued — they fire after the turn ends.
            // `try_recv` is non-blocking so the agent loop never
            // stalls waiting for user input.
            if let Some(rx) = steer_rx.as_mut().filter(|_| submission.is_none()) {
                loop {
                    match rx.try_recv() {
                        Ok(SteerMessage::Steering { text }) => {
                            self.context.push_user_text(text.clone());
                            let _ = session::append_entry(
                                &self.session_path,
                                &SessionEntry::Message {
                                    id: uuid::v7().to_string(),
                                    timestamp: time::now_iso8601(),
                                    role: "user".into(),
                                    content: text,
                                    model: None,
                                    origin: Some("auto".into()),
                                },
                            );
                        }
                        Ok(SteerMessage::FollowUp { text }) => {
                            follow_up_queue.push(text);
                        }
                        // A manual steer: the text lives in the ledger,
                        // not the channel. Taking it is the ONE
                        // consumption point — it happens under the
                        // ledger's lock, so if the user pressed ↑
                        // first, `take` returns `None`, the message is
                        // back in the editor, and the turn uses
                        // nothing (no context entry, no session line,
                        // no echo). On a hit, the text goes into
                        // context and the session exactly like a
                        // `Steering` message, and `SteerTaken` tells
                        // the TUI to show it in scrollback once — it
                        // was only in the dock's `Queued` area until
                        // now, because sending it was never a display.
                        Ok(SteerMessage::ManualSteer { id, ledger }) => {
                            if let Some((text, sent_at)) = ledger.take_sent(id) {
                                let expanded = crate::resources::expand_skill_command_in(
                                    &text,
                                    &self.skills,
                                    self.system_base.as_deref(),
                                );
                                if let Some(expansion) = expanded {
                                    let _ = tx
                                        .send(AgentEvent::SkillInvocation {
                                            name: expansion.name.clone(),
                                            location: expansion.location.display().to_string(),
                                            base_dir: expansion.base_dir.display().to_string(),
                                            body: expansion.body.clone(),
                                            user_message: expansion.user_args.clone(),
                                        })
                                        .await;
                                    let _ = session::append_entry(
                                        &self.session_path,
                                        &SessionEntry::SkillInvocation {
                                            id: uuid::v7().to_string(),
                                            timestamp: time::now_iso8601(),
                                            name: expansion.name,
                                            location: expansion.location.display().to_string(),
                                            base_dir: expansion.base_dir.display().to_string(),
                                            body: expansion.body,
                                            user_message: expansion.user_args,
                                        },
                                    );
                                    self.context.push_user_text(expansion.expanded_text);
                                } else {
                                    self.context.push_user_text(text.clone());
                                }
                                let _ = session::append_entry(
                                    &self.session_path,
                                    &SessionEntry::Message {
                                        id: uuid::v7().to_string(),
                                        timestamp: sent_at.clone(),
                                        role: "user".into(),
                                        content: text.clone(),
                                        model: None,
                                        origin: Some("user".into()),
                                    },
                                );
                                let _ = tx
                                    .send(AgentEvent::SteerTaken {
                                        text,
                                        sent_at: Some(sent_at),
                                    })
                                    .await;
                            }
                        }
                        // Empty or disconnected — nothing pending.
                        // Spelled out rather than `_` so adding a
                        // `SteerMessage` variant is a compile error
                        // here instead of silently falling into this
                        // arm and aborting the drain with the rest of
                        // the queue still buffered.
                        Err(mpsc::error::TryRecvError::Empty)
                        | Err(mpsc::error::TryRecvError::Disconnected) => break,
                    }
                }
            }

            // ── TurnStart hook (v0.11.0) ────────────────────────────────
            // Advisory only — a Block is reported on stderr but does not
            // abort the iteration. matcher applied to turn_count (as
            // string).
            if self.permission.hooks_active() {
                let turn_label = self.turn_count.to_string();
                let arguments = serde_json::json!({
                    "turn_count": self.turn_count,
                    "iteration": iteration_idx,
                });
                if !self.hooks.turn_start.is_empty() {
                    let (outcome, _) = run_hooks_boxed(
                        &self.hooks.turn_start,
                        HookEvent::TurnStart,
                        &turn_label,
                        None,
                        arguments.clone(),
                        &self.cwd,
                        Some(&self.session_id.to_string()),
                    )
                    .await;
                    crate::agent::hook::report_advisory_outcome(HookEvent::TurnStart, outcome);
                }
                let session_id = self.session_id.to_string();
                let cwd = self.cwd.clone();
                deliver_boxed(&self.event_subscribers, HookEvent::TurnStart, || {
                    event_payload_json(
                        HookEvent::TurnStart,
                        Some(&turn_label),
                        None,
                        &arguments,
                        &cwd,
                        Some(&session_id),
                    )
                })
                .await;
            }

            // A turn-start hook may have taken time: check again before
            // giving a snapshot of the context to the provider.
            self.pause_point(worker_pause, cancel.as_ref(), steer_rx)
                .await?;

            // One provider round: stream, observe and collect. Kept in
            // its own function and boxed — the `select!` over the stream
            // plus the spawned collector was the largest single block of
            // live-across-await state in this frame (see the note at
            // `ToolCallEnv` for why frame size matters here).
            // Clear before the round so only a request completed by THIS
            // round can be named as the source of its tool calls.
            let _ = crate::agent::worker_timeline::take_completed_request();
            let first_chat_round = submission.is_some();
            // Only the request snapshot sees the uncommitted prompt.
            let request_context = first_chat_round.then(|| {
                let mut context = self.context.clone();
                context.push_user_text(effective_msg.clone());
                context
            });
            let request_context = request_context.as_ref().unwrap_or(&self.context);
            let round_measure = continuation
                .as_ref()
                .map(|_| (request_context.estimate_chars(), std::time::Instant::now()));
            let response = Box::pin(stream_one_round(
                self.provider.as_ref(),
                &self.model,
                request_context,
                tx,
                cancel.as_ref(),
                submission.take(),
            ))
            .await;
            if let (Some(rounds), Some((prompt_chars, started))) =
                (continuation.as_deref_mut(), round_measure)
            {
                let usage = response.as_ref().ok().and_then(|(_, result, _, done, _)| {
                    let early = done.as_ref().map(|(_, usage)| usage);
                    let usage = result.as_ref().ok().or(early)?;
                    metrics::observed_usage(&merge_round_usage(usage.clone(), early))
                });
                rounds.push(RoundMetrics {
                    prompt_chars,
                    elapsed_ms: metrics::elapsed_ms(started),
                    usage,
                });
            }
            let (mut cancelled, stream_result, mut calls, done, reply) = response?;
            let (assistant_text, reply_at) = reply;
            let round_req = crate::agent::worker_timeline::take_completed_request();

            if let Err(error) = &stream_result {
                // Provider error strings are already redacted for display;
                // `Detail::error` scrubs again and caps them.
                let status = error
                    .strip_prefix("HTTP ")
                    .and_then(|rest| rest.get(..3))
                    .and_then(|code| code.parse::<u16>().ok());
                crate::diagnostics::emit_detail(
                    crate::diagnostics::Metric::ProviderError,
                    crate::diagnostics::provider_label(self.provider.id()),
                    crate::diagnostics::Numbers {
                        status,
                        ..Default::default()
                    },
                    || {
                        let (account, _) = self.main_usage.endpoint();
                        crate::diagnostics::Detail::default()
                            .model(&self.model)
                            .account(account)
                            .error(error)
                            .session(&self.session_id)
                    },
                );
            }

            if first_chat_round {
                if !chat.is_some_and(ChatCommit::committed) {
                    if withdrawn() || cancelled {
                        return Ok(true);
                    }
                    return Err(AgentError::Provider(stream_result.err().unwrap_or_else(
                        || "empty response — no model text or tool call".into(),
                    )));
                }
                self.context.push_user_text(effective_msg.clone());
                // The connection may already have closed while we were
                // receiving its last events. Still honor a late interrupt.
                cancelled |= cancel.as_ref().is_some_and(|ct| ct.is_cancelled());
            }

            if cancelled {
                if worker_pause.is_some() {
                    WorkerPause::check_cancel(cancel.as_ref())?;
                }
                // Push a short directive-only marker so the NEXT
                // turn's LLM sees the turn was aborted and answers
                // the user's new question on its own terms.
                //
                // Deliberately DOES NOT embed the accumulated
                // `assistant_text`. Including the half-written
                // response made the next turn's model "continue"
                // that response instead of answering the new user
                // message — a user hit this after aborting a long
                // markdown reply about capitalism and asking "2+2"
                // in a fresh fork, only to see the capitalism
                // response resumed from scratch.
                //
                // The partial content is not lost: it was already
                // streamed to the user's terminal via TextDelta
                // events. The transcript keeps the visual record;
                // the model context stays clean.
                //
                // Discards `assistant_text` and any pending tool
                // calls — an aborted turn has no completed calls
                // to reason about.
                let _ = assistant_text;
                let _ = calls;
                let marker = session::ABORTED_REPLY.to_string();
                session::append_entry(
                    &self.session_path,
                    &SessionEntry::Message {
                        id: uuid::v7().to_string(),
                        timestamp: time::now_iso8601(),
                        role: "assistant".into(),
                        content: marker.clone(),
                        model: None,
                        origin: None,
                    },
                )?;
                self.context.push_assistant_text(marker);
                self.drain_steer_to_follow_ups(steer_rx, &mut *follow_up_queue);
                return Ok(true);
            }

            let final_usage = stream_result.map_err(AgentError::Provider)?;
            // OpenAI may send usage in a separate chunk after finish_reason.
            // Preserve usage from Done for adapters that only report it there.
            let usage = merge_round_usage(final_usage, done.as_ref().map(|(_, early)| early));
            self.usage_total.add(&usage);
            if usage.cache_sample.is_some() {
                // Worker processes only: the running per-worker cache total.
                crate::agent::brief::publish_live_cache(self.usage_total.cache_sample);
            }
            self.main_usage.record(&usage);
            // usage_daily: only the main process records its own requests.
            // A worker child (NANOPI_AGENT_ID set) runs this same loop, but
            // its usage reaches the parent in the result envelope and is
            // recorded there once by `record_worker_usage`.
            if std::env::var_os("NANOPI_AGENT_ID").is_none() {
                let (account, model) = self.main_usage.endpoint();
                let model = if model.is_empty() {
                    self.model.as_str()
                } else {
                    model
                };
                crate::stats::outcome::add_usage_in_background(
                    account,
                    model,
                    u64::from(usage.input_tokens),
                    u64::from(usage.output_tokens),
                    1,
                );
            }
            let call_tokens = u64::from(usage.input_tokens) + u64::from(usage.output_tokens);
            *turn_tokens = turn_tokens.saturating_add(call_tokens);
            if run_scoped {
                self.limits.run_tokens = self.limits.run_tokens.saturating_add(call_tokens);
            }

            // No tool batch has started, and no part of this round has
            // entered model context or the session. Discard the stale
            // response as a unit; persisting only half of a tool exchange
            // would leave orphaned calls on the next provider request.
            if self
                .pause_point(worker_pause, cancel.as_ref(), steer_rx)
                .await?
            {
                last_error_sig = None;
                stuck_streak = 0;
                if token_budget.is_some_and(|budget| *turn_tokens >= budget) {
                    self.limits.last_limit_hit = Some("token_budget");
                    break;
                }
                if iteration_idx + 1 >= max_turns {
                    self.limits.last_limit_hit = Some("max_turns");
                }
                continue;
            }

            // Normalize gateway-mangled tool names (e.g. `Bash_tool` → `bash`)
            // BEFORE anything downstream sees them. Otherwise:
            //   - the assistant's own tool_call history in context ends up
            //     with a name that doesn't match `tools`, so the next LLM
            //     turn thinks it made a typo and retries in a loop;
            //   - session JSONL persists the mangled name.
            for c in calls.iter_mut() {
                if let Some(canonical) = self.registry.canonical_name(&c.name) {
                    c.name = canonical;
                }
            }

            // Handle duplicate tool_use ids from misbehaving gateways:
            //
            // (1) Within THIS response: dedup by id, keep first. The
            //     provider parsers already dedup, but belt-and-suspenders.
            // (2) Across turns: if the same id already appears in a
            //     prior Assistant's ToolCall blocks, rewrite this one to
            //     a fresh uuid. If we didn't, Anthropic would reject the
            //     next request ("each tool_use must have a single
            //     result") because two tool_result blocks would share
            //     the same tool_use_id. Rewriting keeps the model happy
            //     — its next-turn view will see the fresh id in both
            //     tool_use and tool_result, coherently paired.
            {
                let mut seen: std::collections::HashSet<String> = Default::default();
                calls.retain(|c| seen.insert(c.id.clone()));
            }
            for c in calls.iter_mut() {
                if self.context.has_assistant_tool_call_id(&c.id) {
                    c.id = format!("call_{}", uuid::v7());
                }
            }

            // Persist assistant text + push assistant message to context.
            // CRITICAL: must include ToolCall blocks so the provider knows
            // the following Tool messages are responses.
            //
            // v0.9.1 fix: previously wrote `final_text` (cumulative across
            // ALL tool-loop iterations of this turn) into every session
            // entry — so N iterations produced N assistant messages with
            // ever-growing content, and `--continue` / `/resume` replayed
            // them all, poisoning context. The session entry must carry
            // only THIS iteration's fresh text; the tool_call / tool_result
            // entries interleave in JSONL order.
            //
            // Guard also tightened: skip the Message entry entirely when
            // there's no new text (pure tool-call iteration). Tool calls
            // are already logged as their own SessionEntry::ToolCall by
            // execute_tool_calls below, so a text-less Message would be
            // redundant noise on replay.
            if !assistant_text.is_empty() || !calls.is_empty() {
                final_text.push_str(&assistant_text);
                let mut assistant_blocks = Vec::new();
                if !assistant_text.is_empty() {
                    assistant_blocks.push(crate::agent::context::AssistantBlock::Text {
                        text: assistant_text.clone(),
                    });
                }
                for c in &calls {
                    assistant_blocks.push(crate::agent::context::AssistantBlock::ToolCall {
                        call: crate::agent::context::ToolCallBlock {
                            id: c.id.clone(),
                            name: c.name.clone(),
                            arguments: c.arguments.clone(),
                        },
                    });
                }
                if !assistant_text.is_empty() {
                    session::append_entry(
                        &self.session_path,
                        &SessionEntry::Message {
                            id: uuid::v7().to_string(),
                            timestamp: reply_at.unwrap_or_else(time::now_iso8601),
                            model: Some(self.model.clone()),
                            role: "assistant".into(),
                            content: assistant_text.clone(),
                            origin: None,
                        },
                    )?;
                }
                self.context
                    .messages
                    .push(crate::agent::context::ContextMessage::Assistant {
                        content: assistant_blocks,
                    });
            }

            let Some((finish_reason, _)) = done else {
                // Stream ended without Done. If we accumulated ANY
                // text or completed tool calls this iteration, treat
                // that as an implicit Stop and return what we have.
                // But if the whole turn produced nothing at all —
                // no text, no tool calls, no error — that's a silent
                // failure (v0.9.1: observed with a gateway that
                // returned HTTP 200 + one non-conforming SSE error
                // event that got silently skipped). Emit a real Error
                // event and surface it so the user sees something
                // instead of the "nothing was printed" bug.
                //
                // Judged on THIS round only. `final_text` carries text from
                // earlier rounds of the turn, and checking it let a round
                // that produced nothing (say, a reasoning pass that was cut
                // off) end the turn silently whenever an earlier round had
                // said something.
                if assistant_text.is_empty() && calls.is_empty() {
                    let msg = "empty response — provider ended the stream with no text, tool call, or Done event (likely gateway silently dropped an error)".to_string();
                    let _ = tx.send(AgentEvent::Error { error: msg.clone() }).await;
                    return Err(AgentError::Provider(msg));
                }
                return Ok(true);
            };

            // Snapshot had_tool_calls before the match — `calls` is moved
            // inside the ToolCalls arm, so the TurnEnd hook below needs
            // a value captured before the move.
            let had_tool_calls = !calls.is_empty();

            match finish_reason {
                FinishReason::Stop | FinishReason::Refusal => {
                    break;
                }
                FinishReason::Length => {
                    // The reply hit the output-token limit. Ending the turn
                    // is right (there is nothing to execute), but silently
                    // it looks like the model chose to stop — and with a
                    // long reasoning pass there may be no answer at all.
                    crate::note!(
                        "{}",
                        output_limit_note(assistant_text.is_empty() && calls.is_empty())
                    );
                    break;
                }
                FinishReason::ToolCalls => {
                    if calls.is_empty() {
                        // LLM said "tool calls" but emitted none — done.
                        break;
                    }
                    // Fingerprint BEFORE `calls` is moved into
                    // `execute_tool_calls`, so we can compare against
                    // the previous iteration once it returns.
                    let sig: Vec<(String, String)> = calls
                        .iter()
                        .map(|c| (c.name.clone(), c.arguments.to_string()))
                        .collect();

                    // Pass the cancel token so Esc can kill an in-flight
                    // bash command instead of waiting for it to finish.
                    TIMELINE_BATCH_REQ
                        .store(round_req.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
                    let is_errors = self.execute_tool_calls(calls, tx, cancel.clone()).await;
                    TIMELINE_BATCH_REQ.store(0, std::sync::atomic::Ordering::Relaxed);
                    let is_errors = is_errors?;

                    let all_error = !is_errors.is_empty() && is_errors.iter().all(|e| *e);
                    if all_error && last_error_sig.as_ref() == Some(&sig) {
                        stuck_streak += 1;
                    } else {
                        stuck_streak = if all_error { 1 } else { 0 };
                        last_error_sig = if all_error { Some(sig.clone()) } else { None };
                    }
                    if stuck_streak >= STUCK_LIMIT {
                        let (name, args) = sig
                            .first()
                            .map(|(n, a)| (n.as_str(), a.as_str()))
                            .unwrap_or(("<none>", "{}"));
                        let msg = format!(
                            "aborting turn: assistant made the same failing \
                             tool_call {STUCK_LIMIT} times in a row (tool={name}, \
                             args={args}). This usually indicates the upstream \
                             provider/gateway is emitting malformed tool_calls \
                             (e.g. empty tool name). Rather than burn the \
                             iteration budget, ending the turn so you can \
                             intervene."
                        );
                        let _ = tx.send(AgentEvent::Error { error: msg.clone() }).await;
                        return Err(AgentError::Provider(msg));
                    }
                    // Loop back to the next LLM turn.
                }
                FinishReason::Unknown => {
                    break;
                }
            }

            // ── TurnEnd hook (v0.11.0) ──────────────────────────────────
            // Advisory only — fired at the bottom of each iteration. A
            // Block is reported on stderr and otherwise ignored.
            if self.permission.hooks_active() {
                let turn_label = self.turn_count.to_string();
                let arguments = serde_json::json!({
                    "turn_count": self.turn_count,
                    "iteration": iteration_idx,
                    "had_tool_calls": had_tool_calls,
                });
                if !self.hooks.turn_end.is_empty() {
                    let (outcome, _) = run_hooks_boxed(
                        &self.hooks.turn_end,
                        HookEvent::TurnEnd,
                        &turn_label,
                        None,
                        arguments.clone(),
                        &self.cwd,
                        Some(&self.session_id.to_string()),
                    )
                    .await;
                    crate::agent::hook::report_advisory_outcome(HookEvent::TurnEnd, outcome);
                }
                let session_id = self.session_id.to_string();
                let cwd = self.cwd.clone();
                deliver_boxed(&self.event_subscribers, HookEvent::TurnEnd, || {
                    event_payload_json(
                        HookEvent::TurnEnd,
                        Some(&turn_label),
                        None,
                        &arguments,
                        &cwd,
                        Some(&session_id),
                    )
                })
                .await;
            }

            // ── Turn limits (RT-06) ─────────────────────────────────────
            // Only reached when the model asked for tools and the loop
            // would go round again. Hitting a limit ends the turn
            // cleanly (not an error); callers read `last_limit_hit()`.
            if let Some(budget) = token_budget {
                if *turn_tokens >= budget {
                    self.limits.last_limit_hit = Some("token_budget");
                    break;
                }
            }
            if iteration_idx + 1 >= max_turns {
                self.limits.last_limit_hit = Some("max_turns");
            }
        }
        Ok(false)
    }
}
