//! Compaction entry points of [`Agent`] and the steer-drain helper.

use super::*;
use crate::agent::compact_metrics::{
    self as metrics, CompactionMetrics, Outcome, PendingContinuation,
};
use std::time::Instant;

impl Agent {
    /// Force a compaction pass regardless of threshold. Bound to `/compact`
    /// in interactive mode. Records a `Checkpoint` SessionEntry on
    /// success; summarization and commit failures leave live context unchanged.
    ///
    /// When `tx` is Some, emits `CompactionStart` + `CompactionEnd`
    /// events so the UI can draw a scrollback marker. The manual
    /// `/compact` path passes None and drives its own feedback via
    /// the palette; the auto-trigger passes Some(&turn_tx).
    /// Returns true if a pass committed. If there is no legal boundary
    /// or no usable summary, returns false without changing the context.
    ///
    /// The caller needs this to describe what happened: measuring
    /// `estimate_chars()` either side can't tell "compacted, and the
    /// summary happened to be the same length" from "never ran", and
    /// `/compact` on a short session reported the first while doing the
    /// second.
    pub async fn compact_now(
        &mut self,
        tx: Option<&mpsc::Sender<AgentEvent>>,
        reason: &str,
    ) -> bool {
        self.compact_now_with_commit(tx, reason, session::commit_checkpoint)
            .await
    }

    pub(super) async fn compact_for_gate(
        &mut self,
        tx: Option<&mpsc::Sender<AgentEvent>>,
        reason: &str,
        summary: &super::compact_gate::WindowedSummary,
        metric: &mut CompactionMetrics,
    ) -> bool {
        self.compact_with_policy(
            tx,
            reason,
            session::commit_checkpoint,
            Some(summary),
            metric,
        )
        .await
    }

    pub(super) async fn compact_now_with_commit(
        &mut self,
        tx: Option<&mpsc::Sender<AgentEvent>>,
        reason: &str,
        commit: impl FnOnce(&Path, Vec<u8>, &SessionEntry) -> Result<(), session::SessionError> + Send,
    ) -> bool {
        let started = Instant::now();
        let mut metric = CompactionMetrics::new(reason, &self.model);
        let committed = self
            .compact_with_policy(tx, reason, commit, None, &mut metric)
            .await;
        metric.compact_elapsed_ms = metrics::elapsed_ms(started);
        if committed
            || (metric.outcome == Outcome::Failed && self.compact_gate.continuation.is_none())
        {
            self.compact_gate.continuation = Some(PendingContinuation {
                id: metric.id.clone(),
                committed,
            });
        }
        metrics::record_pass(self.compact_gate.metrics_path().as_deref(), metric);
        committed
    }

    async fn compact_with_policy(
        &mut self,
        tx: Option<&mpsc::Sender<AgentEvent>>,
        reason: &str,
        commit: impl FnOnce(&Path, Vec<u8>, &SessionEntry) -> Result<(), session::SessionError> + Send,
        summary: Option<&super::compact_gate::WindowedSummary>,
        metric: &mut CompactionMetrics,
    ) -> bool {
        use super::session_impl::{checkpoint_evidence, replay_session};
        use crate::agent::checkpoint::{CommittedCheckpoint, WorkCheckpoint};
        use crate::agent::compact::compact;

        // Reject missing boundaries before starting a pass or firing hooks.
        let Some(cut) = crate::agent::compact::find_compact_boundary(
            &self.context.messages,
            crate::agent::compact::KEEP_RECENT_TOKENS,
        ) else {
            metric.reason = "no-boundary".into();
            return false;
        };
        // Timeline: only a pass that really runs gets a `compact` span — the
        // no-op `maybe_compact` gate and this early return write nothing
        // (design §1.2).
        let timeline_compact = crate::agent::worker_timeline::span(
            crate::agent::worker_timeline::Phase::Compact,
            crate::agent::worker_timeline::Ids::new().with_turn(timeline_turn()),
        );
        // Live progress for the UI (`compact_progress`): from here until
        // the pass finishes, the TUI shows the bar and holds new input.
        let _pass =
            crate::agent::compact_progress::begin(reason, cut, self.context.estimate_chars());

        // Choose the absolute transcript anchor from the same snapshot we
        // commit against. Do not compact if live and recorded history have
        // diverged (for example after a failed message write).
        metric.outcome = Outcome::Failed;
        let preparation = (|| -> Result<_, AgentError> {
            let snapshot =
                std::fs::read(&self.session_path).map_err(|source| session::SessionError::Io {
                    path: self.session_path.clone(),
                    source,
                })?;
            let (header, entries) =
                session::parse_session(&self.session_path, snapshot.as_slice())?;
            let (mut replayed, origins) = replay_session(&entries);
            if header.id != self.session_id {
                return Ok(None);
            }
            // Resume may have inserted synthetic results. Find the same cut
            // by counting non-tool messages, which repair never changes.
            use crate::agent::context::ContextMessage;
            let head_boundaries = self.context.messages[..cut]
                .iter()
                .filter(|m| !matches!(m, ContextMessage::Tool { .. }))
                .count();
            let cut_index = replayed
                .messages
                .iter()
                .enumerate()
                .filter(|(_, m)| !matches!(m, ContextMessage::Tool { .. }))
                .nth(head_boundaries)
                .and_then(|(i, _)| origins[i]);
            repair_orphaned_tool_calls(&mut replayed);
            if serde_json::to_vec(&replayed.messages).ok()
                != serde_json::to_vec(&self.context.messages).ok()
            {
                return Ok(None);
            }
            let Some(cut_index) = cut_index else {
                return Ok(None);
            };
            let evidence = checkpoint_evidence(&entries, cut_index);
            Ok((!evidence.is_empty()).then_some((snapshot, cut_index, evidence, entries)))
        })();
        let (snapshot, cut_index, evidence, entries) = match preparation {
            Ok(Some(prepared)) => prepared,
            Ok(None) => {
                metric.reason = "no-transcript-boundary".into();
                crate::note!(
                    "nanopi: compaction skipped: live history has no matching transcript boundary"
                );
                crate::agent::compact_progress::abandon();
                return false;
            }
            Err(err) => {
                metric.reason = "read-failed".into();
                crate::note!("nanopi: compaction could not read the session: {err}");
                crate::agent::compact_progress::abandon();
                return false;
            }
        };

        // ── SessionBeforeCompact hook (v0.11.0) ──────────────────
        // Advisory only — fires before compaction runs. `subject`
        // (matcher target) is still the compaction reason string
        // ("threshold" or "manual"); `session_id` is the real session
        // id, carried honestly in the payload (v0.12.0 fix — this used
        // to be the reason string, not the actual session id).
        if self.permission.hooks_active() {
            let arguments = serde_json::json!({"reason": reason});
            if !self.hooks.session_before_compact.is_empty() {
                run_session_hooks(
                    &self.hooks.session_before_compact,
                    HookEvent::SessionBeforeCompact,
                    arguments.clone(),
                    reason,
                    &self.session_id.to_string(),
                    &self.cwd,
                )
                .await;
            }
            let session_id = self.session_id.to_string();
            let cwd = self.cwd.clone();
            self.event_subscribers
                .deliver_with(HookEvent::SessionBeforeCompact, || {
                    event_payload_json(
                        HookEvent::SessionBeforeCompact,
                        None,
                        None,
                        &arguments,
                        &cwd,
                        Some(&session_id),
                    )
                })
                .await;
        }

        let mut candidate = self.context.clone();
        let provider = super::compact_gate::SummaryProvider {
            policy: summary,
            target: self.provider.as_ref(),
            target_model: &self.model,
            observation: Default::default(),
        };
        let result = compact(&mut candidate, &provider).await;
        metric.summary = provider
            .observation
            .into_inner()
            .unwrap_or_else(|e| e.into_inner());
        let Some(result) = result else {
            metric.reason = "summary-failed".into();
            crate::agent::compact_progress::abandon();
            return false;
        };
        let summary_text = crate::agent::compact::strip_pin(&result.summary);
        let retention = metrics::constraint_retention(&entries, cut_index, summary_text);
        drop(entries);
        let mut state = WorkCheckpoint::parse_block(summary_text);
        let checkpoint_complete = state.is_complete();
        let replaced_raw_messages = evidence.len();
        state.original_message_refs = evidence;
        let payload = CommittedCheckpoint {
            state,
            summary: result.summary,
        };
        let mut presentation = Context::default();
        presentation.push_user_text(payload.presentation());
        candidate.messages[0] = presentation.messages.pop().expect("summary message");
        let entry = SessionEntry::Checkpoint {
            timestamp: time::now_iso8601(),
            cut_index,
            replaced_count: result.replaced_count,
            payload: Some(Box::new(payload)),
        };
        if let Err(err) = commit(&self.session_path, snapshot, &entry) {
            metric.reason = "commit-failed".into();
            crate::note!("nanopi: compaction could not commit the checkpoint: {err}");
            crate::agent::compact_progress::abandon();
            return false;
        }
        self.context = candidate;
        metric.outcome = Outcome::Committed;
        metric.reason = "checkpoint-committed".into();
        metric.checkpoint_complete = Some(checkpoint_complete);
        metric.replaced_raw_messages = Some(replaced_raw_messages);
        metric.retention = retention;
        let chars_after = self.context.estimate_chars();
        if let Some(tx) = tx {
            let _ = tx
                .send(AgentEvent::CompactionStart {
                    reason: reason.to_string(),
                })
                .await;
            let _ = tx
                .send(AgentEvent::CompactionEnd {
                    replaced_count: result.replaced_count,
                    used_llm: result.used_llm,
                    chars_before: result.chars_before,
                    chars_after,
                    usage: result.usage.clone(),
                })
                .await;
        }

        // ── SessionCompact hook (v0.11.0) ──────────────────────────
        // Fires after compaction completes. `subject` (matcher target)
        // is the compaction reason; `session_id` is the real session
        // id, carried honestly in the payload.
        if self.permission.hooks_active() {
            let arguments = serde_json::json!({"reason": reason});
            if !self.hooks.session_compact.is_empty() {
                run_session_hooks(
                    &self.hooks.session_compact,
                    HookEvent::SessionCompact,
                    arguments.clone(),
                    reason,
                    &self.session_id.to_string(),
                    &self.cwd,
                )
                .await;
            }
            let session_id = self.session_id.to_string();
            let cwd = self.cwd.clone();
            self.event_subscribers
                .deliver_with(HookEvent::SessionCompact, || {
                    event_payload_json(
                        HookEvent::SessionCompact,
                        None,
                        None,
                        &arguments,
                        &cwd,
                        Some(&session_id),
                    )
                })
                .await;
        }

        crate::agent::compact_progress::finish(chars_after, result.used_llm);
        timeline_compact.ok();
        true
    }

    /// Threshold-gated version of `compact_now`. Called at the top of
    /// each turn AND after each response completes (matching PI). Uses
    /// the model's known context window when available, otherwise a
    /// fixed char threshold. Returns true if a pass was run.
    pub async fn maybe_compact(&mut self, tx: &mpsc::Sender<AgentEvent>) -> bool {
        use crate::agent::compact::should_auto_compact;
        let est_chars = self.context.estimate_chars();
        let window = crate::models::context_window(&self.model);
        if !should_auto_compact(est_chars, window) {
            return false;
        }
        // Over threshold but no boundary (a single message larger than
        // the tail budget) means no pass ran — say so rather than
        // reporting one.
        //
        self.compact_now(Some(tx), "threshold").await
    }

    /// Run a single user turn to completion. Streams events to `tx` and
    /// persists all messages, tool calls, and tool results to the session
    /// JSONL file. Returns the final concatenated assistant text.
    ///
    /// Safety: caps at 16 tool-iteration rounds to prevent infinite loops.
    ///
    /// Honors `cancel`: if the token is cancelled, the turn returns early
    /// with whatever was streamed so far. The session file is left in a
    /// consistent state (last completed turns persisted; the cancelled
    /// turn's partial assistant text is dropped).
    /// Move anything still sitting in the steer channel onto the
    /// follow-up queue.
    ///
    /// Called on every early return from `run_turn`. A steer that the
    /// channel accepted but the pump never reached has already been
    /// echoed to the user as landed; letting it die with the receiver
    /// makes their text vanish without a trace — the same failure
    /// c15c8a9 fixed on the send side and missed here. On cancellation
    /// a `Steering` message becomes a follow-up, since there is no
    /// longer a turn for it to steer.
    ///
    /// A `ManualSteer` marker is the deliberate exception: its text
    /// never lived in the channel, it is still sitting in the TUI's
    /// ledger (the dock's `Queued` area). Demoting the marker here
    /// would remove the message from ↑'s reach without it ever having
    /// been shown anywhere — so the marker is dropped and the entry
    /// stays where the user can see it, take it back, or let the next
    /// idle pick start it as a turn.
    pub(super) fn drain_steer_to_follow_ups(
        &mut self,
        steer_rx: &mut Option<mpsc::Receiver<SteerMessage>>,
        queue: &mut Vec<String>,
    ) {
        if let Some(rx) = steer_rx.as_mut() {
            loop {
                match rx.try_recv() {
                    Ok(SteerMessage::Steering { text }) | Ok(SteerMessage::FollowUp { text }) => {
                        queue.push(text)
                    }
                    Ok(SteerMessage::ManualSteer { .. }) => {}
                    Err(mpsc::error::TryRecvError::Empty)
                    | Err(mpsc::error::TryRecvError::Disconnected) => break,
                }
            }
        }
        self.pending_follow_ups.extend(queue.drain(..));
    }
}
