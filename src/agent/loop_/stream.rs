//! Streaming one assistant round (`stream_one_round`).

use super::*;

/// Stream one assistant round: forward the provider's events to `tx`
/// through a collector task that also accumulates tool calls, text and
/// the `Done` record, racing the stream against `cancel`.
///
/// Returns `(cancelled, stream_result, calls, done, reply)`, where `reply`
/// is the text and the time its first non-blank part arrived.
///
/// Split out of `run_turn_inner` so its state lives behind a `Box::pin`
/// rather than in the turn loop's frame: the `select!` over the stream
/// plus the spawned collector was the largest single block of
/// live-across-await state there (see the note at `ToolCallEnv` for why
/// frame size matters on the worker stack). The semantics are exactly
/// the inline block's.
pub(super) async fn stream_one_round(
    provider: &dyn Provider,
    model: &str,
    context: &Context,
    tx: &mpsc::Sender<AgentEvent>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    mut submission: Option<ChatSubmission>,
) -> Result<
    (
        bool,
        Result<Usage, String>,
        Vec<ToolCall>,
        Option<(FinishReason, Usage)>,
        (String, Option<String>),
    ),
    AgentError,
> {
    // Set up a forward channel: provider pushes to `forward_tx`, we
    // both observe (to drive the loop) and forward to `tx`.
    let (forward_tx, mut forward_rx) = mpsc::channel::<AgentEvent>(64);
    let collector_tx = tx.clone();
    let persist_failed = tokio_util::sync::CancellationToken::new();
    let notify_persist_failed = persist_failed.clone();
    // Diagnostics: request start to the first text, thinking or tool call.
    let mut diagnostics_content = crate::diagnostics::enabled().then(|| {
        crate::diagnostics::Span::new(
            crate::diagnostics::Metric::FirstContent,
            crate::diagnostics::provider_label(provider.id()),
        )
    });
    let model = model.to_owned();
    let collect_task = tokio::spawn(async move {
        let mut calls: Vec<ToolCall> = Vec::new();
        let mut done: Option<(FinishReason, Usage)> = None;
        let mut assistant_text = String::new();
        let mut reply_at: Option<String> = None;
        let mut thinking = Vec::new();
        let mut thinking_bytes = 0usize;
        while let Some(ev) = forward_rx.recv().await {
            if let Some(pending) = submission.as_ref() {
                if pending.gate.withdrawn() {
                    continue;
                }
                let confirms = match &ev {
                    AgentEvent::TextDelta { text, .. } => !text.is_empty(),
                    AgentEvent::ToolCall { .. } => true,
                    _ => false,
                };
                if confirms {
                    if !pending.gate.claim(ChatCommit::COMMITTED) {
                        continue;
                    }
                    let pending = submission.take().expect("claimed submission");
                    if let Err(error) = session::append_entry(&pending.path, &pending.entry) {
                        // Don't expose reply content or run its tools after
                        // a failed prompt write. The select below drops
                        // the provider future when the collector exits.
                        notify_persist_failed.cancel();
                        return Err(error.into());
                    }
                    let _ = collector_tx.send(AgentEvent::ChatCommitted).await;
                    if let Some((event, entry)) = pending.skill {
                        if let Err(error) = session::append_entry(&pending.path, &entry) {
                            // The user prompt is already committed. A failed
                            // optional card must not undo that decision.
                            let _ = collector_tx
                                .send(AgentEvent::Error {
                                    error: error.to_string(),
                                })
                                .await;
                        }
                        let _ = collector_tx.send(event).await;
                    }
                    for delta in thinking.drain(..) {
                        let _ = collector_tx.send(delta).await;
                    }
                } else if let AgentEvent::ThinkingDelta { text, .. } = &ev {
                    // Show reasoning only after the prompt echo. Bound both
                    // bytes and event count on a thinking-only stream.
                    if thinking.len() < 256 && thinking_bytes + text.len() <= 64 * 1024 {
                        thinking_bytes += text.len();
                        thinking.push(ev);
                    }
                    continue;
                }
            }
            if matches!(
                ev,
                AgentEvent::TextDelta { .. }
                    | AgentEvent::ThinkingDelta { .. }
                    | AgentEvent::ToolCall { .. }
            ) {
                if let Some(mut first) = diagnostics_content.take() {
                    first.finish(true);
                }
            }
            match &ev {
                AgentEvent::TextDelta { text, .. } => {
                    assistant_text.push_str(text);
                    if reply_at.is_none() && !text.trim().is_empty() {
                        let sent_at = time::now_iso8601();
                        reply_at = Some(sent_at.clone());
                        let _ = collector_tx
                            .send(AgentEvent::ReplyStart {
                                model: model.clone(),
                                sent_at,
                            })
                            .await;
                    }
                }
                AgentEvent::ToolCall { call, .. } => {
                    calls.push(call.clone());
                }
                AgentEvent::Done {
                    finish_reason,
                    usage,
                } => {
                    done = Some((*finish_reason, usage.clone()));
                }
                _ => {}
            }
            let _ = collector_tx.send(ev).await;
        }
        Ok::<_, AgentError>((calls, done, (assistant_text, reply_at)))
    });

    // Run one streaming assistant turn. To make Esc interrupt
    // immediately (PI's app.interrupt), race the HTTP stream against
    // the cancel token via tokio::select!. If cancel fires first, the
    // select drops the stream future — that drops `forward_tx` and
    // closes the reqwest connection, which in turn ends `collect_task`
    // (it sees forward_rx return None). Without this the .await would
    // block until the model naturally finished, which is what the user
    // saw as "Esc waits a while".
    //
    // `biased` gives priority to the cancel branch when both are ready
    // — otherwise tokio picks randomly and Esc can still get outraced
    // by a single-chunk fast reply.
    let wait_cancel = async {
        match cancel {
            Some(ct) => ct.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let (cancelled, stream_result) = tokio::select! {
        biased;
        _ = wait_cancel => (true, Ok(Usage::default())),
        _ = persist_failed.cancelled() => (false, Ok(Usage::default())),
        r = provider.stream_turn(context, forward_tx) => (false, r),
    };

    let (calls, done, reply) = collect_task
        .await
        .map_err(|e| AgentError::Provider(format!("collect task: {e}")))??;
    Ok((cancelled, stream_result, calls, done, reply))
}
