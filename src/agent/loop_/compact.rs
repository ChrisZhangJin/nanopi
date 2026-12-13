//! Compaction entry points of [`Agent`] and the steer-drain helper.

use super::*;

impl Agent {
    /// Force a compaction pass regardless of threshold. Bound to `/compact`
    /// in interactive mode. Best-effort — a provider error triggers a
    /// placeholder fallback, no error propagates up. Records a
    /// `Compaction` SessionEntry on success.
    ///
    /// When `tx` is Some, emits `CompactionStart` + `CompactionEnd`
    /// events so the UI can draw a scrollback marker. The manual
    /// `/compact` path passes None and drives its own feedback via
    /// the palette; the auto-trigger passes Some(&turn_tx).
    /// Returns true if a pass actually ran. False means
    /// `find_compact_boundary` found nothing to do — the whole context
    /// already fits inside the verbatim tail budget — and the context is
    /// byte-for-byte unchanged.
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
        use crate::agent::compact::compact;

        // Decide whether there is anything to do BEFORE announcing
        // anything. `compact()` makes this same call internally and
        // returns None when it comes back empty, but by then the
        // `session_before_compact` hook has already fired — leaving a
        // `before` with no matching `after` in every hook log, and no
        // way for a hook author to tell that pair apart from a crash
        // mid-compaction. The duplicated boundary scan is a walk over
        // the message list; the honesty is worth it.
        let Some(cut) = crate::agent::compact::find_compact_boundary(
            &self.context.messages,
            crate::agent::compact::KEEP_RECENT_TOKENS,
        ) else {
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

        if let Some(tx) = tx {
            let _ = tx
                .send(AgentEvent::CompactionStart {
                    reason: reason.to_string(),
                })
                .await;
        }
        // The boundary was there a moment ago and nothing has touched
        // the context since, so this is not expected to be None.
        let Some(result) = compact(&mut self.context, self.provider.as_ref()).await else {
            crate::agent::compact_progress::abandon();
            return false;
        };

        if let Some(tx) = tx {
            let _ = tx
                .send(AgentEvent::CompactionEnd {
                    replaced_count: result.replaced_count,
                    used_llm: result.used_llm,
                    chars_before: result.chars_before,
                    chars_after: result.chars_after,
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

        let _ = session::append_entry(
            &self.session_path,
            &SessionEntry::Compaction {
                timestamp: time::now_iso8601(),
                summary: result.summary,
                replaced_count: result.replaced_count,
            },
        );
        crate::agent::compact_progress::finish(result.chars_after, result.used_llm);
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
