//! The `run_turn*` entry points of [`Agent`] and `run_turn_inner`.

use super::*;

impl Agent {
    pub async fn run_turn(
        &mut self,
        user_msg: &str,
        tx: &mpsc::Sender<AgentEvent>,
        cancel: Option<tokio_util::sync::CancellationToken>,
        steer_rx: Option<mpsc::Receiver<SteerMessage>>,
    ) -> Result<String, AgentError> {
        let prompt = Prompt {
            text: user_msg,
            sent_at: None,
            origin: None,
        };
        self.run_turn_observed(prompt, tx, cancel, steer_rx, None, None)
            .await
    }

    /// [`run_turn`](Self::run_turn) for a prompt already shown with
    /// `sent_at`, so the session records that same time.
    pub(crate) async fn run_turn_sent(
        &mut self,
        user_msg: &str,
        sent_at: &str,
        auto: bool,
        tx: &mpsc::Sender<AgentEvent>,
        cancel: tokio_util::sync::CancellationToken,
        steer_rx: mpsc::Receiver<SteerMessage>,
    ) -> Result<String, AgentError> {
        let prompt = Prompt {
            text: user_msg,
            sent_at: Some(sent_at),
            origin: Some(if auto { "auto" } else { "user" }),
        };
        self.run_turn_observed(prompt, tx, Some(cancel), Some(steer_rx), None, None)
            .await
    }

    pub(crate) async fn run_chat_turn(
        &mut self,
        user_msg: &str,
        tx: &mpsc::Sender<AgentEvent>,
        cancel: tokio_util::sync::CancellationToken,
        steer_rx: mpsc::Receiver<SteerMessage>,
        gate: ChatCommit,
    ) -> Result<String, AgentError> {
        let sent_at = gate.sent_at().map(str::to_owned);
        let prompt = Prompt {
            text: user_msg,
            sent_at: sent_at.as_deref(),
            origin: Some("user"),
        };
        self.run_turn_observed(prompt, tx, Some(cancel), Some(steer_rx), None, Some(gate))
            .await
    }

    /// `run_turn_inner` inside a diagnostics `Turn` span; provider and
    /// tool spans started during the turn record it as their parent.
    async fn run_turn_observed(
        &mut self,
        prompt: Prompt<'_>,
        tx: &mpsc::Sender<AgentEvent>,
        cancel: Option<tokio_util::sync::CancellationToken>,
        mut steer_rx: Option<mpsc::Receiver<SteerMessage>>,
        worker_pause: Option<&WorkerPause>,
        chat: Option<ChatCommit>,
    ) -> Result<String, AgentError> {
        // Timeline: one `turn` container per `run_turn` (design §1.2). It is
        // opened here rather than in `run_turn_inner` so compaction and every
        // provider request of the turn sit inside it; `TIMELINE_TURN` carries
        // the number to the adapter hooks.
        let turn = crate::agent::worker_timeline::next_turn();
        TIMELINE_TURN.store(turn, std::sync::atomic::Ordering::Relaxed);
        let turn_span = crate::agent::worker_timeline::span(
            crate::agent::worker_timeline::Phase::Turn,
            crate::agent::worker_timeline::Ids::new().with_turn(turn),
        );
        let result = self
            .run_turn_scoped(
                prompt,
                tx,
                cancel,
                &mut steer_rx,
                worker_pause,
                chat.as_ref(),
            )
            .await;
        // Anything accepted while the prompt was pending still belongs to
        // the regular follow-up path, not to the discarded prompt.
        if chat.is_some() {
            if let Some(rx) = steer_rx.as_mut() {
                rx.close();
            }
            self.drain_steer_to_follow_ups(&mut steer_rx, &mut Vec::new());
        }
        TIMELINE_TURN.store(0, std::sync::atomic::Ordering::Relaxed);
        match &result {
            Ok(_) => turn_span.ok(),
            Err(_) => turn_span.end(
                crate::agent::worker_timeline::Outcome::Error,
                Default::default(),
            ),
        }
        result
    }

    /// [`run_turn_inner`](Self::run_turn_inner) inside the diagnostics `Turn`
    /// span; the timeline span is the caller's.
    async fn run_turn_scoped(
        &mut self,
        prompt: Prompt<'_>,
        tx: &mpsc::Sender<AgentEvent>,
        cancel: Option<tokio_util::sync::CancellationToken>,
        steer_rx: &mut Option<mpsc::Receiver<SteerMessage>>,
        worker_pause: Option<&WorkerPause>,
        chat: Option<&ChatCommit>,
    ) -> Result<String, AgentError> {
        if !crate::diagnostics::enabled() {
            return self
                .run_turn_inner(prompt, tx, cancel, steer_rx, worker_pause, chat)
                .await;
        }
        let mut span = crate::diagnostics::Span::new(
            crate::diagnostics::Metric::Turn,
            crate::diagnostics::Label::None,
        );
        span.detail(|| {
            let (account, _) = self.main_usage.endpoint();
            crate::diagnostics::Detail::default()
                .model(&self.model)
                .account(account)
                .session(&self.session_id)
        });
        let result = crate::diagnostics::scope(
            span.id(),
            self.run_turn_inner(prompt, tx, cancel, steer_rx, worker_pause, chat),
        )
        .await;
        span.finish(result.is_ok());
        result
    }

    pub(crate) async fn run_brief_turn(
        &mut self,
        user_msg: &str,
        tx: &mpsc::Sender<AgentEvent>,
        cancel: tokio_util::sync::CancellationToken,
        steer_rx: mpsc::Receiver<SteerMessage>,
        pause: &WorkerPause,
    ) -> Result<String, AgentError> {
        let prompt = Prompt {
            text: user_msg,
            sent_at: None,
            origin: None,
        };
        self.run_turn_observed(prompt, tx, Some(cancel), Some(steer_rx), Some(pause), None)
            .await
    }

    /// Returns the full brief on resume, so a live amendment watcher can
    /// restart at precisely the snapshot the model was given.
    pub(crate) async fn worker_pause_checkpoint(
        &mut self,
        pause: Option<&WorkerPause>,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Option<String>, AgentError> {
        let Some(pause) = pause else {
            return Ok(None);
        };
        // Timeline: `pause` runs from the effective `pause.ack` to the resume
        // (design §1.2, decision 14), never from `pause.request`: the span is
        // opened by `wait_for_resume` right after it created the ack, so no
        // span is written at all when the parent never asked for a pause or
        // the request vanished first (finding 16). A cancelled or failed wait
        // drops the guard, which closes the span as interrupted.
        let turn = timeline_turn();
        let mut pause_span = None;
        let Some(brief) = pause
            .wait_for_resume(cancel, || {
                pause_span = Some(crate::agent::worker_timeline::span(
                    crate::agent::worker_timeline::Phase::Pause,
                    crate::agent::worker_timeline::Ids::new().with_turn(turn),
                ));
            })
            .await?
        else {
            return Ok(None);
        };
        if let Some(span) = pause_span {
            span.ok();
        }
        let content = resume_prompt(&brief);
        session::append_entry(
            &self.session_path,
            &SessionEntry::Message {
                id: uuid::v7().to_string(),
                timestamp: time::now_iso8601(),
                role: "user".into(),
                content: content.clone(),
                model: None,
                origin: Some("auto".into()),
            },
        )?;
        self.context.push_user_text(content);
        WorkerPause::check_cancel(cancel)?;
        pause.confirm_resume()?;
        Ok(Some(brief))
    }

    async fn run_turn_inner(
        &mut self,
        prompt: Prompt<'_>,
        tx: &mpsc::Sender<AgentEvent>,
        cancel: Option<tokio_util::sync::CancellationToken>,
        steer_rx: &mut Option<mpsc::Receiver<SteerMessage>>,
        worker_pause: Option<&WorkerPause>,
        chat: Option<&ChatCommit>,
    ) -> Result<String, AgentError> {
        let withdrawn = || chat.is_some_and(ChatCommit::withdrawn);
        if withdrawn() {
            return Ok(String::new());
        }
        // v0.12: fold in any plugin context contributions, BEFORE
        // compaction. Two reasons for that order and that grain:
        //
        // Before `maybe_compact`, because the contribution enters every
        // request and `estimate_chars` has to count it — a compaction
        // decision that pretended it were free would understate the
        // context by up to 4 KiB per plugin.
        //
        // Once per turn rather than per provider iteration, because
        // §2.2 frames the contribution as idempotent state: a call the
        // host never made simply means the previous contribution stands
        // for one more turn, and a contribution set mid-turn lands on
        // the next one. The WIT doc says so, so a plugin author is not
        // surprised.
        self.refresh_system_prompt();
        // Same site, same reason: a per-turn refresh keeps the
        // dispatch's session identity live across `/new`, `/resume` and
        // `/fork`. See `install_plugin_dispatch`.
        self.install_plugin_dispatch();
        // Timeline: the worker's first record, written once per process
        // after the prompts are built and before the first provider
        // request (design §1.2 `boot`; the supervisor's `proc_start` ends
        // `startup` here). A no-op outside a worker.
        static BOOT: std::sync::Once = std::sync::Once::new();
        BOOT.call_once(crate::agent::worker_timeline::boot);
        // If the accumulated context is too big, compact it before adding
        // the new user message so the new message survives intact.
        // Compaction can itself send a model request. If a brief worker
        // is already being paused, defer to the checkpoint after the new
        // user prompt, so the resumed brief lands after the old snapshot.
        let pending_pause = if let Some(pause) = worker_pause {
            WorkerPause::check_cancel(cancel.as_ref())?;
            pause.requested()?
        } else {
            false
        };
        let gate_pending = self.compact_gate.is_pending();
        if !pending_pause && !gate_pending {
            self.maybe_compact(tx).await;
        }
        if withdrawn() {
            return Ok(String::new());
        }
        self.turn_count = self.turn_count.saturating_add(1);

        // ── Prompt hooks and /skill expansion ─────────────────────────
        // BeforeAgentStart → Input → /skill:name, in that order.
        let (effective_msg, skill) = match self
            .prepare_prompt(prompt.text, chat, tx, || {
                chat.is_some_and(ChatCommit::withdrawn)
            })
            .await?
        {
            PromptPlan::Submit {
                effective_msg,
                skill,
            } => (effective_msg, skill),
            PromptPlan::Stop(text) => return Ok(text),
        };

        // Check before persisting the prompt, but include it in the size
        // estimate for the first ordinary request.
        let checked_gate = gate_pending && !pending_pause;
        if checked_gate {
            let mut gate = std::mem::take(&mut self.compact_gate);
            let result = gate.check(self, &effective_msg, Some(tx)).await;
            self.compact_gate = gate;
            result?;
        }

        let user_entry = SessionEntry::Message {
            id: uuid::v7().to_string(),
            timestamp: prompt.sent_at.map_or_else(time::now_iso8601, str::to_owned),
            role: "user".into(),
            content: effective_msg.clone(),
            model: None,
            origin: prompt.origin.map(str::to_owned),
        };
        let mut submission = if let Some(gate) = chat {
            Some(ChatSubmission {
                gate: gate.clone(),
                path: self.session_path.clone(),
                entry: user_entry,
                skill,
            })
        } else {
            self.context.push_user_text(effective_msg.clone());
            session::append_entry(&self.session_path, &user_entry)?;
            None
        };

        let mut final_text = String::new();
        // Safety belt against runaway tool loops. PI has no hard cap and
        // relies on `finish_reason=stop`; nanopi keeps a cap because a
        // broken provider or gateway that never sends `Done` would burn
        // tokens forever. 16 was too tight — research-style prompts
        // ("investigate X across the codebase") legitimately need dozens
        // of `read`/`grep` rounds. 50 fits the observed p99 without
        // giving up the safety belt. Bumping this alone is not a fix
        // for a stuck-looking session; see the fix below to
        // SessionEntry::Message content that also went out in v0.9.1.
        let run_scoped = self.limits.run_scoped;
        let token_budget = self.limits.token_budget;
        // Run-scoped mode: start from what earlier calls already used.
        let mut turn_tokens: u64 = if run_scoped {
            self.limits.run_tokens
        } else {
            0
        };
        let max_turns = if run_scoped {
            self.limits
                .max_turns
                .max(1)
                .saturating_sub(self.limits.run_turns)
        } else {
            self.limits.max_turns.max(1)
        };
        self.limits.last_limit_hit = None;
        if run_scoped {
            if max_turns == 0 {
                self.limits.last_limit_hit = Some("max_turns");
                return Ok(String::new());
            }
            if token_budget.is_some_and(|b| turn_tokens >= b) {
                self.limits.last_limit_hit = Some("token_budget");
                return Ok(String::new());
            }
        }

        // ── Steer / follow-up (v0.11.0) ────────────────────────────────
        // Keep the receiver available to drain on uncommitted exit.
        // Before commit, leave messages in the channel so no steer can
        // enter history ahead of the provisional prompt.
        let mut follow_up_queue: Vec<String> = Vec::new();

        // ── Provider / tool rounds ──────────────────────────────────────
        // `true` = the turn ended inside the loop; `final_text` already
        // holds the text this function returns.
        let continuation = self
            .compact_gate
            .continuation
            .as_ref()
            .map(|_| (std::time::Instant::now(), self.model.clone()));
        let mut rounds = continuation.as_ref().map(|_| Vec::new());
        let iteration_result = self
            .run_iterations(
                effective_msg,
                chat,
                tx,
                cancel.clone(),
                steer_rx,
                worker_pause,
                run_scoped,
                token_budget,
                max_turns,
                &mut final_text,
                &mut submission,
                &mut turn_tokens,
                &mut follow_up_queue,
                rounds.as_mut(),
            )
            .await;
        if let (Some((started, model)), Some(rounds)) = (continuation, rounds) {
            if !rounds.is_empty() {
                use crate::agent::compact_metrics::{self as metrics, ContinuationMetrics};
                if let Some(pending) = self.compact_gate.continuation.take() {
                    metrics::record_continuation(
                        self.compact_gate.metrics_path().as_deref(),
                        pending.id,
                        ContinuationMetrics {
                            model,
                            elapsed_ms: metrics::elapsed_ms(started),
                            rounds,
                        },
                    );
                }
            }
        }
        if iteration_result? {
            return Ok(final_text);
        }
        // ── MessageEnd hook (v0.11.0) ───────────────────────────────────
        // Fires once after the for-loop completes (all tool rounds done),
        // just before post-turn compaction. Advisory only — a Block is
        // reported on stderr but does not abort the turn (which has
        // already ended anyway).
        if self.permission.hooks_active() {
            let turn_label = self.turn_count.to_string();
            // Stage 5 (`docs/plugin-capabilities.md` §5): the payload
            // carries the assistant's text, not just its length. Built
            // in `hook.rs` so the truncation bound and its self-
            // announcement live next to the payload type and stay
            // unit-testable in both builds.
            let arguments = crate::agent::hook::message_end_arguments(self.turn_count, &final_text);
            if !self.hooks.message_end.is_empty() {
                let (outcome, _) = run_hooks_boxed(
                    &self.hooks.message_end,
                    HookEvent::MessageEnd,
                    &turn_label,
                    None,
                    arguments.clone(),
                    &self.cwd,
                    Some(&self.session_id.to_string()),
                )
                .await;
                crate::agent::hook::report_advisory_outcome(HookEvent::MessageEnd, outcome);
            }
            let session_id = self.session_id.to_string();
            let cwd = self.cwd.clone();
            deliver_boxed(&self.event_subscribers, HookEvent::MessageEnd, || {
                event_payload_json(
                    HookEvent::MessageEnd,
                    Some(&turn_label),
                    None,
                    &arguments,
                    &cwd,
                    Some(&session_id),
                )
            })
            .await;
        }
        // Post-turn compaction check. Matches PI (`agent-session.ts`
        // `_handlePostAgentRun`). Firing here means the user sees the
        // compaction event bundled with the just-finished response
        // instead of at the start of the next turn.
        if self
            .worker_pause_checkpoint(worker_pause, cancel.as_ref())
            .await?
            .is_some()
        {
            // No further iteration in this turn. Do not pass the refreshed
            // brief through a summary request, or deliver stale steers later.
            *steer_rx = None;
        } else if !checked_gate {
            self.maybe_compact(tx).await;
        }

        // Anything still sitting in the steer channel arrived too late
        // for the steer pump, which only runs at the top of an
        // iteration. A turn that ends without tool calls — the common
        // case — has no next iteration, so a message typed during the
        // stream was left in the channel: never pushed into context,
        // never persisted, never seen by the model. The TUI had already
        // drawn its `[steer]` bar, so the user was told it landed.
        //
        // Demote them to follow-ups, same as the cancel and
        // interrupted-marker paths already do, and the same contract
        // the WIT docs state for `send_user_message`: steer the running
        // turn, or queue as a follow-up if it arrives too late.
        self.drain_steer_to_follow_ups(steer_rx, &mut follow_up_queue);

        // v0.11.0: surface the first `FollowUp` message (if any)
        // onto the Agent so the caller can auto-trigger another
        // turn. Matches Pi's `getFollowUpMessages()` semantic.
        self.pending_follow_ups.extend(follow_up_queue.drain(..));
        Ok(final_text)
    }
}
