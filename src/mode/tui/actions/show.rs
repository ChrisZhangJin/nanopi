use crate::mode::tui::*;

/// The `/show…` family: hotkeys, settings, keybindings, skills, images,
/// MCP servers and the tool list.
pub(in crate::mode::tui) async fn show_actions(
    action: KeyAction,
    app: &mut App,
    term: &mut Term,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) -> Result<()> {
    match action {
        KeyAction::ShowHotkeys => {
            let focus_key = focus_key_label(app);
            let hotkey_lines: &[(&str, &str)] = &[
                ("Enter", "submit prompt"),
                ("Shift+Enter", "insert newline (multi-line input)"),
                (
                    "Esc",
                    "interrupt streaming turn / open fork picker on empty (double-tap)",
                ),
                ("Ctrl+C", "same as Esc (interrupt / exit on empty)"),
                ("Ctrl+D", "delete char forward, or exit when empty"),
                ("Ctrl+O", "expand last tool output into scrollback"),
                ("Ctrl+A / E", "cursor to line start / end"),
                ("Ctrl+K / U", "kill to line end / start"),
                ("Ctrl+W", "kill previous word"),
                ("Ctrl+Y", "yank last killed text"),
                ("Ctrl+Z / -", "undo (fish-style word-coalesced)"),
                ("Alt+B / F", "move cursor by word"),
                ("↑ / ↓", "prompt history when editor empty"),
                (
                    "Shift+Tab",
                    "cycle thinking level (Off → Minimal → … → Max)",
                ),
                ("/", "open slash-command palette"),
                (
                    "/jobs",
                    "background jobs: list | <id> | cancel <id|all> | clean",
                ),
            ];
            // The agent panel's focus key is rebindable, so its row is built
            // from the live binding. Some terminals never report F-keys;
            // rebind it in /settings → Keybindings then.
            let panel_lines: [(String, &str); 2] = [
                (
                    focus_key,
                    "agent panel open: switch focus console / panel (rebind in /settings)",
                ),
                (
                    "Esc (panel)".to_string(),
                    "with the panel focused: close it, never interrupts the turn; [ ] switch agent",
                ),
            ];
            let hotkey_lines: Vec<(&str, &str)> = hotkey_lines
                .iter()
                .copied()
                .chain(panel_lines.iter().map(|(k, d)| (k.as_str(), *d)))
                .collect();
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    "Keyboard shortcuts",
                    Style::default()
                        .fg(Color::Indexed(108))
                        .add_modifier(Modifier::BOLD),
                )]),
            )?;
            for (k, desc) in hotkey_lines {
                insert_line(
                    term,
                    Line::from(vec![
                        Span::styled(format!("  {:<15}", k), Style::default().fg(Color::Cyan)),
                        Span::styled(desc.to_string(), Style::default().fg(Color::Gray)),
                    ]),
                )?;
            }
            insert_line(term, Line::from(""))?;
        }
        KeyAction::ShowSettings => {
            app.settings_file = crate::settings_toml::load();
            refresh_tips_lang(app);
            app.settings_menu = Some(build_settings_menu(&app.settings_file));
        }
        KeyAction::ShowKeybindings => {
            app.keybindings_menu = Some(build_keybindings_menu(&app.bindings));
        }
        KeyAction::ShowSkills => {
            // Snapshot skills from the current agent so /new, /resume,
            // /fork changes are reflected immediately.
            let skills = {
                let g = agent_slot.lock().await;
                g.as_ref().map(|a| a.skills.clone()).unwrap_or_default()
            };
            if skills.is_empty() {
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        "No skills loaded.".to_string(),
                        Style::default().fg(Color::DarkGray),
                    )]),
                )?;
                insert_line(term, Line::from(vec![
                    Span::styled(
                        "  Add SKILL.md files under ~/.nanopi/skills/ or <cwd>/.nanopi/skills/ (project needs `-a` to trust).".to_string(),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]))?;
                insert_line(term, Line::from(""))?;
            } else {
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        format!("Loaded skills ({})", skills.len()),
                        Style::default()
                            .fg(Color::Indexed(108))
                            .add_modifier(Modifier::BOLD),
                    )]),
                )?;
                for s in &skills {
                    let src = s.source.label();
                    let mut hidden = if s.disable_model_invocation {
                        " (hidden)".to_string()
                    } else {
                        String::new()
                    };
                    if !s.when_files.is_empty() {
                        let state = if crate::resources::when_files_match(&app.cwd, s).is_some() {
                            "matched"
                        } else {
                            "not matched"
                        };
                        hidden.push_str(&format!(" (when: {} — {state})", s.when_files.join(", ")));
                    }
                    insert_line(
                        term,
                        Line::from(vec![
                            Span::styled(
                                format!("  /skill:{:<24} ", s.name),
                                Style::default().fg(Color::Cyan),
                            ),
                            Span::styled(
                                format!("[{src}]{hidden} "),
                                Style::default().fg(Color::DarkGray),
                            ),
                            Span::styled(s.description.clone(), Style::default().fg(Color::Gray)),
                        ]),
                    )?;
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("      {}", s.file_path.display()),
                            Style::default()
                                .fg(Color::DarkGray)
                                .add_modifier(Modifier::DIM),
                        )]),
                    )?;
                }
                insert_line(term, Line::from(""))?;
            }
        }
        KeyAction::ShowTestImage => show_test_image(term, app)?,
        KeyAction::ShowImage(arg) => show_image_file(term, app, &arg)?,
        KeyAction::ShowMcp => {
            // From the manager only: no agent lock (a turn may hold it)
            // and no request to any server.
            let width = term.size().map(|r| r.width).unwrap_or(80) as usize;
            for line in mcp_report_lines(&app.mcp, app.orchestrator, width) {
                insert_line(term, line)?;
            }
        }
        KeyAction::ShowTools => {
            // Read the live registry rather than a cache: `/new`,
            // `/resume` and `/fork` rebuild the Agent (and reload
            // plugins), so a snapshot taken at startup would go stale
            // in exactly the sessions where a user is most likely to
            // ask what changed.
            let entries = {
                let g = agent_slot.lock().await;
                g.as_ref().map(|a| a.registry.entries()).unwrap_or_default()
            };
            // Counted per source rather than as "everything that is not
            // built-in". The old summary read `N from plugins` off that
            // negation, which was accurate while `Plugin` was the only
            // external source and became a lie the moment an MCP server
            // registered a tool — and the whole point of this listing is
            // to answer "where did this tool come from?" truthfully.
            let plugin_count = entries
                .iter()
                .filter(|(_, src)| matches!(src, crate::tool::ToolSource::Plugin { .. }))
                .count();
            let mcp_count = entries
                .iter()
                .filter(|(_, src)| matches!(src, crate::tool::ToolSource::Mcp { .. }))
                .count();
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    format!(
                        "Callable tools ({}, {} from plugins{})",
                        entries.len(),
                        plugin_count,
                        if mcp_count > 0 {
                            format!(", {mcp_count} from MCP")
                        } else {
                            // Silent when no server is configured: MCP
                            // is opt-in, and `, 0 from MCP` on every
                            // `/tools` would advertise a feature at the
                            // cost of the line it is printed on.
                            String::new()
                        }
                    ),
                    Style::default()
                        .fg(Color::Indexed(108))
                        .add_modifier(Modifier::BOLD),
                )]),
            )?;
            for (spec, src) in &entries {
                let tag = match src {
                    crate::tool::ToolSource::Builtin => "[builtin]".to_string(),
                    crate::tool::ToolSource::Plugin { name, .. } => format!("[plugin:{name}]"),
                    crate::tool::ToolSource::Mcp { server, .. } => format!("[mcp:{server}]"),
                };
                insert_line(
                    term,
                    Line::from(vec![
                        Span::styled(
                            format!("  {:<20} ", spec.name),
                            Style::default().fg(Color::Cyan),
                        ),
                        Span::styled(format!("{tag} "), Style::default().fg(Color::DarkGray)),
                        // First line only: a plugin author's
                        // description can be a paragraph, and the
                        // point here is the inventory, not the docs.
                        Span::styled(
                            spec.description
                                .lines()
                                .next()
                                .unwrap_or_default()
                                .to_string(),
                            Style::default().fg(Color::Gray),
                        ),
                    ]),
                )?;
                // Second line: where the tool came from. `path` for a
                // plugin, the command line (stdio) or masked URL (HTTP)
                // for an MCP server — the same question, and for MCP a
                // security-relevant one, since a stdio server is an
                // unsandboxed subprocess.
                let origin = match src {
                    crate::tool::ToolSource::Plugin { path, .. } => Some(path.clone()),
                    crate::tool::ToolSource::Mcp { endpoint, .. } => Some(endpoint.clone()),
                    crate::tool::ToolSource::Builtin => None,
                };
                if let Some(path) = origin {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("      {path}"),
                            Style::default()
                                .fg(Color::DarkGray)
                                .add_modifier(Modifier::DIM),
                        )]),
                    )?;
                }
            }
            if plugin_count == 0 {
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        "  No plugin tools. Declare [[extensions]] in config.toml \
                         (needs a build with --features wasm)."
                            .to_string(),
                        Style::default().fg(Color::DarkGray),
                    )]),
                )?;
            }
            insert_line(term, Line::from(""))?;

            // §5.1: the inventory above answers "what can the model
            // call" — this section answers "what is watching me", which
            // is the other half of a plugin's blast radius and just as
            // worth an operator's attention. Nothing printed when no
            // plugin subscribed to any event.
            // And this one answers "what was it allowed to do" —
            // `allow_tools` in particular, which is what separates a
            // plugin that formats text from one that can run `bash`.
            for line in grants_section(&app.plugin_grants_cache) {
                insert_line(term, line)?;
            }
            if !app.plugin_grants_cache.is_empty() {
                insert_line(term, Line::from(""))?;
            }

            for line in subscriptions_section(&app.subscriptions_cache) {
                insert_line(term, line)?;
            }
            if !app.subscriptions_cache.is_empty() {
                insert_line(term, Line::from(""))?;
            }
        }
        _ => {}
    }
    Ok(())
}
