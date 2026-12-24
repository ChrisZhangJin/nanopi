use crate::mode::theme::SECTION;
use crate::mode::tui::*;

/// The `/show…` family: hotkeys, settings, keybindings, skills, images,
/// MCP servers and the tool list.
pub(in crate::mode::tui) async fn show_actions(
    action: KeyAction,
    app: &mut App,
    term: &mut Term,
    _agent_slot: &Arc<Mutex<Option<Agent>>>,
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
                (
                    "Ctrl+T",
                    "open / close the Trace panel (tools and thinking)",
                ),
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
                    Style::default().fg(SECTION).add_modifier(Modifier::BOLD),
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
            let skills = &app.skills_cache;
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
                        Style::default().fg(SECTION).add_modifier(Modifier::BOLD),
                    )]),
                )?;
                for s in skills {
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
        KeyAction::ShowTools(name) => {
            // Read the live registry rather than a cache: `/new`,
            // `/resume` and `/fork` rebuild the Agent (and reload
            // plugins), so a snapshot taken at startup would go stale
            // in exactly the sessions where a user is most likely to
            // ask what changed.
            let width = term.size().map(|r| r.width).unwrap_or(80) as usize;
            if !name.is_empty() {
                for line in tool_list::detail_lines(&app.tools_cache, &name, width) {
                    insert_line(term, line)?;
                }
                insert_line(term, Line::from(""))?;
                return Ok(());
            }
            for line in tool_list::inventory_lines(&app.tools_cache, width) {
                insert_line(term, line)?;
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
