use crate::mode::theme::SECTION;
use crate::mode::tui::*;

/// Agent registry commands: cleanup, the agents picker, continue / merge /
/// resolve / stop, and the orchestrator switch.
pub(in crate::mode::tui) async fn agent_commands(
    action: KeyAction,
    app: &mut App,
    term: &mut Term,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) -> Result<()> {
    match action {
        KeyAction::CleanAgents(mode) => {
            let root = crate::paths::project_agents_dir(&app.cwd);
            // Empty string is never a valid run id, so when there is no
            // live registry (e.g. `-p` headless path never applies, but
            // defensively) nothing gets treated as "current" and
            // clean_runs' own live-run protection still applies.
            let current = crate::agent_registry::global()
                .map(|r| r.run_id().to_string())
                .unwrap_or_default();
            // WR-01: clean_runs does synchronous, potentially unbounded
            // filesystem walking + deletion; run it off the TUI event-loop
            // task so a large archive doesn't freeze input/redraws.
            let clean_result = tokio::task::spawn_blocking(move || {
                crate::archive::clean_runs(&root, &current, mode)
            })
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(format!("clean task panicked: {e}"))));
            match clean_result {
                Ok(report) => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!(
                                "Removed {} run(s), {} freed",
                                report.removed_runs,
                                crate::archive::format_bytes(report.removed_bytes)
                            ),
                            Style::default().fg(SECTION),
                        )]),
                    )?;
                    if !report.skipped_live.is_empty() {
                        insert_line(
                            term,
                            Line::from(vec![Span::styled(
                                format!("Skipped live: {}", report.skipped_live.join(", ")),
                                Style::default().fg(Color::Yellow),
                            )]),
                        )?;
                    }
                }
                Err(e) => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("[/agents clean failed: {e}]"),
                            Style::default().fg(Color::Red),
                        )]),
                    )?;
                }
            }
        }
        KeyAction::ListAgents => {
            let width = term.size().map(|r| r.width).unwrap_or(80).max(1) as usize;
            let now = std::time::Instant::now();
            let snapshot = crate::agent_registry::global()
                .map(|reg| reg.snapshot())
                .unwrap_or_default();
            let rows = agent_detail::collect_rows(&snapshot, now);
            for line in agent_detail::list_lines(&rows, width) {
                insert_line(term, line)?;
            }
        }
        KeyAction::OpenAgentsPicker => {
            match open_agents_picker(
                crate::agent_registry::global().as_deref(),
                std::time::Instant::now(),
            ) {
                Ok(picker) => app.agents_picker = Some(picker),
                Err(msg) => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            msg,
                            Style::default().fg(Color::DarkGray),
                        )]),
                    )?;
                }
            }
        }
        KeyAction::ContinueAgent { query, message } => {
            for (text, colour) in continue_agent(&query, message.as_deref(), &app.cwd) {
                insert_line(
                    term,
                    Line::from(Span::styled(text, Style::default().fg(colour))),
                )?;
            }
        }
        KeyAction::TransferAgent { query, model } => {
            let (text, colour) = transfer_agent(&query, model.as_deref(), &app.cwd);
            insert_line(
                term,
                Line::from(Span::styled(text, Style::default().fg(colour))),
            )?;
        }
        KeyAction::MergeAgent(query) => {
            let (text, colour) = merge_or_resolve_agent(&query, false);
            insert_line(
                term,
                Line::from(Span::styled(text, Style::default().fg(colour))),
            )?;
        }
        KeyAction::ResolveAgent(query) => {
            let (text, colour) = merge_or_resolve_agent(&query, true);
            insert_line(
                term,
                Line::from(Span::styled(text, Style::default().fg(colour))),
            )?;
        }
        KeyAction::StopAgents(target) => {
            let lines = match crate::agent_registry::global() {
                Some(reg) => {
                    app.agents_view
                        .refresh(&reg.snapshot(), std::time::Instant::now());
                    stop_agents(&reg, app.agents_view.agents(), &target)
                }
                None => vec![AgentsOut {
                    text: "no agent registry in this session".into(),
                    is_error: true,
                }],
            };
            for l in lines {
                let colour = if l.is_error { Color::Yellow } else { SECTION };
                insert_line(
                    term,
                    Line::from(vec![Span::styled(l.text, Style::default().fg(colour))]),
                )?;
            }
        }
        KeyAction::ShowWorkerUsage => {
            let main = &app.main_usage_cache;
            let usage = crate::tool::agent::worker_usage();
            let width = status_width(term);
            let mut lines = main_usage_status_lines(main, width);
            lines.extend(worker_usage_status_lines(usage.as_ref(), width));
            if let Some(home) = crate::paths::nanopi_home() {
                if let Ok(store) = crate::account::AccountStore::load_in(&home) {
                    crate::provider::balance::refresh_in_background(&home, &store);
                }
                lines.extend(balance_status_lines(&home, width));
            }
            print_status(term, lines)?;
        }
        KeyAction::AgentsUsage(msg) => {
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
        KeyAction::SetOrchestrator(new_val) => {
            let mut g = agent_slot.lock().await;
            match try_apply_orchestrator_toggle(app, g.as_mut(), new_val) {
                OrchestratorToggleOutcome::Applied | OrchestratorToggleOutcome::Unchanged => {
                    drop(g);
                    print_status(term, orchestrator_toggle_lines(new_val, status_width(term)))?;
                }
                OrchestratorToggleOutcome::RefusedBusy => {
                    drop(g);
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            "orchestrator mode: a turn is in flight — try again once it finishes",
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::ITALIC),
                        )]),
                    )?;
                }
            }
        }
        KeyAction::ShowOrchestrator => {
            print_status(
                term,
                orchestrator_status_lines(app.orchestrator, status_width(term)),
            )?;
        }
        KeyAction::OrchestratorUsage(msg) => {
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
        _ => {}
    }
    Ok(())
}
