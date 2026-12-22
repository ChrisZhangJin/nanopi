use crate::mode::theme::SECTION;
use crate::mode::tui::*;

/// `/export` and `/import`: typing the path and applying it.
pub(in crate::mode::tui) async fn export_import_actions(
    action: KeyAction,
    app: &mut App,
    term: &mut Term,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) -> Result<()> {
    match action {
        KeyAction::ApplyExport(typed_path) => {
            let (session_path, session_id, cwd) = {
                let g = agent_slot.lock().await;
                match g.as_ref() {
                    Some(a) => (a.session_path.clone(), a.session_id.clone(), a.cwd.clone()),
                    None => return Ok(()),
                }
            };
            // Resolve final target path + format. PI's naming shape:
            // `pi-session-<ISO>_<uuid>.html`; nanopi uses the same
            // ISO-plus-shortid layout but `nanopi-` prefixed.
            let short = &session_id.to_string()[..8];
            let target: PathBuf = if typed_path.is_empty() {
                // ISO timestamp, filename-safe (colons → dashes).
                let ts = crate::util::time::now_iso8601().replace(':', "-");
                cwd.join(format!("nanopi-session-{ts}_{short}.html"))
            } else {
                let mut p = std::path::PathBuf::from(&typed_path);
                if p.is_absolute() {
                    p.clone()
                } else {
                    p = cwd.join(&p);
                    p
                }
            };
            // Extension → format. .jsonl = raw session dump; anything
            // else (including no extension) = HTML (matches PI's default).
            let is_jsonl = target
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.eq_ignore_ascii_case("jsonl"))
                .unwrap_or(false);
            let effective_target: PathBuf = if is_jsonl {
                target
            } else if target.extension().is_none() {
                // No extension → default to .html so the browser opens it.
                let mut t = target.clone();
                t.set_extension("html");
                t
            } else {
                target
            };
            let result: std::io::Result<u64> = if is_jsonl {
                // JSONL export = plain file copy of the on-disk session.
                std::fs::copy(&session_path, &effective_target)
            } else {
                // HTML export = render header + entries with the export
                // template, then write.
                match session::read_session(&session_path) {
                    Ok((hdr, entries)) => {
                        let html = crate::render::export_html::build(&hdr, &entries);
                        std::fs::write(&effective_target, &html).map(|_| html.len() as u64)
                    }
                    Err(e) => {
                        insert_line(
                            term,
                            Line::from(vec![Span::styled(
                                format!("[/export read failed: {e}]"),
                                Style::default().fg(Color::Red),
                            )]),
                        )?;
                        return Ok(());
                    }
                }
            };
            match result {
                Ok(bytes) => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!(
                                "Session exported to: {} ({} bytes)",
                                effective_target.display(),
                                bytes
                            ),
                            Style::default().fg(SECTION),
                        )]),
                    )?;
                }
                Err(e) => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("[/export failed: {e}]"),
                            Style::default().fg(Color::Red),
                        )]),
                    )?;
                }
            }
        }
        KeyAction::ApplyImport(typed_path) => {
            if typed_path.is_empty() {
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        "Warning: Usage: /import <path.jsonl>",
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    )]),
                )?;
                return Ok(());
            }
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
            let source: PathBuf = {
                let p = PathBuf::from(&typed_path);
                if p.is_absolute() {
                    p
                } else {
                    cwd.join(p)
                }
            };
            // Copy the source into sessions_dir so it participates in
            // /resume + --continue like every other session.
            let dest = match session::sessions_dir() {
                Some(dir) => {
                    let _ = std::fs::create_dir_all(&dir);
                    let new_id = crate::util::uuid::v7();
                    dir.join(format!("{new_id}.jsonl"))
                }
                None => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            "[/import: cannot locate sessions dir]",
                            Style::default().fg(Color::Red),
                        )]),
                    )?;
                    return Ok(());
                }
            };
            if let Err(e) = std::fs::copy(&source, &dest) {
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        format!("[/import copy failed: {e}]"),
                        Style::default().fg(Color::Red),
                    )]),
                )?;
                return Ok(());
            }
            // Validate we can load it as a session.
            let mut new_agent = match Agent::load_session(&dest, &cwd) {
                Ok(a) => a,
                Err(e) => {
                    let _ = std::fs::remove_file(&dest);
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("[/import load failed: {e}]"),
                            Style::default().fg(Color::Red),
                        )]),
                    )?;
                    return Ok(());
                }
            };
            // The live session is replaced: what the watch sidecar has
            // notified (and any undelivered notice) belonged to the old one.
            app.reset_watch();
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
            // An imported session starts a fresh transcript: its
            // personality is unset even if the source recorded one
            // (todo-0.19.1 #7 session isolation).
            new_agent.personality = None;
            app.personality = None;
            // Fresh transcript, fresh dispatches: no inherited mode.
            crate::tool::agent::update_launch_spec(|spec| spec.personality = None);
            let new_session_id = new_agent.session_id.clone();
            let _ = session::set_active_session(&cwd, &dest);
            swap_agent_with_reason(agent_slot, new_agent, "import").await;
            app.model_probe = None;
            app.session_id = new_session_id.clone();
            app.trace = session::read_session(&dest)
                .map(|(_, e)| Trace::from_entries(&e))
                .unwrap_or_default();
            app.usage = crate::event::Usage::default();
            app.endpoint_usage = crate::event::Usage::default();
            app.context_chars = 0;
            app.turn_count = 0;
            app.input.clear();
            app.thinking = None;
            refresh_status(app, agent_slot).await;
            start_resume_compact(app, agent_slot);
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    format!(
                        "[imported → new session {} (from {})]",
                        crate::render::status_line::short_session_id(&new_session_id),
                        source.display(),
                    ),
                    Style::default().fg(SECTION).add_modifier(Modifier::ITALIC),
                )]),
            )?;
        }
        _ => {}
    }
    Ok(())
}
