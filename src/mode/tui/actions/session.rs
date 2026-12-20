use crate::mode::tui::*;

/// Session lifecycle: `/new`, the resume picker, `/resume`, the current
/// session's name and `/sessions`.
pub(in crate::mode::tui) async fn session_actions(
    action: KeyAction,
    app: &mut App,
    term: &mut Term,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) -> Result<()> {
    match action {
        KeyAction::NewSession => {
            // Fresh session in the same cwd. Preserves model, api,
            // hooks, permission from the current agent.
            let (cwd, model, base_url, api_key, permission, hooks) = {
                let g = agent_slot.lock().await;
                match g.as_ref() {
                    Some(a) => (
                        a.cwd.clone(),
                        a.model.clone(),
                        a.base_url.clone(),
                        a.api_key.clone(),
                        a.permission.clone(),
                        a.hooks.clone(),
                    ),
                    None => return Ok(()),
                }
            };
            close_agent_panel(term, app)?;
            end_goal_and_loop(term, app, "new session")?;
            let (new_path, new_header) = match session::new_session(&cwd, &model, &base_url) {
                Ok(t) => t,
                Err(e) => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("[/new failed: {e}]"),
                            Style::default().fg(Color::Red),
                        )]),
                    )?;
                    return Ok(());
                }
            };
            let _ = session::set_active_session(&cwd, &new_path);
            let registry = rebuild_registry(app);
            // `/new` rebuilds the agent from scratch, so re-read
            // config for exec mode + extensions the same way startup
            // does. Picks up an edited config.toml without a restart.
            let cfg_now = crate::config::load_config(&cwd).unwrap_or_default();
            let (mut new_agent, diags) =
                Agent::build_fresh(crate::agent::build::AgentBuildInputs {
                    cwd: cwd.clone(),
                    registry,
                    provider: session_provider(app, &base_url, &api_key, &model),
                    session_path: new_path,
                    session_id: new_header.id.clone(),
                    permission,
                    hooks,
                    model: model.clone(),
                    base_url,
                    api_key,
                    skill_load: app.skill_load.clone(),
                    no_context_files: app.no_context_files,
                    prompt_overrides: app.prompt_overrides.clone(),
                    initial_follow_up: None,
                    tool_exec_mode: cfg_now.tool_exec_mode(),
                    tool_exec_overrides: cfg_now.tool_exec_overrides.clone(),
                    extensions: cfg_now.extensions,
                });
            crate::agent::build::print_skill_diagnostics(&diags);
            // ORC-01: `/new`, `/resume`, `/fork` rebuild the Agent from
            // scratch, so the freshly built registry becomes the new
            // "standing" one before re-applying orchestrator mode.
            if app.orchestrator {
                app.saved_registry = None;
                apply_orchestrator_mode(app, &mut new_agent, true);
            }
            seed_default_effort(&mut new_agent, app.settings_file.thinking_level);
            // A NEW session is a fresh transcript: the personality
            // starts unset even if the previous session had one
            // (sessions are isolated, todo-0.19.1 #7 acceptance).
            app.personality = None;
            // …and dispatches from the new session must not inherit the
            // old one's pinned mode: `/personality` re-pins the launch
            // spec on every switch, so a session switch syncs it too.
            crate::tool::agent::update_launch_spec(|spec| spec.personality = None);
            swap_agent_with_reason(agent_slot, new_agent, "new").await;
            app.model_probe = None;
            app.session_id = new_header.id.clone();
            app.usage = crate::event::Usage::default();
            app.endpoint_usage = crate::event::Usage::default();
            app.context_chars = 0;
            app.turn_count = 0;
            app.input.clear();
            app.thinking = None;
            // PI's /new clears the visible chat area but does NOT
            // purge terminal scrollback — users can still scroll up
            // to review earlier turns (see interactive-mode.ts:5938
            // handleClearCommand). ESC[2J clears the visible screen,
            // ESC[H homes the cursor; scrollback stays intact.
            use std::io::Write;
            let _ = write!(std::io::stdout(), "\x1b[2J\x1b[H");
            let _ = std::io::stdout().flush();
            let _ = term.clear();
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    format!(
                        "✓ New session started ({})",
                        &new_header.id.to_string()[..8]
                    ),
                    Style::default()
                        .fg(Color::Indexed(108))
                        .add_modifier(Modifier::BOLD),
                )]),
            )?;
            refresh_status(app, &agent_slot).await;
        }
        KeyAction::OpenResumePicker => {
            let Some(current_path) = app.session_path.clone() else {
                return command_lines(term, ["resume: session path unavailable".into()]);
            };
            let cwd = app.cwd.clone();
            // Diagnostic: show the cwd we're filtering against.
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    format!("[resume] current cwd: {}", cwd.display()),
                    Style::default().fg(Color::DarkGray),
                )]),
            )?;
            // Scanning every session file is blocking IO; keep it off the
            // async runtime's worker so the UI loop's other tasks progress.
            let items_meta = {
                let (cwd, current_path) = (cwd.clone(), current_path.clone());
                match tokio::task::spawn_blocking(move || {
                    session::list_sessions_for_cwd(&cwd, Some(&current_path))
                })
                .await
                {
                    Ok(items) => items,
                    // Same outcome as the former inline call: a panic in the
                    // scan still propagates instead of reading as "no sessions".
                    Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
                    Err(_) => Vec::new(),
                }
            };
            if items_meta.is_empty() {
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        "[no other sessions in this cwd]",
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    )]),
                )?;
                // Diagnostic: list every session file on disk with its
                // recorded header.cwd so the user can compare values.
                if let Some(dir) = session::sessions_dir() {
                    if let Ok(entries) = std::fs::read_dir(&dir) {
                        for e in entries.flatten() {
                            let path = e.path();
                            if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                                continue;
                            }
                            match session::read_session(&path) {
                                Ok((header, _)) => insert_line(
                                    term,
                                    Line::from(vec![Span::styled(
                                        format!(
                                            "  {} -> cwd: {}",
                                            path.file_name()
                                                .and_then(|s| s.to_str())
                                                .unwrap_or("?"),
                                            header.cwd.display()
                                        ),
                                        Style::default().fg(Color::DarkGray),
                                    )]),
                                )?,
                                Err(err) => insert_line(
                                    term,
                                    Line::from(vec![Span::styled(
                                        format!(
                                            "  {} -> (unreadable: {err})",
                                            path.file_name()
                                                .and_then(|s| s.to_str())
                                                .unwrap_or("?")
                                        ),
                                        Style::default().fg(Color::DarkGray),
                                    )]),
                                )?,
                            }
                        }
                    }
                }
                return Ok(());
            }
            let items: Vec<MenuItem<PathBuf>> = items_meta
                .into_iter()
                .map(|s| {
                    let short = &s.header.id.to_string()[..8];
                    let preview = if s.preview.is_empty() {
                        "(no user messages)".to_string()
                    } else {
                        s.preview
                    };
                    MenuItem::new(preview, format!("{} · {}", short, s.header.model), s.path)
                })
                .collect();
            app.resume_picker = Some(MenuState::new(items));
        }
        KeyAction::ResumeSession(path) => {
            // Snapshot the caller's Agent trappings (api/hooks/etc.)
            // then swap the underlying session by loading `path`.
            let (cwd, model, base_url, api_key, permission, hooks) = {
                let g = agent_slot.lock().await;
                match g.as_ref() {
                    Some(a) => (
                        a.cwd.clone(),
                        a.model.clone(),
                        a.base_url.clone(),
                        a.api_key.clone(),
                        a.permission.clone(),
                        a.hooks.clone(),
                    ),
                    None => return Ok(()),
                }
            };
            close_agent_panel(term, app)?;
            end_goal_and_loop(term, app, "session switched")?;
            let mut new_agent = match Agent::load_session(&path, &cwd) {
                Ok(a) => a,
                Err(e) => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("[/resume load failed: {e}]"),
                            Style::default().fg(Color::Red),
                        )]),
                    )?;
                    return Ok(());
                }
            };
            let provider = session_provider(app, &base_url, &api_key, &model);
            let registry = rebuild_registry(app);
            new_agent.context.tools = registry.all_specs();
            let diags = new_agent.hydrate_resumed(
                provider,
                registry,
                permission,
                hooks,
                model.clone(),
                base_url,
                api_key,
                app.skill_load.clone(),
                app.no_context_files,
                app.prompt_overrides.clone(),
                &app.extensions,
            );
            crate::agent::build::print_skill_diagnostics(&diags);
            if app.orchestrator {
                app.saved_registry = None;
                apply_orchestrator_mode(app, &mut new_agent, true);
            }
            // todo-0.19.1 #7: the resumed session's recorded switches
            // replayed into `header.personality`, which `load_session`
            // seeded on the agent. Recompose the base with the strategy
            // section so the restored mode is in force from the first
            // resumed turn. Unset keeps the composed base untouched.
            if new_agent.system_base.is_some() {
                let base = new_agent.system_base.clone().expect("checked above");
                new_agent.set_system_base(append_personality_to_base(&base, new_agent.personality));
            }
            app.personality = new_agent.personality;
            // Re-pin dispatches to the resumed session's mode: startup
            // pins the value it restored, and `/personality` re-pins on
            // every switch — a mid-run session switch syncs the same
            // launch spec, including back to `None`.
            let restored_personality = new_agent.personality;
            crate::tool::agent::update_launch_spec(|spec| spec.personality = restored_personality);
            app.last_activity = restored_last_activity(
                new_agent.compact_gate.last_activity(),
                std::time::Instant::now(),
                chrono::Utc::now(),
            );
            let new_session_id = new_agent.session_id.clone();
            let _ = session::set_active_session(&cwd, &path);
            swap_agent_with_reason(agent_slot, new_agent, "resume").await;
            app.model_probe = None;
            app.session_id = new_session_id.clone();
            app.usage = crate::event::Usage::default();
            app.endpoint_usage = crate::event::Usage::default();
            app.context_chars = 0;
            app.turn_count = 0;
            app.input.clear();
            app.thinking = None;
            refresh_status(app, agent_slot).await;
            // Check the armed resume gate now, in the background.
            start_resume_compact(app, agent_slot);

            // Redraw the resumed session's transcript into scrollback
            // so users see the full history they're picking up on
            // (matches PI's /resume — the whole conversation gets
            // repainted, not just a "resumed" marker).
            let entries = match session::read_session(&path) {
                Ok((_, e)) => e,
                Err(_) => Vec::new(),
            };
            // Clear visible screen first so the replay starts at the
            // top of the view. Scrollback stays; ESC[2J only clears
            // the viewport, not the terminal's history buffer.
            use std::io::Write as _;
            let _ = write!(std::io::stdout(), "\x1b[2J\x1b[H");
            let _ = std::io::stdout().flush();
            let _ = term.clear();
            let short = crate::render::status_line::short_session_id(&new_session_id);
            let short = short.as_str();
            let hdr_name = session::read_session(&path).ok().and_then(|(h, _)| h.name);
            let title = match hdr_name {
                Some(n) => format!("─── Resumed session {short} · {n} ───"),
                None => format!("─── Resumed session {short} ───"),
            };
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    title,
                    Style::default()
                        .fg(Color::Indexed(108))
                        .add_modifier(Modifier::BOLD),
                )]),
            )?;
            insert_line(term, Line::from(""))?;
            replay_history(term, app, &entries)?;
            show_quit_resume_hint(term, &entries)?;
            reattach::reattach_on_resume(term, app, &entries)?;
        }
        KeyAction::ShowCurrentName => {
            let current_name = app
                .session_path
                .as_ref()
                .and_then(|path| session::read_session(path).ok().and_then(|(h, _)| h.name));
            match current_name {
                None => {
                    // No name set — PI prints a usage warning
                    // (interactive-mode.ts:5701).
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            "Warning: Usage: /name <name>",
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        )]),
                    )?;
                }
                Some(n) => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("Session name: {n}"),
                            Style::default().fg(Color::Indexed(108)),
                        )]),
                    )?;
                }
            }
        }
        KeyAction::ApplyName(new_name) => {
            app.status_note = None;
            let (path, name_to_write) = {
                let g = agent_slot.lock().await;
                let a = match g.as_ref() {
                    Some(a) => a,
                    None => return Ok(()),
                };
                let n = if new_name.is_empty() {
                    None
                } else {
                    Some(new_name.clone())
                };
                (a.session_path.clone(), n)
            };
            match session::set_session_name(&path, name_to_write.clone()) {
                Ok(()) => {
                    // PI wording (interactive-mode.ts:5715):
                    // "Session name set: <name>".
                    let text = match name_to_write.as_deref() {
                        Some(n) => format!("Session name set: {n}"),
                        None => "Session name cleared".to_string(),
                    };
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            text,
                            Style::default().fg(Color::Indexed(108)),
                        )]),
                    )?;
                }
                Err(e) => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("[/name failed: {e}]"),
                            Style::default().fg(Color::Red),
                        )]),
                    )?;
                }
            }
        }
        KeyAction::ListSessions | KeyAction::CleanSessions(_) => {
            let Some(dir) = session::sessions_dir() else {
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        "[/sessions: no home directory]",
                        Style::default().fg(Color::Red),
                    )]),
                )?;
                return Ok(());
            };
            // The agent is out of its slot while `/compact` runs; the
            // app's session id still names the file in use then.
            let current = {
                let g = agent_slot.lock().await;
                g.as_ref().map(|a| a.session_path.clone())
            }
            .or_else(|| {
                (!app.session_id.is_empty()).then(|| dir.join(format!("{}.jsonl", app.session_id)))
            });
            let cfg = crate::config::load_config(&app.cwd)
                .unwrap_or_default()
                .session_config();
            let home = crate::paths::home_dir();
            let clean = match &action {
                KeyAction::CleanSessions(m) => Some(*m),
                _ => None,
            };
            // Listing reads one line per file and cleaning deletes;
            // both stay off the event-loop task like `/agents clean`.
            let width = status_width(term);
            let result =
                tokio::task::spawn_blocking(move || -> std::io::Result<Vec<Line<'static>>> {
                    use crate::session_gc as gc;
                    let now = std::time::SystemTime::now();
                    match clean {
                        None => {
                            let files = gc::list_at(&dir, current.as_deref(), now)?;
                            let rows = gc::format_list_rows(&files, now, home.as_deref());
                            Ok(sessions_status_lines(
                                &gc::SessionSummary::new(&files, cfg),
                                rows,
                                width,
                            ))
                        }
                        Some(m) => {
                            let mode = match m {
                                SessionsClean::Policy => gc::CleanMode::Policy(cfg),
                                SessionsClean::OlderThanDays(d) => gc::CleanMode::OlderThanDays(d),
                                SessionsClean::AllButActive => gc::CleanMode::AllButActive,
                            };
                            let report = gc::prune_at(&dir, mode, current.as_deref(), now)?;
                            let mut lines = gc::format_report(&report, home.as_deref());
                            lines.extend(report.errors.iter().map(|e| format!("  failed: {e}")));
                            let n = lines.len();
                            // Keep the existing clean-result presentation.
                            Ok(lines
                                .into_iter()
                                .enumerate()
                                .map(|(i, line)| {
                                    let color = if i + 1 == n {
                                        Color::Indexed(108)
                                    } else {
                                        Color::DarkGray
                                    };
                                    Line::from(Span::styled(line, Style::default().fg(color)))
                                })
                                .collect())
                        }
                    }
                })
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(format!("task panicked: {e}"))));
            match result {
                Ok(lines) => print_status(term, lines)?,
                Err(e) => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("[/sessions failed: {e}]"),
                            Style::default().fg(Color::Red),
                        )]),
                    )?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}
