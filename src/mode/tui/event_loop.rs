use super::*;

// ─────────────────────────────────────────────────────────────────────
// Main event loop
// ─────────────────────────────────────────────────────────────────────

/// Take `slot`'s task only once it has finished — the tick arm polls
/// summarize, plugin-command, compaction and dream tasks with exactly
/// this shape, so they can never drift apart. Awaiting a *running*
/// task here would freeze the ticker, the stream and key handling, so
/// an unfinished task goes straight back to the slot untouched.
/// `None` while the task is still running.
pub(in crate::mode::tui) async fn poll_finished_task<T>(
    slot: &mut Option<tokio::task::JoinHandle<T>>,
) -> Option<Result<T, tokio::task::JoinError>> {
    let task = slot.take()?;
    if task.is_finished() {
        Some(task.await)
    } else {
        *slot = Some(task);
        None
    }
}

pub(super) async fn run_app(
    term: &mut Term,
    app: &mut App,
    agent_slot: Arc<Mutex<Option<Agent>>>,
    exit_signals: &mut ExitSignals,
    discovery_refresh: &mut Option<tokio::task::JoinHandle<()>>,
) -> Result<i32> {
    let mut key_events = EventStream::new();
    // Diagnostics (no-ops unless enabled): stall watchdog heartbeats,
    // tick gaps and a once-a-second sample of the queue depths.
    let _diagnostics_tui = crate::diagnostics::tui_start();
    let mut diagnostics_tick = std::time::Instant::now();
    let mut diagnostics_sample = std::time::Instant::now();
    let mut ag_rx: Option<mpsc::Receiver<AgentEvent>> = None;
    let mut steer_tx_slot: Option<mpsc::Sender<SteerMessage>> = None;
    // A queue, not a slot: two messages can land in the dead window
    // between a turn ending and the completion handler running, and a
    // single slot silently kept only the second — after echoing both.
    let mut follow_up_slot: std::collections::VecDeque<QueuedTurn> =
        std::collections::VecDeque::new();
    // Background-agent reports (D-06) that could not be steered into a
    // live turn — kept here rather than dropped so the next idle pick
    // still finds them. Checked before a fresh `take_reports()` so an
    // earlier failed send is not overtaken by a later one.
    let mut agent_report_slot: std::collections::VecDeque<String> =
        std::collections::VecDeque::new();
    let mut turn_task: Option<tokio::task::JoinHandle<Result<String, String>>> = None;
    let mut cancel: Option<CancellationToken> = None;
    // 120ms ticker keeps the "Elapsed X.Xs" / spinner glyph moving
    // while nothing else is happening. First tick fires immediately;
    // set reset_missed so if the runtime is busy we don't queue up
    // stale ticks.
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(120));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut route_notices =
        crate::agent_registry::global().map(|reg| reg.subscribe_route_notices());

    // Initial dock draw.
    refresh_git_branch(app, std::time::Instant::now());
    redraw(term, app)?;

    loop {
        if app.should_exit {
            return Ok(0);
        }
        // Keep the real terminal row count current for the agents
        // strip's short-terminal check (D-08) — NOT the fixed
        // `DOCK_HEIGHT` inline viewport, which `term.size()` does not
        // report; this is the actual window size.
        if let Ok(sz) = term.size() {
            app.term_rows = sz.height;
        }

        crate::diagnostics::heartbeat();
        tokio::select! {
            // SIGTERM / SIGHUP: leave exactly as `/quit` does. Returning
            // here lands in the shutdown sequence in `run_tui_mode`; the
            // code becomes the process exit code (143 / 129).
            code = exit_signals.recv() => return Ok(code),
            _ = tick.tick() => {
                crate::diagnostics::ui_phase(crate::diagnostics::UiPhase::Tick);
                if crate::diagnostics::enabled() {
                    let now = std::time::Instant::now();
                    // The gap between ticks, not the cost of this block.
                    crate::diagnostics::observe_duration(
                        crate::diagnostics::Metric::TickGap,
                        now.duration_since(diagnostics_tick),
                    );
                    diagnostics_tick = now;
                    if now.duration_since(diagnostics_sample) >= std::time::Duration::from_secs(1) {
                        crate::diagnostics::emit(
                            crate::diagnostics::Metric::Queues,
                            crate::diagnostics::Label::None,
                            crate::diagnostics::Numbers {
                                event_depth: Some(ag_rx.as_ref().map_or(0, |r| r.len()) as u64),
                                steer_depth: Some(steer_tx_slot.as_ref().map_or(0, |t| t.max_capacity() - t.capacity()) as u64),
                                follow_up_depth: Some(follow_up_slot.len() as u64),
                                ..Default::default()
                            },
                        );
                        diagnostics_sample = now;
                    }
                }
                // Avoid splitting an in-progress assistant line.
                // Thinking needs no guard of its own: it never draws a
                // scrollback line (status-strip ticker only). During
                // dispatch, ToolCall has already flushed the stream buffer.
                if app.stream_buf.is_empty() {
                    drain_worker_routes(term, &mut route_notices)?;
                }
                if discovery_refresh.as_ref().is_some_and(|task| task.is_finished()) {
                    let mut g = agent_slot.lock().await;
                    if g.is_some() {
                        let _ = discovery_refresh.take();
                        refresh_account_routing(app, g.as_mut());
                    }
                }
                // Pick up a completed summarize task. The tick is
                // 120ms, which matches PI's UX for "quick actions"
                // completing without needing a fancy select! arm.
                if let Some(outcome) = poll_finished_task(&mut app.summarize_task).await {
                    match outcome {
                        Ok(outcome) => {
                            handle_action(
                                KeyAction::SummaryFinished(outcome),
                                app, term, &agent_slot,
                                &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                            ).await?;
                        }
                        Err(_join_err) => {
                            app.status_note = None;
                            app.pending_fork = None;
                            insert_line(term, Line::from(vec![
                                Span::styled(
                                    "[summarize task panicked — fork aborted]",
                                    Style::default().fg(Color::Red),
                                ),
                            ]))?;
                        }
                    }
                }
                // Same shape for a finished plugin command. It runs on
                // the blocking pool precisely so this arm keeps running
                // — awaiting the guest call inline would freeze the
                // ticker, the stream, and key handling at once.
                if let Some(outcome) = poll_finished_task(&mut app.command_task).await {
                    match outcome {
                        Ok((name, outcome)) => {
                            handle_action(
                                KeyAction::PluginCommandFinished { name, outcome },
                                app, term, &agent_slot,
                                &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                            ).await?;
                        }
                        Err(_join_err) => {
                            app.status_note = None;
                            insert_line(term, Line::from(vec![
                                Span::styled(
                                    "[plugin command panicked]",
                                    Style::default().fg(Color::Red),
                                ),
                            ]))?;
                        }
                    }
                }
                if let Some(result) = poll_finished_task(&mut app.compact_task).await {
                    // ISSUE #5: an idle pass that did nothing stays silent.
                    let idle_pass = app.idle_compact.take().is_some();
                    match result {
                        Ok(out) if idle_pass && !out.ran => {}
                        Ok(out) => {
                            handle_action(
                                KeyAction::CompactFinished(out),
                                app, term, &agent_slot,
                                &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                            ).await?;
                        }
                        Err(e) => {
                            crate::agent::compact_progress::abandon();
                            insert_line(term, Line::from(Span::styled(
                                format!("[compaction failed: {e}]"),
                                Style::default().fg(Color::Red),
                            )))?;
                        }
                    }
                }
                // Release buffered prompts as ordinary follow-ups. Do not
                // fill the steer channel while the event loop must drain events.
                if !compacting(app) {
                    follow_up_slot.append(&mut app.compact_queue);
                }
                if let Some(result) = poll_finished_task(&mut app.dream_task).await {
                    let outcome = result.unwrap_or_else(|e| Err(format!("Dream panicked: {e}")));
                    handle_action(
                        KeyAction::DreamFinished(outcome),
                        app, term, &agent_slot,
                        &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                    ).await?;
                }
                // `note!` lines — plugin `host-log`, provider retry
                // notices, hook diagnostics, `/new`'s config warnings.
                // While the TUI is up `note!` queues instead of writing
                // to stderr, because stderr lands in the region ratatui
                // manages and the next redraw wipes it (T4.7). This is
                // the drain that puts them in scrollback for good.
                //
                // Dim: these are diagnostics, and they must not read as
                // the model's words or as a plugin addressing the user
                // (`host-notify`, cyan, below).
                for line in crate::render::raw_tty::drain() {
                    insert_line(term, Line::from(vec![Span::styled(
                        line,
                        Style::default().fg(Color::DarkGray),
                    )]))?;
                }
                // Plugin `host-notify` lines. Drained here rather than
                // pushed from the host function because that function
                // is a synchronous wasmtime closure with no `Term` and
                // no channel to this loop (see `wasm::notify`).
                //
                // `insert_line` — NOT `note!`. Both now reach
                // scrollback (T4.7), but they arrive differently
                // styled and `host-notify` carries the plugin's
                // attribution, which is the distinction between a
                // plugin addressing the user and one logging.
                #[cfg(feature = "wasm")]
                for line in crate::wasm::notify::drain() {
                    // Cyan, distinct from assistant text (green) and
                    // from tool cards, so an attributed plugin line is
                    // not mistaken for the model's own words.
                    insert_line(term, Line::from(vec![Span::styled(
                        line,
                        Style::default().fg(Color::Cyan),
                    )]))?;
                }
                // Verbatim echoes owed for plugin messages that reached
                // a running turn (`host-send-user-message`). Drained
                // here for the same reason `host-notify` is: the host
                // function is a synchronous wasmtime closure with no
                // `Term`. No `cfg` — `plugin_send` is non-gated, and
                // without the feature this is always empty.
                //
                // `render_user_echo`, not `insert_line`: this text IS a
                // user message as far as the model is concerned, so it
                // must look like one. The attribution says whose.
                for p in crate::plugin_send::take_echoes() {
                    render_user_echo(term, &format!("[steer from {}] {}", p.plugin, p.text))?;
                }
                // Watch sidecar events: notices are queued (one per
                // watch) and only ever start a turn at a boundary pick
                // below; the rest are dim lines.
                drain_watch_events(term, app)?;
                if turn_task.is_none() {
                    finish_model_probe(term, app, &agent_slot).await?;
                }
                // A plugin message that arrived with no turn running
                // starts one. Without this the overflow queue would
                // only ever drain at the END of a turn, so a plugin
                // that spoke at `session_start` — before any turn had
                // ever run — would sit unheard until the user typed
                // something, which is the silent-drop shape all over
                // again.
                if compacting(app) || app.base_confirm.is_some() || app.quit_confirm.is_some() || app.profile_delete.is_some() || app.profile_editor.is_some() || app.account_panel.is_some() || app.profile_picker.is_some() || app.profile_wizard.is_some() || app.account_editor.is_some() || app.backup_prompt.is_some() || app.backup_import.is_some() {
                    // Nothing new starts while a modal setup or compaction is active.
                } else if app.status != Status::Streaming && turn_task.is_none() {
                    // Plugin messages never start a turn while the user
                    // is writing; agent reports do, without touching the
                    // editor (ISSUE #2). See `hold_unsolicited`.
                    let hold = app.hold_unsolicited(std::time::Instant::now());
                    let waiting = if hold { unsolicited_waiting(&app.watch_notices) } else { 0 };
                    if waiting != app.reports_waiting {
                        app.reports_waiting = waiting;
                        redraw(term, app)?;
                    }
                    if let Some(next) = pick_follow_up_held(None, &mut follow_up_slot, &mut agent_report_slot, &app.steer_ledger, &mut app.watch_notices, hold) {
                        handle_action(
                            next.into_action(),
                            app, term, &agent_slot,
                            &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                        ).await?;
                    }
                } else if app.status == Status::Streaming {
                    app.reports_waiting = 0;
                    // D-06: a background agent finished while the main
                    // agent is mid-turn. Deliver it as a
                    // `SteerMessage::FollowUp` at the next iteration
                    // boundary rather than between a tool call and its
                    // result; on a failed send (turn ending right now)
                    // the text is kept for the next idle pick, never
                    // lost, never duplicated.
                    send_agent_reports_to_turn(steer_tx_slot.as_ref(), &mut agent_report_slot);
                }
                // A bash call asking to run sudo (`crate::sudo`, mode
                // "ask"): show it and hold keys for the answer.
                if app.profile_delete.is_none() && app.quit_confirm.is_none() {
                    poll_sudo_request(term, app)?;
                }
                // The orchestrator's `ask_user`: open the overlay, or
                // close it when the asking turn went away.
                poll_ask_user(term, app)?;
                // /goal verdicts and retries, /loop iterations.
                let idle = app.status != Status::Streaming && turn_task.is_none() && !compacting(app) && app.base_confirm.is_none() && app.quit_confirm.is_none() && app.profile_delete.is_none() && app.profile_editor.is_none() && app.account_panel.is_none() && app.profile_picker.is_none() && app.profile_wizard.is_none() && app.account_editor.is_none() && app.backup_prompt.is_none() && app.backup_import.is_none();
                // ISSUE #5 (off by default): the quiet period starts when
                // the last turn/modal/compaction ends; then maybe compact.
                if app.idle_compact_after.is_some() {
                    let now = std::time::Instant::now();
                    let queues_empty = follow_up_slot.is_empty() && agent_report_slot.is_empty() && app.steer_ledger.is_empty() && app.watch_notices.is_empty();
                    if !idle || !queues_empty {
                        app.last_activity = now;
                    } else if idle_compact_due(app, idle, queues_empty, now) {
                        start_idle_compact(app, &agent_slot);
                    }
                }
                // A hand-off that waited for agents: go once everything
                // has settled (their reports normally arrive as a turn,
                // and that turn's end hands off; this covers the rest).
                if app.background_pending
                    && idle
                    && app.goal_eval.is_none()
                    && follow_up_slot.is_empty()
                    && agent_report_slot.is_empty()
                    && crate::agent_registry::global().is_none_or(|r| !r.has_pending_reports())
                    && live_agents(crate::agent_registry::global().as_deref()) == 0
                {
                    hand_off_to_background(term, app, &agent_slot, false, None).await?;
                }
                if let Some(r) = app.turn_retry.as_ref() {
                    let now = std::time::Instant::now();
                    if idle && now >= r.at && app.compact_queue.is_empty() && follow_up_slot.is_empty() {
                        let r = app.turn_retry.take().expect("checked");
                        clear_turn_retry_note(app);
                        app.turn_retries = r.attempt;
                        app.retry_turn_starting = true;
                        dim_line(term, &format!("↻ retrying the turn ({}/{MAX_TURN_RETRIES})", r.attempt))?;
                        handle_action(
                            KeyAction::StartTurn(TURN_RETRY_NUDGE.into()),
                            app, term, &agent_slot,
                            &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                        ).await?;
                    } else if app.status_note.as_deref().is_none_or(is_turn_retry_note) {
                        app.status_note = Some(turn_retry_note(r, now));
                    }
                }
                if let Some(text) = poll_goal_and_loop(term, app, &agent_slot, idle).await? {
                    handle_action(
                        KeyAction::StartTurn(text),
                        app, term, &agent_slot,
                        &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                    ).await?;
                }
                // Agents strip (D-07/UI-04): refresh the cached snapshot
                // ONLY here, on the tick — never from agent events or key
                // handling, so the strip can never race ahead of or
                // stall independent of the registry's own pace.
                if app.account_routing_stale {
                    if let Ok(mut g) = agent_slot.try_lock() {
                        if g.is_some() {
                            app.account_routing_stale = false;
                            refresh_account_routing(app, g.as_mut());
                        }
                    }
                }
                let was_empty = app.agents_view.is_empty();
                refresh_git_branch(app, std::time::Instant::now());
                let registry_snapshot = crate::agent_registry::global().map(|reg| reg.snapshot()).unwrap_or_default();
                app.agents_view.refresh(&registry_snapshot, std::time::Instant::now());
                let became_empty = !was_empty && app.agents_view.is_empty();
                reset_strip_expanded_on_became_empty(app, became_empty);
                // Deterministic watchdog over every live agent.
                let watch_wrote_scrollback = poll_watchdog(term, app, &agent_slot, idle)?;
                poll_agent_timelines(app, &registry_snapshot);
                // `⚙ N jobs` badge: peek, never conjure a manager.
                let job_views = crate::tool::job::JobManager::shared_peeked()
                    .map(|m| m.views())
                    .unwrap_or_default();
                app.jobs_indicator.refresh(&job_views, std::time::Instant::now());
                let watch_badge_changed = refresh_watch_badge(app);
                if app.panel_note_until.is_some_and(|t| std::time::Instant::now() >= t) {
                    app.panel_note_until = None;
                    app.status_note = None;
                }
                // The live agent panel follows its agent's transcript.
                if let Some(p) = app.agent_panel.as_mut() {
                    let snap = crate::agent_registry::global().map(|r| r.snapshot()).unwrap_or_default();
                    let entry = snap.iter().find(|e| e.id == p.view.id);
                    p.view.refresh(entry);
                }
                let compact_visible = crate::agent::compact_progress::snapshot(std::time::Instant::now()).is_some()
                    || crate::memory::dream_progress::snapshot().is_some();
                let compact_was_visible = std::mem::replace(&mut app.compact_shown, compact_visible);
                // Redraw when there's a live counter to update, the strip
                // has agents to show, or the strip just emptied out (so
                // it disappears instead of leaving a stale last frame).
                if app.turn_started_at.is_some()
                    || app.tool_started_at.is_some()
                    || app.status_note.is_some()
                    || app.goal.is_some()
                    || app.loop_state.is_some()
                    || !app.schedule.is_empty()
                    || !app.agents_view.is_empty()
                    || app.jobs_indicator.visible()
                    || watch_badge_changed
                    || became_empty
                    || app.agent_panel.is_some()
                    || watch_wrote_scrollback
                    || compact_visible
                    || compact_was_visible
                {
                    redraw(term, app)?;
                }
            }
            key = key_events.next() => {
                crate::diagnostics::ui_phase(crate::diagnostics::UiPhase::Keyboard);
                match key {
                    Some(Ok(Event::Key(k))) if k.kind == KeyEventKind::Press => {
                        app.last_activity = std::time::Instant::now();
                        let consumed = (app.ask_user.is_some() && handle_ask_user_key(term, app, k)?)
                            || (app.sudo_pending.is_some() && handle_sudo_key(term, app, k)?);
                        if !consumed {
                            let action = interpret_key(app, k);
                            // The user's own prompt resumes a paused goal.
                            if matches!(action, KeyAction::StartTurn(_)) {
                                if let Some(g) = app.goal.as_mut() {
                                    g.resume_on_user_prompt();
                                }
                                // Typed by the user: they are here to answer.
                                app.user_typed_turn = true;
                            }
                            handle_action(action, app, term, &agent_slot,
                                          &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot,
                                          &mut cancel, &mut turn_task).await?;
                        }
                    }
                    Some(Ok(Event::Paste(s))) if app.ask_user.is_some() => {
                        if let Some(a) = app.ask_user.as_mut() { a.view.paste(&s); }
                    }
                    Some(Ok(Event::Paste(s))) if app.account_editor.is_some() => {
                        if app.account_editor.as_ref().is_some_and(|f| f.editing && !f.confirm) { app.input.insert_str(&s); }
                    }
                    Some(Ok(Event::Paste(s))) if app.profile_editor.is_some() => {
                        if let Some(e) = app.profile_editor.as_mut() { e.paste(&s); }
                    }
                    Some(Ok(Event::Paste(s))) if app.account_panel.is_some() => {
                        if let Some(p) = app.account_panel.as_mut() { p.paste(&s); }
                    }
                    Some(Ok(Event::Paste(_))) if app.agent_panel.is_some() && app.agent_focus == crate::mode::agent_panel::Focus::Panel => {}
                    Some(Ok(Event::Paste(s))) if app.base_confirm.is_none() && app.jobs_confirm.is_none() && app.quit_confirm.is_none() && app.profile_delete.is_none() && app.backup_import.is_none() => {
                        paste_into_input(app, &s);
                        sync_palette(app);
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) => {}
                    None => return Ok(0),
                }
                redraw(term, app)?;
            }
            maybe_ev = recv_optional(&mut ag_rx) => {
                crate::diagnostics::ui_phase(crate::diagnostics::UiPhase::AgentEvent);
                match maybe_ev {
                    Some(ev) => {
                        // Fast workers may return before the next tick. Keep
                        // their routing notice ahead of the completed tool card.
                        if matches!(ev, AgentEvent::ToolResult { .. }) {
                            flush_stream_buf(term, app)?;
                            drain_worker_routes(term, &mut route_notices)?;
                        }
                        on_agent_event(term, app, ev)?;
                        redraw(term, app)?;
                    }
                    None => {
                        // Turn done. Flush buffers + any orphan pending bar
                        // (tool that didn't get to emit its result marker,
                        // e.g. turn was cancelled).
                        flush_stream_buf(term, app)?;
                        end_thinking(app);
                        drain_worker_routes(term, &mut route_notices)?;
                        // Every call still in flight is orphaned, not
                        // just the newest one — a cancelled parallel
                        // batch leaves several.
                        for (_, pending) in std::mem::take(&mut app.pending_tool_calls) {
                            // Muted amber (Indexed 137 #af875f) for
                            // interrupted state — Morandi warm tone.
                            let bg = Color::Indexed(137);
                            let bold = Style::default()
                                .bg(bg)
                                .fg(Color::Indexed(232))
                                .add_modifier(Modifier::BOLD);
                            let dim = Style::default()
                                .bg(bg)
                                .fg(Color::Indexed(235))
                                .add_modifier(Modifier::ITALIC);
                            insert_line_bg(term, Line::from(vec![
                                Span::styled(pending.leading, bold),
                                Span::styled(pending.body, bold),
                                Span::styled("  (interrupted)", dim),
                            ]), Some(bold))?;
                        }
                        ag_rx = None;
                        cancel = None;
                        app.status = Status::Idle;
                        app.turn_started_at = None;
                        // The force-insert merge target is gone with
                        // the request (todo-0.19.1 §5); the next turn
                        // sets its own.
                        app.turn_prompt = None;
                        app.tool_started_at = None;
                        app.status_note = None;
                        // Esc / Ctrl+C during streaming → mark the turn
                        // as aborted in the transcript, PI-style. See
                        // interactive-mode.ts:3040-3045 where PI emits
                        // "Operation aborted" for stopReason=="aborted".
                        let withdrawn = std::mem::take(&mut app.chat_withdrawn);
                        let uncommitted = withdrawn || app.pending_chat.is_some();
                        recover_pending_chat(app);
                        let was_cancelled = app.turn_was_cancelled;
                        let mut turn_error: Option<String> = None;
                        if app.turn_was_cancelled {
                            app.turn_was_cancelled = false;
                            let mut aborted = vec![
                                Span::styled(
                                    "Operation aborted",
                                    Style::default()
                                        .fg(Color::Indexed(131))
                                        .add_modifier(Modifier::ITALIC),
                                ),
                            ];
                            // The turn is over, the agents are not: say so
                            // where it stays on screen.
                            let live = live_agents(crate::agent_registry::global().as_deref());
                            if live > 0 {
                                aborted.push(Span::styled(
                                    format!(
                                        "  ({} still running — /agents stop to stop them)",
                                        agents_phrase(live)
                                    ),
                                    Style::default().fg(Color::DarkGray),
                                ));
                            }
                            insert_line(term, Line::from(aborted))?;
                        }
                        refresh_status(app, &agent_slot).await;
                        if let Some(t) = turn_task.take() {
                            match t.await {
                                Ok(Ok(_)) => {
                                    // v0.12: pull the post-turn snapshot
                                    // (usage_total, context_chars, turn
                                    // count) into `app` so the footbar
                                    // reflects what just happened. Without
                                    // this the status line kept showing
                                    // pre-turn values -- `0` tokens,
                                    // stale context size -- until the
                                    // next /new, /resume, /model, or
                                    // explicit compaction fires. Status
                                    // data lives in agent.usage_total and
                                    // agent.context.estimate_chars();
                                    // `refresh_status` is the one place
                                    // that copies both.
                                    refresh_status(app, &agent_slot).await;
                                    // A turn cut short by a loop limit ends
                                    // like a finished one; say which it was
                                    // (print mode reports it as
                                    // `limit_reached`, the TUI said nothing).
                                    let notice = {
                                        let g = agent_slot.lock().await;
                                        g.as_ref().and_then(|a| {
                                            turn_limit_notice(a.last_limit_hit(), a.limits.max_turns)
                                        })
                                    };
                                    if let Some(n) = notice {
                                        insert_line(term, Line::from(vec![Span::styled(
                                            n,
                                            Style::default().fg(Color::Yellow),
                                        )]))?;
                                    }
                                }
                                Ok(Err(e)) => {
                                    // Refresh before showing the error so
                                    // any partial usage accumulated before
                                    // the failure is visible.
                                    refresh_status(app, &agent_slot).await;
                                    insert_line(term, Line::from(vec![
                                        Span::styled(format!("[error: {e}]"),
                                            Style::default().fg(Color::Red)),
                                    ]))?;
                                    turn_error = Some(e);
                                }
                                Err(join_err) => {
                                    refresh_status(app, &agent_slot).await;
                                    insert_line(term, Line::from(vec![
                                        Span::styled(format!("[turn panic: {join_err}]"),
                                            Style::default().fg(Color::Red)),
                                    ]))?;
                                    turn_error = Some(format!("turn panic: {join_err}"));
                                }
                            }
                        }
                        finish_model_probe(term, app, &agent_slot).await?;
                        // Blank separator between turns.
                        insert_line(term, Line::from(""))?;
                        redraw(term, app)?;

                        // v0.11.0: auto-start the next turn instead of
                        // idling back to the prompt (Pi's
                        // getFollowUpMessages semantic). Two sources
                        // feed this, and they cannot both be one field:
                        // a `SteerMessage::FollowUp` handled inside the
                        // turn lands on `agent.pending_follow_ups`, but a
                        // steer that missed its turn is noticed out here,
                        // in a window where the agent has been taken out
                        // of the slot and cannot be written to.
                        //
                        // v0.12 adds a THIRD source, last of the three:
                        // see `pick_follow_up_held`.
                        let from_agent = {
                            let mut g = agent_slot.lock().await;
                            g.as_mut().and_then(|a| a.pending_follow_ups.pop_front())
                        };
                        follow_up_slot.append(&mut app.compact_queue);
                        // Same typing guard as the idle ticker: plugin messages
                        // wait for the user, agent reports do not (ISSUE #2).
                        let hold = app.hold_unsolicited(std::time::Instant::now());
                        let follow_up = pick_follow_up_held(from_agent, &mut follow_up_slot, &mut agent_report_slot, &app.steer_ledger, &mut app.watch_notices, hold);
                        // /loop: a finished iteration schedules the next.
                        after_loop_iteration(term, app, was_cancelled || withdrawn, turn_error.as_deref())?;
                        // A scheduled task's turn is over: the next turn is attended again.
                        app.schedule_turn = false;
                        app.watch_turn = false;
                        if app.background_pending && (was_cancelled || uncommitted) {
                            app.background_pending = false;
                            app.background_note = None;
                            dim_line(term, "◐ background hand-off cancelled")?;
                        }
                        if uncommitted && app.goal.is_some() {
                            after_goal_turn(term, app, &agent_slot, true, None).await?;
                        }
                        if let Some(next) = follow_up {
                            handle_action(
                                next.into_action(),
                                app, term, &agent_slot,
                                &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                            ).await?;
                        } else if app.background_pending
                            && live_agents(crate::agent_registry::global().as_deref()) == 0
                        {
                            // /background asked mid-turn: the worker
                            // judges this turn (or retries it).
                            let live = app.goal.as_ref().is_some_and(|g| g.paused.is_none());
                            let needs_eval = live && turn_error.is_none();
                            let retry = turn_error.as_deref().filter(|_| live).and_then(|e| {
                                app.goal.as_ref().map(|g| crate::goal::retry_prompt(&g.condition, e))
                            });
                            hand_off_to_background(term, app, &agent_slot, needs_eval, retry).await?;
                        } else if uncommitted {
                            // The original prompt is a draft, not a retry candidate.
                        } else if let Some(r) = turn_error.as_deref()
                            .filter(|_| !was_cancelled && app.goal.is_none() && app.loop_state.is_none())
                            .and_then(|e| plan_turn_retry(e, app.turn_retries, std::time::Instant::now()))
                        {
                            // A plain interactive turn hit a transient
                            // provider error: retry it after a wait.
                            // Goal and loop turns keep their own retry.
                            app.status_note = Some(turn_retry_note(&r, std::time::Instant::now()));
                            app.turn_retry = Some(r);
                        } else {
                            // /goal: judge the turn (or retry / pause).
                            // Skipped when a follow-up just started:
                            // that turn's end is judged instead.
                            after_goal_turn(term, app, &agent_slot, was_cancelled, turn_error).await?;
                        }
                        redraw(term, app)?;
                    }
                }
            }
        }
    }
}
