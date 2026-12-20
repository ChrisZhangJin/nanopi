use super::*;

pub(super) async fn handle_reload(
    term: &mut Term,
    app: &mut App,
    agent: &Arc<Mutex<Option<Agent>>>,
) -> Result<()> {
    use ratatui::text::Line as L;

    // ── 1. config.toml (skills and routing refresh; live endpoint unchanged) ──
    // `extensions` is `None`, not an empty vec, when the config failed
    // to parse. The distinction is the whole point: an empty vec means
    // "the user configured no extensions", which would UNLOAD every
    // running plugin. A config that failed to parse says nothing about
    // what the user wants loaded, and acting on it would turn a typo in
    // `[skills]` into the silent removal of every plugin.
    let (extensions, config_note, routing_cfg) = match crate::config::load_config(&app.cwd) {
        Ok(cfg) => {
            app.skill_load.disabled = cfg.skills.disabled.clone();
            (Some(cfg.extensions.clone()), None, Some(cfg))
        }
        Err(e) => (None, Some(format!("config.toml: {e}")), None),
    };

    // ── 2. settings.toml → hooks ──
    let (hooks_new, settings_note): (Option<HooksConfig>, Option<String>) =
        match settings::load_settings_report(&app.cwd, app.project_trusted) {
            Ok((h, ignored)) => (
                Some(h),
                (ignored > 0).then(|| settings::ignored_project_message(ignored)),
            ),
            Err(e) => (None, Some(format!("settings.toml: {e}"))),
        };

    // ── 3. skills — uses the (possibly refreshed) disabled list ──
    let skill_result = crate::resources::load_skills(app.skill_load.clone().into_options());
    let n_skills = skill_result.skills.len();
    let n_diagnostics = skill_result.diagnostics.len();

    // ── 4. apply to the live agent under the async lock ──
    let mut ext_report: Option<crate::agent::build::ExtensionReloadReport> = None;
    // The agent is MOVED OUT of the slot for the duration of a turn, so
    // a `/reload` typed mid-stream finds it empty and every branch below
    // is skipped. That used to be reported as
    // "extensions unchanged (config.toml did not parse)" — the fallback
    // arm for a `None` report — which is a plain untruth when the config
    // parses fine, and it sends the user off to debug TOML while the
    // real answer is "a turn is running". Skills and hooks are silently
    // not applied either, so the honest line names the whole no-op.
    let mut agent_busy = false;
    let n_hooks: usize = {
        let mut g = agent.lock().await;
        if let Some(a) = g.as_mut() {
            if let (Some(cfg), Some(home)) = (&routing_cfg, crate::paths::nanopi_home()) {
                reload_worker_roster(&home, cfg, None, app, a);
            }
            a.skills = skill_result.skills.clone();
            if let Some(ref h) = hooks_new {
                a.hooks = h.clone();
            }
            // BEFORE the prompt is recomposed below, the same ordering
            // constraint both Agent construction paths carry: the
            // system prompt's tool list has to describe the registry
            // as it is after the reload, or a plugin tool added by this
            // very reload would be registered and unmentioned.
            if let Some(ref exts) = extensions {
                ext_report = Some(reload_extensions_guarded(app, a, exts));
            }
            // Through `set_system_base`, not a direct assignment to
            // `context.system`: this replaces the BASE, and an active
            // plugin context contribution survives the reload (see the
            // doc comment above — `[[extensions]]` is not reloaded
            // either).
            //
            // Must go through `orchestrator_aware_base_prompt` (which uses
            // `compose_system_prompt_mode` with `app.orchestrator` and the MCP
            // catalogue), not the plain `compose_system_prompt`:
            // `/reload` does not rebuild `a.registry` from scratch, so if
            // orchestrator mode is active the registry here is still the
            // restricted one — a prompt composed with the non-orchestrator
            // template would describe `write`/`edit`/`bash` as available
            // and drop the orchestrator workflow instructions, breaking
            // the registry/prompt sync invariant (T-06-04/T-06-06).
            // todo-0.19.1 #7: a personality switch lives in the BASE
            // (appended after `orchestrator_aware_base_prompt`), so a
            // reload must re-append it or `/reload` would silently
            // clear the session's mode until the next `/personality`.
            let base = orchestrator_aware_base_prompt(a, app.orchestrator);
            let base = append_personality_to_base(&base, a.personality);
            a.set_system_base(base);
            let h = &a.hooks;
            h.tool_execution_start.len()
                + h.tool_execution_end.len()
                + h.input.len()
                + h.session_start.len()
                + h.session_shutdown.len()
        } else {
            agent_busy = true;
            0
        }
    };
    app.skills_cache = skill_result.skills;
    // The three plugin caches the TUI renders from — see
    // `refresh_status`, which does the same for every other path. A
    // reload that swapped the Agent's tables and left these stale would
    // leave `/tools` and the command palette describing the plugins that
    // used to be loaded.
    {
        let g = agent.lock().await;
        if let Some(a) = g.as_ref() {
            app.commands_cache = a.plugin_commands.clone();
            app.subscriptions_cache = a.event_subscribers.subscriptions();
            app.plugin_grants_cache = a.plugin_grants.clone();
        }
    }

    // ── 5. report to scrollback ──
    insert_line(
        term,
        L::from(vec![Span::styled(
            format!(
                "[reloaded] {n_skills} skill(s), {n_hooks} hook(s) · {}{}",
                reload_extensions_clause(ext_report.as_ref(), agent_busy),
                if let Some(e) = &config_note {
                    format!(" · {e}")
                } else {
                    String::new()
                },
            ),
            Style::default()
                .fg(Color::Indexed(108))
                .add_modifier(Modifier::BOLD),
        )]),
    )?;
    if let Some(e) = &settings_note {
        insert_line(
            term,
            L::from(vec![Span::styled(
                format!("  {e}"),
                Style::default().fg(Color::Yellow),
            )]),
        )?;
    }
    for d in &skill_result.diagnostics {
        insert_line(
            term,
            L::from(vec![Span::styled(
                format!("  skill: {} ({})", d.message, d.path.display()),
                Style::default().fg(Color::Yellow),
            )]),
        )?;
    }
    // Warnings and errors from the extension load. Rendered HERE, into
    // scrollback, rather than through `render::notice`: that writes to
    // stderr, which is correct at startup and lands on top of the TUI
    // once it owns the screen. `reload_extensions` carries them out for
    // exactly this reason.
    for note in ext_report.iter().flat_map(|r| r.notes.iter()) {
        insert_line(
            term,
            L::from(vec![Span::styled(
                format!("  extension: {note}"),
                Style::default().fg(Color::Yellow),
            )]),
        )?;
    }
    // A failed plugin gets its own line, not just a name in the summary
    // above: the reason it failed is the only thing the user can act
    // on, and it is what tells them the previous instance is still the
    // one running.
    for (name, err) in ext_report.iter().flat_map(|r| r.failed.iter()) {
        insert_line(
            term,
            L::from(vec![Span::styled(
                format!(
                    "  extension {name}: failed to reload ({err}) — the \
                     previously loaded instance is still running"
                ),
                Style::default().fg(Color::Red),
            )]),
        )?;
    }
    let ext_quiet = ext_report
        .as_ref()
        .is_none_or(|r| r.notes.is_empty() && r.failed.is_empty());
    if n_diagnostics == 0 && settings_note.is_none() && config_note.is_none() && ext_quiet {
        insert_line(
            term,
            L::from(vec![Span::styled(
                "  no warnings".to_string(),
                Style::default().fg(Color::DarkGray),
            )]),
        )?;
    }
    insert_line(term, L::from(""))?;
    Ok(())
}
