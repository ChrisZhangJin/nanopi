use super::*;
use crate::mode::theme::SECTION;

pub(super) const FOOTER_SEP: &str = " · ";
pub(super) const FOOTER_SEP_COLS: usize = 3;

/// Add a whole footer field, including its separator, only if it fits.
pub(super) fn push_footer_field(line: &mut Line<'static>, width: usize, field: Span<'static>) {
    let sep = if line.spans.is_empty() {
        0
    } else {
        FOOTER_SEP_COLS
    };
    if field.width() != 0 && line.width() + sep + field.width() <= width {
        if sep != 0 {
            line.spans.push(Span::styled(FOOTER_SEP, STATUS_DIM));
        }
        line.spans.push(field);
    }
}

pub(super) fn profile_model_label(cfg: &crate::config::Config) -> String {
    cfg.named_model()
        .map(ToString::to_string)
        .or_else(|| cfg.model.clone())
        .unwrap_or_else(|| "not configured".into())
}

/// `/profile` lists saved settings, without project, CLI or env overrides.
pub(super) fn profile_list_lines(
    home: &std::path::Path,
    active: &str,
    width: usize,
) -> Vec<Line<'static>> {
    use crate::{config, profile};
    let mut out = StatusBlock::new("Profiles", width, 18);
    let store = crate::account::AccountStore::load_in(home).ok();
    for name in profile::list_in(home) {
        let mut block = StatusBlock::indented(width, 18, 4);
        let path = profile::config_path_in(home, &name);
        let loaded = config::load_profile_config(&path);
        let bad = match (&loaded, &store) {
            (Ok(cfg), Some(store)) => {
                let ids: Vec<&str> = store.accounts().keys().map(String::as_str).collect();
                routing::profile_ref_problems(&name, cfg, &ids)
            }
            _ => Vec::new(),
        };
        out.row(
            2,
            &format!("{name}{}", if name == active { " (active)" } else { "" }),
            Style::new().add_modifier(Modifier::BOLD),
        );
        if let Some(first) = bad.first() {
            let more = match bad.len() {
                1 => String::new(),
                n => format!(" (+{} more, see /profile show)", n - 1),
            };
            out.row(
                4,
                &format!("✗ {}{more}", first.summary()),
                Style::new().fg(Color::Red),
            );
        }
        block.field("Config", path.to_string_lossy());
        match loaded {
            Ok(cfg) => {
                block.field("Orchestrator", profile_model_label(&cfg));
                let workers = cfg.workers.as_ref();
                match workers.and_then(|w| w.pool.as_deref()) {
                    Some(pool) if !pool.is_empty() => block.field(
                        "Workers",
                        pool.iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", "),
                    ),
                    _ => match workers.and_then(|w| w.default.as_ref()) {
                        Some(model) => block.field("Workers", model.to_string()),
                        None => block.muted("Workers", "inherits orchestrator"),
                    },
                }
                match cfg.work_preference() {
                    Some(pref) => block.field("Preference", pref.label()),
                    None => block.muted("Preference", "default (fixed routing)"),
                }
                if cfg.disabled_models.is_empty() {
                    block.muted("Disabled", "none");
                } else {
                    block.field(
                        "Disabled",
                        cfg.disabled_models
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", "),
                    );
                }
            }
            // TOML diagnostics can include source text, including inline keys.
            Err(_) => block.field_styled(
                "Error",
                "could not load config; check the TOML file",
                Style::new().fg(Color::Yellow),
            ),
        }
        out.lines.extend(block.lines);
    }
    out.row(
        2,
        "/profile create <name> · /profile edit [name] · /profile use [name] · /profile show",
        STATUS_DIM,
    );
    out.row(
        2,
        "/profile copy_as_new <source> <new> · /profile rename <old> <new>",
        STATUS_DIM,
    );
    out.row(2, "/profile delete <name>", STATUS_DIM);
    out.lines
}

pub(super) fn check_profile_delete(
    home: &std::path::Path,
    name: &str,
    active: &str,
) -> std::result::Result<(), String> {
    if name == active && name != crate::profile::DEFAULT {
        return Err(format!(
            "cannot delete active profile `{name}`; switch first with /profile use <name>"
        ));
    }
    crate::profile::validate_delete_in(home, name)
}

/// Returns true if removed, false if the in-place confirmation was opened.
pub(super) fn request_profile_delete(
    app: &mut App,
    home: &std::path::Path,
    active: &str,
    name: &str,
    confirmed: bool,
) -> std::result::Result<bool, String> {
    // Recheck on Enter (or --yes); delete_in also validates the filesystem
    // entries at the point of removal.
    check_profile_delete(home, name, active)?;
    if confirmed {
        crate::profile::delete_in(home, name)?;
        return Ok(true);
    }
    app.input.clear();
    app.profile_delete = Some(ProfileDeleteConfirm {
        name: name.into(),
        menu: MenuState::new(vec![
            MenuItem::new("Cancel", "Enter or Esc", ProfileDeleteChoice::Cancel),
            MenuItem::new(
                "Delete",
                "Select with ↑/↓, then Enter",
                ProfileDeleteChoice::Delete,
            ),
        ]),
    });
    sync_palette(app);
    Ok(false)
}

pub(super) async fn handle_profile(
    term: &mut Term,
    app: &mut App,
    agent: &Arc<Mutex<Option<Agent>>>,
    cmd: ProfileCmd,
) -> Result<()> {
    fn say(term: &mut Term, msg: String, color: Color) -> Result<()> {
        insert_line(
            term,
            Line::from(vec![Span::styled(
                msg,
                Style::default().fg(color).add_modifier(Modifier::ITALIC),
            )]),
        )
    }
    let Some(home) = crate::paths::nanopi_home() else {
        return say(
            term,
            "profile: cannot resolve ~/.nanopi".to_string(),
            Color::Red,
        );
    };
    match cmd {
        ProfileCmd::List => print_status(term, profile_list_lines(&home, &crate::profile::current(), status_width(term))),
        ProfileCmd::Use(Some(name)) => handle_profile_use(term, app, agent, &home, &name, true).await,
        ProfileCmd::Use(None) => open_profile_picker(term, app, agent, &home).await,
        ProfileCmd::Show => show_active_profile(term, app, &home),
        ProfileCmd::Delete { name, confirmed } => {
            match request_profile_delete(app, &home, &crate::profile::current(), &name, confirmed) {
                Ok(false) => Ok(()),
                Ok(true) => say(term, format!("Deleted profile `{name}`."), SECTION),
                Err(e) => say(term, format!("profile: {e}"), Color::Red),
            }
        }
        ProfileCmd::Create { name, copy: true } => match crate::profile::create(&name) {
            Ok(path) => say(
                term,
                format!(
                    "created profile `{name}` at {} (a copy of `{}`). Use /profile edit {name}, then /profile use {name}",
                    path.display(),
                    crate::profile::current()
                ),
                SECTION,
            ),
            Err(e) => say(term, format!("profile: {e}"), Color::Red),
        },
        ProfileCmd::Edit(name) => {
            if agent.lock().await.is_none() || app.status == Status::Streaming || compacting(app) {
                return command_lines(term, ["Wait for the active turn to finish before editing a profile.".into()]);
            }
            let name = name.unwrap_or_else(crate::profile::current);
            if !crate::profile::exists_in(&home, &name) {
                return command_lines(term, [format!("No profile `{name}`; use /profile create {name}.")]);
            }
            open_profile_setup(term, app, &home, name, false)
        }
        ProfileCmd::Create { name, copy: false } => {
            if agent.lock().await.is_none() || app.status == Status::Streaming || compacting(app) {
                return command_lines(term, ["Wait for the active turn to finish before creating a profile.".into()]);
            }
            if let Ok(store) = crate::account::AccountStore::load_in(&home) {
                if !store.accounts().is_empty() {
                    if crate::profile::exists_in(&home, &name) {
                        return command_lines(term, [format!("Profile `{name}` already exists.")]);
                    }
                    return open_profile_setup(term, app, &home, name, true);
                }
            }
            if app.profile_wizard.is_some() {
                return say(
                    term,
                    "profile: a profile wizard is already running (Esc cancels it)".to_string(),
                    Color::Yellow,
                );
            }
            let dir = match crate::profile::prepare_dir_in(&home, &name) {
                Ok(d) => d,
                Err(e) => return say(term, format!("profile: {e}"), Color::Red),
            };
            let target = crate::wizard::WizardTarget::in_dir(&dir);
            let (flow, reply) = crate::wizard::Flow::start(target.load_draft());
            say(
                term,
                format!(
                    "new profile `{name}` → {}  (Enter accepts the [default], Esc cancels)",
                    dir.display()
                ),
                SECTION,
            )?;
            app.profile_wizard = Some(ProfileWizard { name, flow, target, account_home: None, prompt: String::new() });
            profile_wizard_drive(term, app, reply).await
        }
        ProfileCmd::Rename { old, new } => handle_profile_rename(term, app, agent, &home, &old, &new).await,
        ProfileCmd::CopyAsNew { source, name } => match crate::profile::copy_as_new_in(&home, &source, &name) {
            Ok(_) => say(term, format!("Copied `{source}` to `{name}`. Activate it with /profile use {name}."), SECTION),
            Err(e) => say(term, format!("profile: {e}"), Color::Red),
        },
    }
}

/// Why the profile this session uses cannot be renamed right now, if it
/// cannot. Agent children inherit the name through `NANOPI_PROFILE`, so
/// live or queued agents would look for a profile that no longer exists.
pub(super) fn profile_rename_busy(
    turn_in_flight: bool,
    compacting: bool,
    live_agents: usize,
) -> Option<String> {
    if turn_in_flight {
        Some("a turn is in flight; try again once it finishes".into())
    } else if compacting {
        Some("compaction is running; try again once it finishes".into())
    } else if live_agents > 0 {
        Some(format!(
            "{} still running or queued and inherit{} this profile name; wait for them or /agents stop",
            agents_phrase(live_agents),
            if live_agents == 1 { "s" } else { "" }
        ))
    } else {
        None
    }
}

/// After the active profile was renamed on disk: select the new name in
/// this process and retarget everything that carries it. The live
/// endpoint (including a session `/model` choice) is kept; only the
/// implicit `@<profile>` account label and the worker roster follow.
pub(super) fn apply_active_profile_rename(
    app: &mut App,
    agent: &mut Agent,
    home: &std::path::Path,
    old: &str,
    new: &str,
) {
    crate::profile::set_current(new);
    app.active_profile = new.to_string();
    let (old_account, new_account) = (format!("@{old}"), format!("@{new}"));
    if app.account_id == old_account {
        app.account_id = new_account.clone();
        // Same endpoint under a new label: keep the footer segment.
        agent.main_usage.rename_account(&old_account, &new_account);
        // Latency samples are keyed by account; rebuild the same provider.
        let (base_url, api_key, model) = (
            agent.base_url.clone(),
            agent.api_key.clone(),
            agent.model.clone(),
        );
        agent.provider = session_provider(app, &base_url, &api_key, &model);
    }
    if let Some(probe) = app
        .model_probe
        .as_mut()
        .filter(|p| p.endpoint.account_id == old_account)
    {
        probe.endpoint.account_id = new_account.clone();
    }
    crate::tool::agent::update_launch_spec(|s| {
        s.profile = Some(new.to_string());
        if let Some(p) = s.parent.as_mut().filter(|p| p.account_id == old_account) {
            p.account_id = new_account.clone();
        }
    });
    // Rebuild the roster from the renamed config (its default account
    // may be the implicit `@<profile>` one). configure() re-reads the
    // current profile, which is now `new`.
    if let Ok(cfg) = crate::config::load_config(&app.cwd) {
        reload_worker_roster(home, &cfg, None, app, agent);
    }
}

/// Apply the rename and return whether it changed this session's selection.
pub(super) fn request_profile_rename(
    app: &mut App,
    agent: Option<&mut Agent>,
    home: &std::path::Path,
    old: &str,
    new: &str,
    live: usize,
) -> std::result::Result<bool, String> {
    let active = crate::profile::current() == old;
    if active {
        if let Some(reason) = profile_rename_busy(
            agent.is_none() || app.status == Status::Streaming,
            compacting(app),
            live,
        ) {
            return Err(format!(
                "cannot rename active profile `{old}` now: {reason}"
            ));
        }
    }
    crate::profile::rename_in(home, old, new)?;
    if let Some(a) = agent.filter(|_| active) {
        apply_active_profile_rename(app, a, home, old, new);
    }
    Ok(active)
}

pub(super) async fn handle_profile_rename(
    term: &mut Term,
    app: &mut App,
    agent: &Arc<Mutex<Option<Agent>>>,
    home: &std::path::Path,
    old: &str,
    new: &str,
) -> Result<()> {
    let result = if crate::profile::current() == old {
        // Hold the agent slot so no turn starts between the check and the update.
        let mut guard = agent.lock().await;
        let live = live_agents(crate::agent_registry::global().as_deref());
        request_profile_rename(app, guard.as_mut(), home, old, new, live)
    } else {
        request_profile_rename(app, None, home, old, new, 0)
    };
    let active = match result {
        Ok(active) => active,
        Err(e) => return command_lines(term, [format!("profile: {e}")]),
    };
    let mut lines = vec![format!("Renamed profile `{old}` to `{new}`.")];
    if active {
        lines.push(format!("This session now uses `{new}`."));
    }
    lines.push(format!(
        "Other nanopi sessions or background workers still using `{old}` must restart or select `{new}` with /profile use {new}."
    ));
    command_lines(term, lines)
}

/// How an answer is echoed into scrollback: the API key is masked.
pub(super) fn wizard_echo(prompt: &str, answer: &str, secret: bool) -> String {
    let shown = if secret && !answer.is_empty() {
        format!("•••• ({} chars)", answer.chars().count())
    } else {
        answer.to_string()
    };
    format!("{prompt}{shown}")
}

pub(super) async fn profile_wizard_input(
    term: &mut Term,
    app: &mut App,
    text: String,
) -> Result<()> {
    let Some(w) = app.profile_wizard.as_mut() else {
        return Ok(());
    };
    let answer = crate::wizard::clean_input(&text);
    let echo = wizard_echo(&w.prompt, &answer, w.flow.asking_secret());
    let reply = w.flow.answer(&answer);
    insert_line(
        term,
        Line::from(vec![Span::styled(
            echo,
            Style::default().fg(Color::DarkGray),
        )]),
    )?;
    profile_wizard_drive(term, app, reply).await
}

/// The status line while a wizard waits for input. An account whose id
/// is not chosen yet shows as `account (new)`.
pub(super) fn wizard_status_note(w: &ProfileWizard, prompt: &str) -> String {
    let kind = if w.account_home.is_some() {
        "account"
    } else {
        "profile"
    };
    let name = w.flow.account_id().unwrap_or(&w.name);
    let name = if name.is_empty() { "(new)" } else { name };
    format!("{kind} {name}: {}  (Esc cancels)", prompt.trim_end())
}

/// Act on a wizard reply: print its lines, then show the next question,
/// probe, or finish. Loops through probe failures (which yield a new
/// question) until the wizard needs input again or is done.
pub(super) async fn profile_wizard_drive(
    term: &mut Term,
    app: &mut App,
    mut reply: crate::wizard::Reply,
) -> Result<()> {
    use crate::wizard::Next;
    fn say(term: &mut Term, msg: String, color: Color) -> Result<()> {
        insert_line(
            term,
            Line::from(vec![Span::styled(msg, Style::default().fg(color))]),
        )
    }
    loop {
        for l in reply.lines.iter().filter(|l| !l.is_empty()) {
            say(term, l.clone(), SECTION)?;
        }
        let Some(w) = app.profile_wizard.as_mut() else {
            return Ok(());
        };
        match reply.next {
            Next::Ask(prompt) => {
                app.status_note = Some(wizard_status_note(w, &prompt));
                w.prompt = prompt;
                return Ok(());
            }
            Next::Abort => {
                app.profile_wizard = None;
                app.status_note = None;
                return Ok(());
            }
            next @ (Next::Probe | Next::SaveUnprobed) if w.account_home.is_some() => {
                let a = w.flow.answers();
                if next == Next::Probe {
                    let msg = match crate::wizard::probe_account_url(&a.base_url, &a.api_kind) {
                        Ok(url) => format!("Probing GET {url} …"),
                        Err(_) => "Probing endpoint…".to_string(),
                    };
                    say(term, msg.clone(), SECTION)?;
                    app.status_note = Some(msg);
                    redraw(term, app)?;
                    let report =
                        crate::wizard::probe_account(&a.base_url, &a.api_kind, &a.api_key).await;
                    let Some(w) = app.profile_wizard.as_mut() else {
                        return Ok(());
                    };
                    if !report.ok {
                        let failed = w.flow.account_probe_failed(&report);
                        // The failure lines are shown in red, not as wizard chatter.
                        for l in &failed.lines {
                            say(
                                term,
                                l.clone(),
                                if l.starts_with("hint:") {
                                    Color::Yellow
                                } else {
                                    Color::Red
                                },
                            )?;
                        }
                        reply = crate::wizard::Reply {
                            lines: vec![],
                            next: failed.next,
                        };
                        continue;
                    }
                    say(term, report.ok_line(), SECTION)?;
                }
                let mut w = app.profile_wizard.take().expect("checked above");
                app.status_note = None;
                if let Some(id) = w.flow.account_id() {
                    w.name = id.to_string();
                }
                let home = w.account_home.take().expect("account mode");
                // Re-check right before saving: the id may have been taken meanwhile.
                let saved = crate::wizard::check_new_account(&home, &w.name)
                    .and_then(|()| crate::wizard::finish_account(&home, &w.name, &a));
                return match saved {
                    Ok(()) => {
                        say(
                            term,
                            crate::wizard::discover_new_account(&home, &w.name).await,
                            Color::Green,
                        )?;
                        say(term, account_pool_hint(&w.name), Color::Green)
                    }
                    Err(e) => say(term, format!("account: {e}"), Color::Red),
                };
            }
            Next::SaveUnprobed => {
                app.profile_wizard = None;
                app.status_note = None;
                return Ok(());
            }
            Next::Probe => {
                crate::wizard::save_target_draft(&w.target, &w.flow);
                let a = w.flow.answers();
                say(term, "Probing endpoint…".into(), SECTION)?;
                app.status_note = Some("Probing endpoint…".into());
                redraw(term, app)?;
                let probed =
                    crate::wizard::probe_config(&a.base_url, &a.api_kind, &a.model, &a.api_key)
                        .await;
                let Some(w) = app.profile_wizard.as_mut() else {
                    return Ok(());
                };
                match probed {
                    Err(e) => reply = w.flow.probe_failed(&e),
                    Ok(()) => {
                        let w = app.profile_wizard.take().expect("checked above");
                        app.status_note = None;
                        say(term, "probe OK.".into(), SECTION)?;
                        return match crate::wizard::finish(&w.target, &a) {
                            Ok(lines) => {
                                for l in lines {
                                    say(term, l, SECTION)?;
                                }
                                say(
                                    term,
                                    format!(
                                        "profile `{0}` created. Switch to it with /profile use {0}",
                                        w.name
                                    ),
                                    Color::Green,
                                )
                            }
                            Err(e) => say(term, format!("profile: {e:#}"), Color::Red),
                        };
                    }
                }
            }
        }
    }
}

/// `/profile use <name>`: validate the target fully BEFORE changing
/// anything (it exists, parses, and resolves to a model + key), then
/// persist it, swap the live Agent's provider/model/endpoint/key, point
/// future agent children at it, and run the `/reload` steps so hooks,
/// skills and extensions come from the new profile too.
pub(super) async fn handle_profile_use(
    term: &mut Term,
    app: &mut App,
    agent: &Arc<Mutex<Option<Agent>>>,
    home: &std::path::Path,
    name: &str,
    activate: bool,
) -> Result<()> {
    if compacting(app) {
        return goal_line(
            term,
            "profile: compaction is running — try again once it finishes",
            Color::Yellow,
        );
    }
    switch_profile(term, app, agent, home, name, activate, true).await
}

/// The body of [`handle_profile_use`]. `compact_first`: let the outgoing
/// model compact before anything changes (false once it has).
async fn switch_profile(
    term: &mut Term,
    app: &mut App,
    agent: &Arc<Mutex<Option<Agent>>>,
    home: &std::path::Path,
    name: &str,
    activate: bool,
    compact_first: bool,
) -> Result<()> {
    fn warn(term: &mut Term, msg: String) -> Result<()> {
        insert_line(
            term,
            Line::from(vec![Span::styled(
                msg,
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )]),
        )
    }
    // The Agent is moved out of the slot while a turn runs; switching
    // the provider under it is not possible, so say so.
    if agent.lock().await.is_none() || app.status == Status::Streaming {
        return warn(
            term,
            "profile: a turn is in flight — try again once it finishes".to_string(),
        );
    }
    if !crate::profile::exists_in(home, name) {
        return warn(
            term,
            format!(
                "profile: no profile `{name}`. Profiles: {} (create one with /profile create {name})",
                crate::profile::list().join(", ")
            ),
        );
    }
    let path = crate::profile::config_path_in(home, name);
    let cfg = match crate::config::load_config_from(Some(&path), &app.cwd) {
        Ok(c) => c,
        Err(_) => {
            return warn(
                term,
                format!("profile `{name}`: could not load profile/project TOML"),
            )
        }
    };
    let ep = match crate::profile::resolve_endpoint_in(home, name, &cfg, |k| std::env::var(k).ok())
    {
        Ok(ep) => ep,
        Err(e) => {
            return warn(
                term,
                format!("profile `{name}` not switched: {e} ({})", path.display()),
            )
        }
    };
    // The target is valid. If the outgoing model should compact first, the
    // switch continues in `finish_profile_switch`.
    if compact_first && start_switch_compact(app, agent, &ep, home, name, activate) {
        return redraw(term, app);
    }
    {
        let mut g = agent.lock().await;
        let Some(a) = g.as_mut() else {
            return warn(
                term,
                "profile: a turn is in flight — try again once it finishes".into(),
            );
        };
        if activate {
            if let Err(e) = crate::profile::switch(name) {
                return warn(term, format!("profile: {e}"));
            }
        }
        apply_profile_endpoint(app, a, home, &cfg, &ep);
    }
    insert_line(
        term,
        Line::from(vec![Span::styled(
            format!("[profile → {name}: {} @ {}]", ep.model, ep.base_url),
            Style::default().fg(SECTION).add_modifier(Modifier::ITALIC),
        )]),
    )?;
    // Hooks, skills, extensions and the system prompt, from the new
    // profile (load_config now reads it).
    handle_reload(term, app, agent).await?;
    Ok(())
}

/// A validated profile switch waiting for the outgoing model's compaction.
pub(super) struct PendingSwitch {
    home: PathBuf,
    name: String,
    activate: bool,
    pub(super) skip: CancellationToken,
}

impl PendingSwitch {
    /// The session ends before the switch could be applied: save the
    /// selection for the next start, as `/profile use` promises.
    pub(super) fn remember(&self) {
        if self.activate {
            if let Err(e) = crate::profile::switch(&self.name) {
                crate::note!("profile: {e}");
            }
        }
    }
}

/// Let the outgoing endpoint, whose prompt cache holds this conversation,
/// compact it before a switch to `ep`. Runs in `compact_task` like
/// `/compact`: the UI stays live and new input waits. Returns false when
/// there is nothing to do (same endpoint, not eligible, no budget).
fn start_switch_compact(
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    ep: &crate::account::ResolvedEndpoint,
    home: &std::path::Path,
    name: &str,
    activate: bool,
) -> bool {
    use crate::agent::loop_::compact_gate::{LeaveOutcome, SWITCH_TRIGGER};
    let Ok(mut g) = agent_slot.try_lock() else {
        return false;
    };
    let due = g.as_ref().is_some_and(|a| {
        (&app.account_id, &a.model) != (&ep.account_id, &ep.model)
            && a.leaving_compact_due(&ep.model)
    });
    if !due || !summary_budget_ok(app) {
        return false;
    }
    let Some(mut a) = g.take() else {
        return false;
    };
    drop(g);
    let skip = CancellationToken::new();
    app.status_note = Some(format!(
        "compacting on {} before switching · Esc skips",
        agents_strip::sanitize(&a.model)
    ));
    app.pending_switch = Some(PendingSwitch {
        home: home.to_path_buf(),
        name: name.to_string(),
        activate,
        skip: skip.clone(),
    });
    let slot = agent_slot.clone();
    let next_model = ep.model.clone();
    app.compact_task = Some(tokio::spawn(async move {
        let before = a.context.estimate_chars();
        let ran = a
            .compact_before_leaving(SWITCH_TRIGGER, &next_model, LEAVE_COMPACT_LIMIT, skip)
            .await
            == LeaveOutcome::Committed;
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
    true
}

/// Continue the switch once the outgoing model's pass ended, however it
/// ended. The target is validated again: it may have changed meanwhile.
pub(super) async fn finish_profile_switch(
    term: &mut Term,
    app: &mut App,
    agent: &Arc<Mutex<Option<Agent>>>,
    switch: PendingSwitch,
    ran: bool,
) -> Result<()> {
    app.status_note = None;
    if !ran {
        dim_line(term, "[not compacted before the switch; full history kept]")?;
    }
    switch_profile(
        term,
        app,
        agent,
        &switch.home,
        &switch.name,
        switch.activate,
        false,
    )
    .await
}

/// Apply the profile connection and routes without changing the live mode
/// or tool registry. Only startup and explicit on/off own that decision.
pub(super) fn apply_profile_endpoint(
    app: &mut App,
    agent: &mut Agent,
    home: &std::path::Path,
    cfg: &crate::config::Config,
    ep: &crate::account::ResolvedEndpoint,
) {
    swap_endpoint(app, agent, ep);
    refresh_worker_routing(home, cfg, ep);
    app.active_profile = crate::profile::current();
}
