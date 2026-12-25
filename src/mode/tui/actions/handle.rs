use crate::mode::theme::SECTION;
use crate::mode::tui::*;

pub(in crate::mode::tui) async fn handle_action(
    action: KeyAction,
    app: &mut App,
    term: &mut Term,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    ag_rx: &mut Option<mpsc::Receiver<AgentEvent>>,
    steer_tx: &mut Option<mpsc::Sender<SteerMessage>>,
    // Text the user typed mid-stream that arrived too late to steer.
    // Drained by the turn-completion handler, which starts it as the
    // next turn instead of letting it vanish.
    follow_up: &mut std::collections::VecDeque<QueuedTurn>,
    cancel: &mut Option<CancellationToken>,
    turn_task: &mut Option<tokio::task::JoinHandle<Result<String, String>>>,
) -> Result<()> {
    if turn_policy::turn_busy(app, turn_task.is_some())
        && matches!(
            turn_policy::classify(&action),
            turn_policy::TurnClass::Deferred | turn_policy::TurnClass::NeedsIdle
        )
    {
        return goal_line(
            term,
            "A turn is in progress; wait for it to finish before running this command.",
            Color::Yellow,
        );
    }
    // ISSUE #5: user input wins over an idle compaction. The pass yields
    // before committing; the input below queues in `compact_queue` as
    // usual and is released, unchanged, as soon as the task returns.
    if matches!(
        action,
        KeyAction::StartTurn(_)
            | KeyAction::NoticeTurn(_)
            | KeyAction::ChatTurn { .. }
            | KeyAction::SteerTurn(_)
            | KeyAction::NewSession
            | KeyAction::ResumeSession(_)
            | KeyAction::ApplyImport(_)
            | KeyAction::ForkChosen(..)
    ) {
        app.last_activity = std::time::Instant::now();
        if let Some(token) = app.idle_compact.as_ref() {
            token.cancel();
        }
    }
    // A pending turn retry belongs to the session it failed in.
    if matches!(
        action,
        KeyAction::NewSession
            | KeyAction::ResumeSession(_)
            | KeyAction::ApplyImport(_)
            | KeyAction::ForkChosen(..)
    ) {
        cancel_turn_retry(app);
    }
    match action {
        // The agent is out of its slot while `/compact` runs.
        KeyAction::NewSession
        | KeyAction::ResumeSession(_)
        | KeyAction::ApplyImport(_)
        | KeyAction::ForkChosen(..)
            if compacting(app) || !app.compact_queue.is_empty() =>
        {
            dim_line(
                term,
                "  (compaction is running — try again when it finishes)",
            )?;
        }
        KeyAction::Nothing => {}
        KeyAction::Exit => exit_now(term, app)?,
        KeyAction::RequestQuit => {
            let work = live_work();
            match request_quit(app, work) {
                Some(KeyAction::QuitStop(work)) => quit_stop(term, app, agent_slot, work)?,
                Some(KeyAction::QuitKeep(work)) => quit_keep(term, app, agent_slot, work)?,
                Some(_) => exit_now(term, app)?,
                // The confirmation overlay opened; the next redraw shows it.
                None => {}
            }
        }
        KeyAction::QuitStop(work) => quit_stop(term, app, agent_slot, work)?,
        KeyAction::QuitKeep(work) => quit_keep(term, app, agent_slot, work)?,
        KeyAction::ShowBase => {
            let text = match crate::paths::nanopi_home() {
                Some(root) => {
                    let root = std::path::absolute(&root).unwrap_or(root);
                    let source = crate::paths::base_override().map_or("", |(name, _)| name);
                    let suffix = if source.is_empty() {
                        String::new()
                    } else {
                        format!(" (from {source})")
                    };
                    format!(
                        "Global data directory: {}{suffix}",
                        agents_strip::sanitize(&root.display().to_string())
                    )
                }
                None => "Cannot resolve the global data directory".to_owned(),
            };
            dim_line(term, &text)?;
        }
        KeyAction::BaseUsage => dim_line(term, BASE_USAGE)?,
        KeyAction::RequestBaseMove(path) => {
            if base_move_busy(app, turn_task.is_some()) {
                return goal_line(
                    term,
                    "base migration requires an idle session with no running agents or jobs",
                    Color::Yellow,
                );
            }
            match crate::base::Move::prepare(&path, &app.cwd) {
                Ok(plan) => {
                    let from = agents_strip::sanitize(&plan.source().display().to_string());
                    let to = agents_strip::sanitize(&plan.destination().display().to_string());
                    goal_line(
                        term,
                        &format!("Move all global NanoPi data from {from} to {to}?"),
                        Color::Yellow,
                    )?;
                    dim_line(term, "The original directory will be gone. Stop other NanoPi clients, background workers and scheduled Dream jobs first.")?;
                    dim_line(term, "Confirm with y: NanoPi will exit after the move. Restart to apply. Enter / Esc / n cancels.")?;
                    app.status_note = Some("migrate global base? [y/N]".into());
                    app.base_confirm = Some(plan);
                }
                Err(e) => goal_line(
                    term,
                    &format!(
                        "base migration: {}",
                        agents_strip::sanitize(&format!("{e:#}"))
                    ),
                    Color::Yellow,
                )?,
            }
        }
        KeyAction::ConfirmBaseMove(plan) => {
            app.status_note = None;
            if base_move_busy(app, turn_task.is_some()) {
                return goal_line(
                    term,
                    "base migration cancelled: the session is no longer idle",
                    Color::Yellow,
                );
            }
            app.base_move = Some(plan);
            app.should_exit = true;
        }
        KeyAction::CancelBaseMove => {
            app.status_note = None;
            dim_line(term, "Base migration cancelled.")?;
        }
        KeyAction::CancelTurn => {
            cancel_turn(
                app,
                cancel.as_ref(),
                crate::agent_registry::global().as_deref(),
            );
        }
        // todo-0.19.1 §5 (T6): cancel the running model request and
        // resend its prompt merged with the oldest Queued prompt as
        // ONE request. Re-checked here rather than trusted from the
        // keymap: the token lives in this function's scope.
        KeyAction::ForceInsertQueued => {
            if force_insert(
                app,
                cancel.as_ref(),
                follow_up,
                crate::agent_registry::global().as_deref(),
            ) {
                dim_line(
                    term,
                    "  (force-insert: current request cancelled — merged prompt queued for resend)",
                )?;
            }
        }
        KeyAction::GoalLoopUsage(msg) => {
            for l in msg.lines() {
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        l.to_string(),
                        Style::default().fg(Color::Yellow),
                    )]),
                )?;
            }
        }
        KeyAction::Goal(cmd) => {
            if let Some(text) = handle_goal_cmd(term, app, agent_slot, cmd)? {
                if app.status != Status::Streaming && turn_task.is_none() {
                    Box::pin(handle_action(
                        KeyAction::NoticeTurn(text),
                        app,
                        term,
                        agent_slot,
                        ag_rx,
                        steer_tx,
                        follow_up,
                        cancel,
                        turn_task,
                    ))
                    .await?;
                } else {
                    dim_line(
                        term,
                        "  (a turn is running — the goal is checked when it ends)",
                    )?;
                }
            }
        }
        KeyAction::Loop(cmd) => handle_loop_cmd(term, app, cmd)?,
        KeyAction::GoalInline {
            preamble,
            condition,
        } => {
            // The same alignment interview as `/goal`, with the text the
            // user wrote before the `/goal` line sent only once the
            // goal is confirmed — nothing runs before that.
            let lines = begin_goal_prep(app, condition, preamble, goal_scout(agent_slot));
            print_prep_lines(term, lines)?;
            spawn_goal_interview(app, agent_slot);
        }
        KeyAction::CancelGoalPrep => {
            if let Some(p) = app.goal_prep.take() {
                close_open_ask_user(app);
                app.goal_kickoff = None;
                goal_line(
                    term,
                    &format!("◎ goal not started — alignment cancelled: {}", p.condition),
                    Color::Yellow,
                )?;
                let lines = restore_previous_goal(app, p.previous, &p.condition);
                print_prep_lines(term, lines)?;
            }
        }
        KeyAction::OpenAgentPanel(id) => open_agent_panel(term, app, &id)?,
        KeyAction::CloseAgentPanel => close_agent_panel(term, app)?,
        KeyAction::CloseAgentPanelLegacy => {
            close_agent_panel(term, app)?;
            dim_line(
                term,
                "  `/agents close` was renamed to `/agents close-panel`; the old name goes away next release",
            )?;
        }
        KeyAction::CycleAgentPanel(delta) => cycle_agent_panel(term, app, delta)?,
        KeyAction::ScrollAgentPanel(pages) => {
            if let Some(v) = app.trace_view.as_mut() {
                v.scroll_mut().page(pages);
            } else if let Some(view) = app.agent_panel.as_mut().and_then(|p| p.view.as_mut()) {
                view.scroll(pages);
            }
        }
        KeyAction::ScrollAgentPanelLines(rows) => {
            if let Some(v) = app.trace_view.as_mut() {
                v.lines(&app.trace, rows);
            } else if let Some(view) = app.agent_panel.as_mut().and_then(|p| p.view.as_mut()) {
                view.scroll_rows(rows);
            }
        }
        KeyAction::CyclePanelTab(delta) => {
            if let Some(v) = app.trace_view.as_mut() {
                v.switch_tab();
            } else if let Some(view) = app.agent_panel.as_mut().and_then(|p| p.view.as_mut()) {
                view.cycle_tab(delta);
            }
        }
        KeyAction::ScrollAgentPanelTop => {
            if let Some(v) = app.trace_view.as_mut() {
                v.home(&app.trace);
            } else if let Some(view) = app.agent_panel.as_mut().and_then(|p| p.view.as_mut()) {
                view.scroll_to_top();
            }
        }
        KeyAction::ScrollAgentPanelBottom => {
            if let Some(v) = app.trace_view.as_mut() {
                v.end();
            } else if let Some(view) = app.agent_panel.as_mut().and_then(|p| p.view.as_mut()) {
                view.scroll_to_bottom();
            }
        }
        KeyAction::ToggleAgentPanelDetail => {
            if let Some(view) = app.agent_panel.as_mut().and_then(|p| p.view.as_mut()) {
                view.toggle_detail();
            }
        }
        KeyAction::SelectAgentPanelRequest(delta) => {
            if let Some(view) = app.agent_panel.as_mut().and_then(|p| p.view.as_mut()) {
                view.select_request(delta);
            }
        }
        KeyAction::SwitchAgentPanelTab => {
            if let Some(v) = app.trace_view.as_mut() {
                v.switch_tab();
            } else if let Some(view) = app.agent_panel.as_mut().and_then(|p| p.view.as_mut()) {
                view.switch_tab();
            }
        }
        KeyAction::Effort(EffortCmd::Set(level)) => {
            apply_effort(term, app, agent_slot, level).await?
        }
        KeyAction::Personality(PersonalityCmd::Set(p)) => {
            apply_personality(term, app, agent_slot, p).await?
        }
        KeyAction::Personality(PersonalityCmd::Show) => {
            let line = match app.personality {
                None => "personality: (unset — default behavior)".to_string(),
                Some(p) => format!(
                    "personality: {} · {}",
                    p.label(),
                    personality_description(p)
                ),
            };
            goal_line(term, &line, SECTION)?;
            dim_line(term, &format!("  {PERSONALITY_USAGE}"))?;
            dim_line(
                term,
                "  per session, restored on resume · agents dispatched later get the current mode in their brief",
            )?;
        }
        KeyAction::Effort(EffortCmd::Show) => {
            let level = app.thinking;
            let model = app.model.clone();
            goal_line(term, &format!("effort: {}", effort_label(level)), SECTION)?;
            dim_line(
                term,
                &format!(
                    "  {model} receives: {}",
                    crate::agent::thinking::describe(&model, level)
                ),
            )?;
            dim_line(
                term,
                &format!("  {EFFORT_USAGE} · Shift+Tab cycles · /settings sets the default"),
            )?;
        }
        KeyAction::Memory(arg) => {
            let endpoint = app
                .session_conn
                .as_ref()
                .map(|(_, url, _)| url.clone())
                .unwrap_or_default();
            use crate::memory::MemoryCommandOutput;
            match crate::memory::command(&arg, &endpoint) {
                Ok(MemoryCommandOutput::Status(status)) => {
                    print_status(term, memory_status_lines(&status, status_width(term)))?
                }
                Ok(MemoryCommandOutput::Text(text)) => {
                    text.lines().try_for_each(|l| dim_line(term, l))?
                }
                Err(e) => goal_line(term, &format!("memory: {e:#}"), Color::Yellow)?,
            }
        }
        KeyAction::Dream(arg) => {
            let local = matches!(
                arg.split_whitespace().next(),
                Some("status" | "log" | "schedule")
            );
            if local {
                let endpoint = agent_slot
                    .lock()
                    .await
                    .as_ref()
                    .map(|a| a.base_url.clone())
                    .unwrap_or_default();
                match crate::memory::dream_plan(&arg, &endpoint, &app.model) {
                    Ok(crate::memory::DreamPlan::Print(text)) => {
                        let width = term.size().map(|r| r.width).unwrap_or(80) as usize;
                        for line in dream_text_lines(&text, width) {
                            insert_line(term, line)?;
                        }
                    }
                    Err(e) => goal_line(term, &format!("dream: {e:#}"), Color::Yellow)?,
                    Ok(crate::memory::DreamPlan::Run(_)) => unreachable!("local Dream command"),
                }
                return Ok(());
            }
            // During a turn the agent is out of its slot; the connection
            // cached on the tick serves just as well, so Dream can start
            // mid-turn.
            let conn = agent_slot
                .lock()
                .await
                .as_ref()
                .map(|a| (a.model.clone(), a.base_url.clone(), a.api_key.clone()))
                .or_else(|| app.session_conn.clone());
            let Some((model, base_url, api_key)) = conn else {
                return goal_line(
                    term,
                    "dream: a turn is in flight — try again once it finishes",
                    Color::Yellow,
                );
            };
            match crate::memory::dream_plan(&arg, &base_url, &model) {
                Err(e) => goal_line(term, &format!("dream: {e:#}"), Color::Yellow)?,
                Ok(crate::memory::DreamPlan::Print(text)) => {
                    let width = term.size().map(|r| r.width).unwrap_or(80) as usize;
                    for line in dream_text_lines(&text, width) {
                        insert_line(term, line)?;
                    }
                }
                Ok(crate::memory::DreamPlan::Run(opts)) => {
                    if app.dream_task.is_some() {
                        return goal_line(term, "dream: already running", Color::Yellow);
                    }
                    let provider = session_provider(app, &base_url, &api_key, &model);
                    insert_line(term, Line::from(vec![
                        Span::styled("◆ ", Style::default().fg(Color::Magenta).add_modifier(Modifier::BOLD)),
                        Span::styled("Dream started", Style::default().add_modifier(Modifier::BOLD)),
                        Span::styled(format!(" · {model} · progress shows above the input; you can keep working"), Style::default().fg(Color::DarkGray)),
                    ]))?;
                    app.dream_task = Some(tokio::spawn(async move {
                        crate::memory::dream_run(provider, base_url, model, opts)
                            .await
                            .map_err(|e| format!("{e:#}"))
                    }));
                }
            }
        }
        KeyAction::DreamFinished(outcome) => {
            let width = term.size().map(|r| r.width).unwrap_or(80) as usize;
            let lines = match &outcome {
                Ok(report) => dream_report_lines(report, width),
                Err(e) => dream_failure_lines(e),
            };
            insert_line(term, Line::from(""))?;
            for line in lines {
                insert_line(term, line)?;
            }
        }
        KeyAction::Background(arg) => {
            let arg = arg.trim();
            if arg == "list" || arg == "ls" {
                let home = crate::paths::nanopi_home().unwrap_or_default();
                let states = crate::background::list_in(&home);
                for l in crate::background::list_lines(
                    &states,
                    crate::background::unix_now(),
                    crate::background::is_running,
                ) {
                    goal_line(term, &l, Color::Magenta)?;
                }
            } else if arg == "cancel" {
                if std::mem::take(&mut app.background_pending) {
                    app.background_note = None;
                    goal_line(term, "◐ background hand-off cancelled", Color::Magenta)?;
                } else {
                    goal_line(term, "◐ no background hand-off waiting", Color::DarkGray)?;
                }
            } else if !arg.is_empty() && arg != "now" {
                goal_line(term, BACKGROUND_USAGE, Color::Yellow)?;
            } else if let Some(why) = background_refusal(app) {
                goal_line(term, &why, Color::Yellow)?;
            } else {
                let reg = crate::agent_registry::global();
                let live = live_agents(reg.as_deref());
                if arg == "now" && live > 0 {
                    // Agents are children of this process and would die
                    // with it anyway: stop them, and tell the worker
                    // which ones, so it can dispatch them again.
                    let stopped = reg
                        .as_ref()
                        .map(|r| stop_agents_for_handoff(r))
                        .unwrap_or_default();
                    goal_line(
                        term,
                        &format!("◐ stopped {} for the hand-off", agents_phrase(live)),
                        Color::Magenta,
                    )?;
                    app.background_note = Some(stopped);
                }
                let live = live_agents(reg.as_deref());
                let busy =
                    app.status == Status::Streaming || turn_task.is_some() || compacting(app);
                if busy || live > 0 {
                    app.background_pending = true;
                    let when = match (busy, live > 0) {
                        (_, true) => format!(
                            "once {} report{} and the turn ends",
                            agents_phrase(live),
                            if live == 1 { "s" } else { "" }
                        ),
                        _ => "when this turn ends".to_string(),
                    };
                    goal_line(
                        term,
                        &format!("◐ going to the background {when} — the TUI then quits by itself"),
                        Color::Magenta,
                    )?;
                    dim_line(term, "  /background now stops the agents and goes at once · /background cancel · Esc cancels a running turn and the hand-off")?;
                } else {
                    // Idle. A check in flight is redone by the worker.
                    let needs_eval = app.goal_eval.is_some();
                    abort_goal_eval(app);
                    if app.status_note.as_deref() == Some("◎ checking the goal…") {
                        app.status_note = None;
                    }
                    hand_off_to_background(term, app, agent_slot, needs_eval, None).await?;
                }
            }
        }
        KeyAction::ExpandLastTool => {
            // Only expand once per source. Priority: tool result first
            // (matches historical behavior), otherwise the last skill
            // block. Expand-once model — collapse-back is BACKLOG.md.
            let tool = match app.last_tool_output.take() {
                Some(l) if !l.expanded => Some(l),
                other => {
                    app.last_tool_output = other;
                    None
                }
            };
            if let Some(l) = tool {
                render_tool_expansion(term, &l.content, l.is_error)?;
                app.last_tool_output = None;
            } else {
                let skill = match app.last_skill_block.take() {
                    Some(s) if !s.expanded => Some(s),
                    other => {
                        app.last_skill_block = other;
                        None
                    }
                };
                if let Some(s) = skill {
                    render_skill_expansion(term, &s)?;
                    app.last_skill_block = None;
                }
            }
        }
        KeyAction::ToggleAgentsStrip if !app.collapsed_reports.is_empty() => {
            while let Some(report) = app.collapsed_reports.pop_front() {
                render_user_echo(term, &expand_agent_report(&report), false, None)?;
            }
        }
        KeyAction::ToggleAgentsStrip => {
            // D-05/UI-03: no-op with no agents — nothing to expand, and
            // this must never become a reason to redraw or touch the
            // registry.
            if !app.agents_view.is_empty() {
                app.agents_strip_expanded = !app.agents_strip_expanded;
                if app.agents_strip_expanded {
                    let width = term.size().map(|r| r.width).unwrap_or(80).max(1) as usize;
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            "── agents ──",
                            Style::default().fg(Color::DarkGray),
                        )]),
                    )?;
                    for text in agents_detail_block(app, width) {
                        insert_line(term, Line::from(vec![Span::raw(text)]))?;
                    }
                }
            }
        }
        KeyAction::ToggleTracePanel => toggle_trace_panel(term, app)?,
        KeyAction::ExpandTraceCall => {
            if let Some(v) = app.trace_view.as_mut() {
                v.toggle_expand(&app.trace);
            }
        }
        KeyAction::CollapseAgentsStrip => {
            app.agents_strip_expanded = false;
        }
        KeyAction::OpenModelPicker => open_model_picker(term, app, agent_slot).await?,
        KeyAction::RefreshModels(id) => {
            refresh_models(term, id.as_deref()).await?;
            refresh_account_routing(app, agent_slot.lock().await.as_mut());
            open_model_picker(term, app, agent_slot).await?;
        }
        KeyAction::CycleThinking => {
            use crate::agent::thinking::ThinkingLevel;
            let current = {
                let g = agent_slot.lock().await;
                match g.as_ref() {
                    Some(a) => a.context.thinking,
                    None => return Ok(()),
                }
            };
            // Cycle: auto → Minimal → Low → Medium → High → Xhigh → Max → auto
            let next: Option<ThinkingLevel> = match current {
                None => Some(ThinkingLevel::Minimal),
                Some(ThinkingLevel::Minimal) => Some(ThinkingLevel::Low),
                Some(ThinkingLevel::Low) => Some(ThinkingLevel::Medium),
                Some(ThinkingLevel::Medium) => Some(ThinkingLevel::High),
                Some(ThinkingLevel::High) => Some(ThinkingLevel::Xhigh),
                Some(ThinkingLevel::Xhigh) => Some(ThinkingLevel::Max),
                Some(ThinkingLevel::Max) => None,
            };
            apply_effort(term, app, agent_slot, next).await?;
        }
        KeyAction::SwapModel(choice) => {
            // Replacing the selection makes any previous result irrelevant,
            // even when the new selection is the already-active model.
            app.model_probe = None;
            let endpoint = {
                let g = agent_slot.lock().await;
                let Some(a) = g
                    .as_ref()
                    .filter(|_| app.status != Status::Streaming && !compacting(app))
                else {
                    return command_lines(
                        term,
                        ["model: wait for the current turn to finish".into()],
                    );
                };
                match picked_endpoint(choice, app, a) {
                    Ok(ep) if a.model == ep.model && app.account_id == ep.account_id => {
                        return command_lines(term, ["model: already selected".into()]);
                    }
                    Ok(ep) => ep,
                    Err(e) => return command_lines(term, [format!("model: {e}")]),
                }
            };
            command_lines(
                term,
                [format!("[probing {}…]", model_probe_label(&endpoint))],
            )?;
            app.model_probe = Some(ModelProbe::start(endpoint));
        }
        KeyAction::BackupImport(ev) => backup_import_event(term, app, ev).await?,
        KeyAction::ProfileEditor(ev) => profile_editor_event(term, app, agent_slot, ev).await?,
        KeyAction::AccountPanel(ev) => account_panel_event(term, app, agent_slot, ev).await?,
        KeyAction::Backup(arg) => {
            if app.status == Status::Streaming || compacting(app) {
                command_lines(term, ["backup: wait for the current turn to finish".into()])?;
            } else {
                start_backup(term, app, &arg)?;
            }
        }
        KeyAction::Stats(arg) => command_lines(term, stats_command_lines(&arg, &app.cwd))?,
        KeyAction::Account(arg) => {
            let mut slot = agent_slot.lock().await;
            let mutating = matches!(
                arg.split_whitespace().next(),
                Some("add" | "edit" | "remove" | "import")
            );
            if mutating && (slot.is_none() || app.status == Status::Streaming || compacting(app)) {
                command_lines(
                    term,
                    ["account: wait for the current turn to finish".into()],
                )?;
            } else {
                let changed = handle_account_command(term, app, &arg).await?;
                if changed {
                    app.model_probe = None;
                    refresh_account_routing(app, slot.as_mut());
                }
            }
        }
        KeyAction::NewSession
        | KeyAction::OpenResumePicker
        | KeyAction::ResumeSession(_)
        | KeyAction::ShowCurrentName
        | KeyAction::ApplyName(_)
        | KeyAction::ListSessions
        | KeyAction::CleanSessions(_) => {
            return session_actions(action, app, term, agent_slot).await;
        }
        KeyAction::SessionsUsage(msg) => {
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    msg,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )]),
            )?;
        }
        KeyAction::Jobs(_)
        | KeyAction::JobsUsage(_)
        | KeyAction::JobsCancelConfirmed(_)
        | KeyAction::JobsCancelDeclined => {
            return jobs_commands(action, app, term).await;
        }
        KeyAction::Watch(_) | KeyAction::WatchUsage(_) => {
            return watch_commands(action, app, term);
        }
        KeyAction::CleanAgents(_)
        | KeyAction::ListAgents
        | KeyAction::OpenAgentsPicker
        | KeyAction::ContinueAgent { .. }
        | KeyAction::TransferAgent { .. }
        | KeyAction::MergeAgent(_)
        | KeyAction::ResolveAgent(_)
        | KeyAction::StopAgents(_)
        | KeyAction::ShowWorkerUsage
        | KeyAction::AgentsUsage(_)
        | KeyAction::SetOrchestrator(_)
        | KeyAction::ShowOrchestrator
        | KeyAction::OrchestratorUsage(_) => {
            return agent_commands(action, app, term, agent_slot).await;
        }
        KeyAction::CopyLastReply => {
            // Find the last Assistant text block in context.
            let last_reply = app.last_reply.clone();
            match last_reply {
                Some(text) => {
                    // OSC 52 clipboard write. Modern terminals (iTerm2,
                    // Alacritty, WezTerm, tmux with `set-clipboard on`,
                    // most native emulators) honor this. Fallback: user
                    // sees the escape output visibly if the terminal
                    // strips it, no harm done.
                    use base64::Engine;
                    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
                    use std::io::Write;
                    // Write to stdout so crossterm's raw-mode-managed
                    // TTY handles it; the sequence is invisible.
                    let _ = write!(std::io::stdout(), "\x1b]52;c;{}\x1b\\", b64);
                    let _ = std::io::stdout().flush();
                    let preview: String = text
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(60)
                        .collect();
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("[copied last reply ({} bytes) — {}]", text.len(), preview),
                            Style::default().fg(SECTION).add_modifier(Modifier::ITALIC),
                        )]),
                    )?;
                }
                None => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            "[/copy: no assistant reply to copy yet]",
                            Style::default()
                                .fg(Color::DarkGray)
                                .add_modifier(Modifier::ITALIC),
                        )]),
                    )?;
                }
            }
        }
        KeyAction::ApplyExport(_) | KeyAction::ApplyImport(_) => {
            return export_import_actions(action, app, term, agent_slot).await;
        }
        KeyAction::ShowHotkeys
        | KeyAction::ShowSettings
        | KeyAction::ShowKeybindings
        | KeyAction::ShowSkills
        | KeyAction::ShowTestImage
        | KeyAction::ShowImage(_)
        | KeyAction::ShowMcp
        | KeyAction::ShowTools(_) => {
            return show_actions(action, app, term, agent_slot).await;
        }
        KeyAction::OpenForkPicker
        | KeyAction::ForkChosen(..)
        | KeyAction::SummaryChosen(_)
        | KeyAction::RunCustomSummary(_)
        | KeyAction::SummaryFinished(_)
        | KeyAction::CancelPendingFork => {
            return fork_summary_actions(action, app, term, agent_slot).await;
        }
        KeyAction::Reload => {
            handle_reload(term, app, agent_slot).await?;
        }
        KeyAction::Profile(cmd) => {
            handle_profile(term, app, agent_slot, cmd).await?;
        }
        KeyAction::ProfileWizardInput(text) => {
            if app.backup_prompt.is_some() {
                backup_prompt_input(term, app, text).await?;
            } else if app.account_editor.is_some() {
                account_editor_input(term, app, &text)?;
            } else if let Some(names) = &app.profile_picker {
                let choice = text.trim();
                if choice.is_empty() {
                    app.profile_picker = None;
                    app.status_note = None;
                    return Ok(());
                }
                let selected = if let Ok(n) = choice.parse::<usize>() {
                    n.checked_sub(1).and_then(|i| names.get(i)).cloned()
                } else {
                    names.iter().find(|n| n.as_str() == choice).cloned()
                };
                if let Some(name) = selected {
                    app.profile_picker = None;
                    app.status_note = None;
                    match crate::paths::nanopi_home() {
                        Some(home) => {
                            handle_profile_use(term, app, agent_slot, &home, &name, true).await?
                        }
                        None => command_lines(term, ["Cannot locate nanopi home".into()])?,
                    }
                } else {
                    command_lines(
                        term,
                        ["Choose a listed profile number or name (Esc cancels).".into()],
                    )?;
                }
            } else {
                let account_wizard = app
                    .profile_wizard
                    .as_ref()
                    .is_some_and(|w| w.account_home.is_some());
                profile_wizard_input(term, app, text).await?;
                if account_wizard && app.profile_wizard.is_none() {
                    refresh_account_routing(app, agent_slot.lock().await.as_mut());
                }
            }
        }
        KeyAction::ProfileWizardCancel => {
            if app.backup_prompt.take().is_some() {
                app.status_note = None;
                command_lines(term, ["Backup cancelled; nothing was written.".into()])?;
            }
            if app.account_editor.take().is_some() {
                app.status_note = None;
                command_lines(term, ["Account edit cancelled; nothing saved.".into()])?;
            }
            if app.profile_picker.take().is_some() {
                app.status_note = None;
                command_lines(
                    term,
                    ["Profile selection/edit cancelled; nothing saved.".into()],
                )?;
            }
            if let Some(w) = app.profile_wizard.take() {
                app.status_note = None;
                // An untouched folder goes away; one holding a draft stays
                // so the next `/profile create` resumes with those answers.
                if w.account_home.is_none() {
                    if let Some(dir) = w.target.cfg_path.parent() {
                        let _ = std::fs::remove_dir(dir);
                    }
                }
                let kind = if w.account_home.is_some() {
                    "account"
                } else {
                    "profile"
                };
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        format!("{kind} `{}` not created (wizard cancelled)", w.name),
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::ITALIC),
                    )]),
                )?;
            }
        }
        KeyAction::ProfileUsage(msg) => {
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    msg,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )]),
            )?;
        }
        KeyAction::Compact => {
            if compacting(app) {
                dim_line(term, "  (compaction is already running)")?;
                return Ok(());
            }
            if app.status == Status::Streaming || turn_task.is_some() {
                dim_line(term, "  (a turn is running — /compact when it ends)")?;
                return Ok(());
            }
            let slot = agent_slot.clone();
            app.compact_task = Some(tokio::spawn(async move {
                let mut a = match slot.lock().await.take() {
                    Some(a) => a,
                    None => {
                        return CompactOutcome {
                            ran: false,
                            before: 0,
                            after: 0,
                            usage: Default::default(),
                            endpoint_usage: Default::default(),
                            turn_count: 0,
                        };
                    }
                };
                let before = a.context.estimate_chars();
                let ran = a.compact_now(None, "manual").await;
                let out = CompactOutcome {
                    ran,
                    before,
                    after: a.context.estimate_chars(),
                    usage: a.usage_total.clone(),
                    endpoint_usage: a.main_usage.current().clone(),
                    turn_count: a.turn_count,
                };
                *slot.lock().await = Some(a);
                out
            }));
        }
        KeyAction::CompactFinished(out) => {
            // `before → after` alone can't distinguish "compacted, same
            // size" from "never ran": on a short session the whole
            // context fits inside the verbatim tail budget, so there is
            // no head to summarize — the right call, but say so.
            let msg = if out.ran {
                let saved = if out.before > 0 {
                    out.before.saturating_sub(out.after) * 100 / out.before
                } else {
                    0
                };
                format!(
                    "[compacted: ~{} → {} tokens (-{saved}%)]",
                    crate::models::fmt_tokens((out.before / 4) as u32),
                    crate::models::fmt_tokens((out.after / 4) as u32),
                )
            } else {
                format!(
                    "[nothing to compact: {} chars all fit in the \
                     {} k-token tail kept verbatim]",
                    out.before,
                    crate::agent::compact::KEEP_RECENT_TOKENS / 1000
                )
            };
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    msg,
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                )]),
            )?;
            if out.ran || out.before > 0 {
                app.context_chars = out.after;
                app.usage = out.usage;
                app.endpoint_usage = out.endpoint_usage;
                app.turn_count = out.turn_count;
            }
        }
        KeyAction::StartTurn(msg) if compacting(app) || !app.compact_queue.is_empty() => {
            app.compact_queue.push_back(QueuedTurn::Other(msg));
        }
        KeyAction::NoticeTurn(msg) if compacting(app) || !app.compact_queue.is_empty() => {
            app.compact_queue.push_back(QueuedTurn::Notice(msg));
        }
        // A manual steer never waits in the compaction queue and never
        // echoes into scrollback: it goes straight to the pending
        // ledger, where the dock shows it and ↑ can take it back. The
        // running turn is notified with a marker; if no turn is live,
        // the channel is full, or compaction holds the input, the
        // entry simply waits for the next idle pick.
        KeyAction::SteerTurn(msg) => {
            steer_manual(app, steer_tx.as_ref(), msg);
        }
        KeyAction::ChatTurn {
            text,
            draft,
            sent_at,
        } if compacting(app) || !app.compact_queue.is_empty() => {
            app.pending_chat_shown = None;
            app.compact_queue.push_back(QueuedTurn::Chat {
                text,
                draft,
                sent_at,
            });
        }
        start @ (KeyAction::StartTurn(_)
        | KeyAction::NoticeTurn(_)
        | KeyAction::ChatTurn { .. }) => {
            let auto = matches!(start, KeyAction::NoticeTurn(_));
            let (msg, draft, sent_at) = match start {
                KeyAction::StartTurn(msg) | KeyAction::NoticeTurn(msg) => {
                    (msg, None, crate::util::time::now_iso8601())
                }
                KeyAction::ChatTurn {
                    text,
                    draft,
                    sent_at,
                } => (text, Some(draft), sent_at),
                _ => unreachable!(),
            };
            if app.status == Status::Streaming {
                app.user_typed_turn = false;
                // Parked behind a running turn: the staged chip form
                // must not leak into whichever turn starts next.
                app.pending_chat_shown = None;
                if let Some(draft) = draft {
                    app.compact_queue.push_back(QueuedTurn::Chat {
                        text: msg,
                        draft,
                        sent_at,
                    });
                }
                return Ok(());
            }
            if draft.is_some() {
                if let Some(g) = app.goal.as_mut() {
                    g.resume_on_user_prompt();
                }
                app.user_typed_turn = true;
            }
            // A notice the watch sidecar queued: say so before the turn
            // (dim) and run it
            // unattended. The staged notice is claimed by its exact text.
            if draft.is_none() {
                if let Some(n) = app.watch_notices.take_staged_for(&msg) {
                    dim_line(term, &format!("◉ watch {}: {} new", n.name, n.new))?;
                    app.watch_turn = true;
                }
            }
            if std::mem::take(&mut app.retry_turn_starting) {
                // An automatic retry: the user's message is already in
                // context and on screen.
            } else {
                // A new prompt gets a fresh retry allowance.
                cancel_turn_retry(app);
                app.turn_retries = 0;
                if draft.is_none() {
                    render_prompt_echo(term, app, &msg, Some(&sent_at), auto)?;
                }
            }
            let gate = draft.as_ref().map(|_| ChatCommit::new(sent_at.clone()));
            // Taken unconditionally: a non-chat start must not leave a
            // staged form for a later turn to pick up.
            let shown = app.pending_chat_shown.take();
            app.pending_chat = draft.zip(gate.clone()).map(|(draft, gate)| PendingChat {
                gate,
                shown,
                text: msg.clone(),
                draft,
            });
            if let Some(a) = agent_slot.lock().await.as_mut() {
                refresh_rubric_prompt(app, a);
            }
            app.turn_tool_calls = 0;
            // todo-0.19.1 §5: remember what this request was started
            // with so a force-insert can merge it with a Queued prompt.
            app.turn_prompt = Some(msg.clone());
            // Unattended /goal or /loop turn: nobody can answer
            // ask_user, so hide it and make stale calls fail fast.
            // Recomputed every turn, so it comes back by itself once
            // automation ends or pauses for the user.
            let unattended =
                !std::mem::take(&mut app.user_typed_turn) && unattended_automation_turn(app);
            app.ask_user_tool.set_unattended(unattended);
            let (tx, rx) = mpsc::channel::<AgentEvent>(64);
            let (steer_tx_inner, steer_rx) = mpsc::channel::<SteerMessage>(32);
            let ct = CancellationToken::new();
            let ct_task = ct.clone();
            let agent_task_slot = agent_slot.clone();
            let task = tokio::spawn(async move {
                let mut guard = agent_task_slot.lock().await;
                let mut a = guard.take().ok_or_else(|| "agent slot empty".to_string())?;
                drop(guard);
                set_ask_user_schema_visible(&mut a, !unattended);
                let result = match gate {
                    Some(gate) => a.run_chat_turn(&msg, &tx, ct_task, steer_rx, gate).await,
                    None => {
                        a.run_turn_sent(&msg, &sent_at, auto, &tx, ct_task, steer_rx)
                            .await
                    }
                };
                let mut guard = agent_task_slot.lock().await;
                *guard = Some(a);
                result.map_err(|e| e.to_string())
            });
            *steer_tx = Some(steer_tx_inner);
            *ag_rx = Some(rx);
            *cancel = Some(ct);
            *turn_task = Some(task);
            app.status = Status::Streaming;
            app.turn_started_at = Some(std::time::Instant::now());
            app.panes.clear();
            app.trace.new_turn();
            reset_tips_for_turn(app);
            // Re-arm each plugin's per-turn notify allowance. Done from
            // the TUI's own turn-start path on purpose: the agent loop
            // is off limits, and this is where the TUI already knows a
            // turn is beginning.
            #[cfg(feature = "wasm")]
            crate::wasm::notify::reset_turn();
            // The SAME boundary, deliberately not a second one. Two
            // turn boundaries drift, and the drift would be a hole in
            // §2.4's rule 2. `reset_turn` promotes whatever origin the
            // follow-up drain staged: a plugin's queued message makes
            // this the plugin's own turn, and anything else makes it a
            // human's. No `cfg` — `plugin_send` is non-gated.
            crate::plugin_send::reset_turn();
            // Republished every turn, not once at startup. The steer
            // sender is created fresh above, so a sink kept from the
            // previous turn would hold one whose receiver is already
            // gone and every plugin message would queue instead of
            // steering.
            crate::plugin_send::install(crate::plugin_send::Sink {
                steer_tx: steer_tx.clone(),
            });
        }
        KeyAction::RunPluginCommand { name, args } => {
            let Some(cmd) = app
                .commands_cache
                .iter()
                .find(|c| c.spec.name == name)
                .cloned()
            else {
                // Only reachable if the cache went stale between the
                // palette opening and Enter — a rebuild in between.
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        format!("[/{name} is no longer registered]"),
                        Style::default().fg(Color::Red),
                    )]),
                )?;
                return Ok(());
            };
            if app.command_task.is_some() {
                // Serializing is not cosmetic: the plugin's own mutex
                // would serialize them anyway, and queueing two
                // 30-second commands behind each other with no visible
                // reason is worse than refusing the second.
                app.status_note = Some("a plugin command is already running…".into());
                return Ok(());
            }
            app.status_note = Some(format!("running /{name}…"));
            let handler = cmd.handler.clone();
            let task_name = name.clone();
            app.command_task = Some(tokio::task::spawn_blocking(move || {
                let outcome = handler.run(&task_name, &args);
                (task_name, outcome)
            }));
        }
        KeyAction::UnknownCommand { word, suggestion } => {
            for line in unknown_command_lines(&word, suggestion.as_deref()) {
                insert_line(term, line)?;
            }
        }
        KeyAction::PluginCommandFinished { name, outcome } => {
            app.status_note = None;
            match outcome {
                Ok(crate::command::CommandAction::Print(text)) => {
                    // Straight to scrollback: never enters the context
                    // and never reaches the session JSONL. Works
                    // identically mid-stream, since nothing here
                    // touches the agent.
                    for line in text.lines() {
                        insert_line(term, Line::from(line.to_string()))?;
                    }
                }
                Ok(crate::command::CommandAction::SendUserMessage(text)) => {
                    if app.status == Status::Streaming {
                        app.reply_group = Default::default();
                        steer_or_queue(term, steer_tx.as_ref(), follow_up, text).await?;
                    } else {
                        // Echo first, always. The user must see verbatim
                        // what a plugin said on their behalf — dropping
                        // this is what would make the feature a
                        // security problem rather than a convenience.
                        Box::pin(handle_action(
                            KeyAction::NoticeTurn(text),
                            app,
                            term,
                            agent_slot,
                            ag_rx,
                            steer_tx,
                            follow_up,
                            cancel,
                            turn_task,
                        ))
                        .await?;
                    }
                }
                Ok(crate::command::CommandAction::Error(msg)) => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("[/{name}] {msg}"),
                            Style::default().fg(Color::Red),
                        )]),
                    )?;
                }
                Err(e) => {
                    // A plugin-side failure — trap, malformed payload.
                    // Shown to the user, never forwarded to the model,
                    // matching PI, where a throwing command handler is
                    // swallowed rather than becoming a prompt.
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("[/{name} failed] {e}"),
                            Style::default().fg(Color::Red),
                        )]),
                    )?;
                }
            }
        }
    }
    Ok(())
}
