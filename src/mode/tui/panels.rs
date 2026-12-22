use super::*;

/// `/profile use` with no name: list the profiles and let the next Enter pick one.
pub(super) async fn open_profile_picker(
    term: &mut Term,
    app: &mut App,
    agent: &Arc<Mutex<Option<Agent>>>,
    home: &std::path::Path,
) -> Result<()> {
    use crate::profile;
    if agent.lock().await.is_none() || app.status == Status::Streaming || compacting(app) {
        return command_lines(
            term,
            ["Wait for the active turn to finish before selecting a profile.".into()],
        );
    }
    let names = profile::list_in(home);
    let active = profile::current();
    command_lines(
        term,
        names.iter().enumerate().map(|(i, name)| {
            format!(
                "  {}. {name}{}",
                i + 1,
                if *name == active { " (active)" } else { "" }
            )
        }),
    )?;
    app.input.clear();
    app.palette = None;
    app.status_note = Some("Profile: number or name; Enter keeps current, Esc cancels".into());
    app.profile_picker = Some(names);
    Ok(())
}

/// `/profile show`: the active profile and its effective routing, offline.
pub(super) fn show_active_profile(
    term: &mut Term,
    app: &App,
    home: &std::path::Path,
) -> Result<()> {
    use crate::{account::AccountStore, profile};
    let result = (|| -> std::result::Result<_, String> {
        let name = profile::current();
        let path = profile::config_path_in(home, &name);
        let cfg = crate::config::load_config_from(Some(&path), &app.cwd)
            .map_err(|_| "Cannot load active profile/project config; fix the TOML and retry")?;
        let store = AccountStore::load_in(home)?;
        let lists = crate::discovery::snapshots(home, &store, None)?;
        let ids: Vec<&str> = store.accounts().keys().map(String::as_str).collect();
        let mut problems = ref_problem_lines(&profile_ref_problems(&name, &cfg, &ids));
        problems.extend(routing_show_lines(
            &name,
            (&app.account_id, &app.model),
            app.orchestrator,
            &cfg,
            &lists,
            crate::tool::agent::worker_routing().as_deref(),
            status_width(term),
        ));
        Ok(problems)
    })();
    match result {
        Ok(lines) => print_status(term, lines),
        Err(e) => command_lines(term, [format!("Profile: {e}")]),
    }
}

/// Open the `/profile edit|create` overlay on the profile's current
/// routing and the discovered catalogue.
pub(super) fn open_profile_setup(
    term: &mut Term,
    app: &mut App,
    home: &std::path::Path,
    name: String,
    create: bool,
) -> Result<()> {
    use crate::{account::AccountStore, profile, wizard, worker_routing};
    let result = (|| -> std::result::Result<_, String> {
        let path = profile::config_path_in(home, &name);
        let cfg = crate::config::load_config_from(Some(&path), &app.cwd)
            .map_err(|_| "Cannot load profile/project config")?;
        let mut models = worker_routing::discovered(home, &AccountStore::load_in(home)?);
        for m in &mut models {
            worker_routing::apply_profile_metadata(m, cfg.workers.as_ref());
        }
        let model = (!create)
            .then(|| {
                cfg.named_model().map(ToString::to_string).or_else(|| {
                    profile::resolve_endpoint_in(home, &name, &cfg, |k| std::env::var(k).ok())
                        .ok()
                        .map(|ep| worker_routing::model_label(&ep.account_id, &ep.model))
                })
            })
            .flatten();
        if model.is_none() && models.is_empty() {
            return Err("No chat models available. Add an account with /account add, then use /model refresh.".into());
        }
        let pool = cfg
            .workers
            .as_ref()
            .and_then(|w| w.pool.as_ref())
            .map(|p| p.iter().map(ToString::to_string).collect::<Vec<_>>());
        let disabled = cfg
            .disabled_models
            .iter()
            .map(ToString::to_string)
            .collect();
        Ok((
            models,
            wizard::ProfileCurrent {
                model,
                pool,
                preference: cfg.work_preference(),
                disabled,
            },
        ))
    })();
    let (models, current) = match result {
        Ok(v) => v,
        Err(e) => return command_lines(term, [format!("Profile `{name}`: {e}")]),
    };
    if let Ok(store) = AccountStore::load_in(home) {
        crate::provider::balance::refresh_in_background(home, &store);
    }
    let editor = crate::mode::profile_editor::ProfileEditor::new(name, create, models, current)
        .with_global_disabled(&AccountStore::load_in(home).unwrap_or_default())
        .with_latency(crate::provider::latency::snapshot(home))
        .with_balances(crate::provider::balance::labels(home))
        .with_outcomes(
            &crate::worker_routing::load_outcomes(chrono::Utc::now().timestamp_millis())
                .unwrap_or_default(),
        );
    app.input.clear();
    app.palette = None;
    app.status_note = None;
    app.profile_editor = Some(editor);
    Ok(())
}

/// Validate and write the editor's answers with the text setup's
/// semantics: an explicitly chosen orchestrator must resolve to an
/// account and key first; a new profile's folder is created only now.
pub(super) fn save_profile_editor(
    editor: &crate::mode::profile_editor::ProfileEditor,
) -> std::result::Result<crate::mode::profile_editor::Saved, String> {
    use crate::{
        account::{AccountStore, ModelRef},
        profile, wizard,
    };
    let answers = editor.answers()?;
    let name = editor.name();
    let home = crate::paths::nanopi_home().ok_or("Cannot resolve nanopi home")?;
    if let Some(model) = &answers.model {
        let store = AccountStore::load_in(&home)?;
        store.resolve_model(&model.parse::<ModelRef>()?, "", |k| std::env::var(k).ok())?;
    }
    if editor.create() {
        profile::prepare_dir_in(&home, name)?;
    }
    let path = profile::config_path_in(&home, name);
    wizard::save_profile_setup(&home, &path, &answers)?;
    Ok(crate::mode::profile_editor::Saved {
        path,
        checked: answers.model,
        active: name == crate::profile::current(),
    })
}

/// Act on a decision from the profile editor overlay. Saving keeps the
/// overlay open on its result; the active profile is then re-applied to
/// this session exactly as the text setup did (no profile switch).
pub(super) async fn profile_editor_event(
    term: &mut Term,
    app: &mut App,
    agent: &Arc<Mutex<Option<Agent>>>,
    ev: crate::mode::profile_editor::EditorEvent,
) -> Result<()> {
    use crate::mode::profile_editor::EditorEvent;
    match ev {
        EditorEvent::None => redraw(term, app),
        EditorEvent::Cancel | EditorEvent::Close => {
            let Some(e) = app.profile_editor.take() else {
                return Ok(());
            };
            app.status_note = None;
            redraw(term, app)?;
            command_lines(term, e.transcript())
        }
        EditorEvent::Save => {
            let Some(e) = app.profile_editor.as_mut() else {
                return Ok(());
            };
            let result = save_profile_editor(e);
            let reload = result
                .as_ref()
                .ok()
                .filter(|s| s.active)
                .map(|_| e.name().to_string());
            e.finish(result);
            redraw(term, app)?;
            if let (Some(name), Some(home)) = (reload, crate::paths::nanopi_home()) {
                handle_profile_use(term, app, agent, &home, &name, false).await?;
            }
            Ok(())
        }
    }
}

pub(super) async fn account_panel_event(
    term: &mut Term,
    app: &mut App,
    agent: &Arc<Mutex<Option<Agent>>>,
    ev: crate::mode::account_panel::PanelEvent,
) -> Result<()> {
    use crate::mode::account_panel::PanelEvent;
    match ev {
        PanelEvent::None => {}
        PanelEvent::Close => {
            app.account_panel = None;
            app.status_note = None;
        }
        PanelEvent::Changed => {
            app.model_probe = None;
            if let Some(p) = app.account_panel.as_mut() {
                app.account_vision_stale |= std::mem::take(&mut p.vision_changed);
            }
            // Never wait on the agent from a key press: a running turn or
            // compaction can hold the slot for minutes and the panel would
            // stop answering keys. The file is already saved; routing is
            // refreshed now if the slot is free, otherwise on a later tick.
            match agent.try_lock() {
                Ok(mut g) if g.is_some() || !app.account_vision_stale => {
                    app.account_routing_stale = false;
                    refresh_account_routing(app, g.as_mut());
                }
                _ => app.account_routing_stale = true,
            }
        }
        PanelEvent::EditAccount(id) => {
            app.account_panel = None;
            match crate::paths::nanopi_home()
                .ok_or_else(|| "cannot resolve ~/.nanopi".to_string())
                .and_then(|home| crate::wizard::AccountEditor::open(&home, &id))
            {
                Ok(editor) => {
                    app.account_editor = Some(AccountForm {
                        editor,
                        focus: 0,
                        editing: false,
                        confirm: false,
                        error: None,
                    })
                }
                Err(e) => {
                    redraw(term, app)?;
                    return command_lines(term, [format!("account: {e}")]);
                }
            }
        }
    }
    redraw(term, app)
}

pub(super) fn refresh_account_routing(app: &mut App, mut agent: Option<&mut Agent>) {
    // The provider holds the vision override it was built with.
    if let Some(a) = agent.as_deref_mut() {
        if std::mem::take(&mut app.account_vision_stale) {
            a.provider = session_provider(app, &a.base_url, &a.api_key, &a.model);
        }
    }
    retarget_worker_routing(app, agent, None);
}

/// Rebuild the worker roster (and the prompt/tool schema that show it).
/// Legacy configurations may follow the session's new `/model` endpoint;
/// preference-driven profiles keep their saved routing endpoint.
pub(super) fn retarget_worker_routing(
    app: &mut App,
    agent: Option<&mut Agent>,
    parent: Option<&crate::account::ResolvedEndpoint>,
) {
    let (Some(a), Some(home), Ok(cfg)) = (
        agent,
        crate::paths::nanopi_home(),
        crate::config::load_config(&app.cwd),
    ) else {
        return;
    };
    // /model is a session override, not an edit to preference-driven routes.
    let parent = if cfg.work_preference().is_some() {
        None
    } else {
        parent
    };
    reload_worker_roster(&home, &cfg, parent, app, a);
}

pub(super) fn reload_worker_roster(
    home: &std::path::Path,
    cfg: &crate::config::Config,
    parent: Option<&crate::account::ResolvedEndpoint>,
    app: &App,
    a: &mut Agent,
) {
    let Ok(store) = crate::account::AccountStore::load_in(home) else {
        return;
    };
    crate::tool::agent::update_launch_spec(|s| {
        if let Some(parent) = parent.cloned().or_else(|| s.parent.clone()) {
            s.configure(home, store, cfg, parent);
        }
    });
    a.context.tools = a.registry.all_specs();
    a.set_system_base(orchestrator_aware_base_prompt(a, app.orchestrator));
}

/// `/backup export|import …`: parse with the CLI's parser, then hand the
/// input line to a [`crate::backup::cli::Prompt`] modal.
pub(super) fn start_backup(term: &mut Term, app: &mut App, arg: &str) -> Result<()> {
    use crate::backup::cli::{parse_words, Prompt, Request, USAGE};
    let Some(home) = crate::paths::nanopi_home() else {
        return command_lines(term, ["backup: cannot resolve ~/.nanopi".into()]);
    };
    let words: Vec<String> = arg.split_whitespace().map(str::to_owned).collect();
    if words.is_empty() {
        return command_lines(
            term,
            USAGE.lines().map(|l| l.replace("backup ", "/backup ")),
        );
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| home.clone());
    match parse_words(&words, &cwd) {
        Ok(
            Request::Export {
                password_stdin: true,
                ..
            }
            | Request::Import {
                password_stdin: true,
                ..
            },
        ) => command_lines(
            term,
            ["backup: --password-stdin is only available from the command line".into()],
        ),
        Ok(request) => {
            let prompt = Prompt::new(&home, request).interactive_review();
            command_lines(
                term,
                [format!("{} · Esc cancels", prompt.title()), prompt.prompt()],
            )?;
            app.backup_prompt = Some(prompt);
            Ok(())
        }
        Err(e) => command_lines(term, e.lines().map(|l| format!("backup: {l}"))),
    }
}

/// One answer for the backup modal. Passwords are never echoed; key
/// derivation runs on a blocking thread while export phases show in the
/// status line. The running session is never reloaded — imported data
/// applies to new sessions.
pub(super) async fn backup_prompt_input(
    term: &mut Term,
    app: &mut App,
    input: String,
) -> Result<()> {
    use crate::backup::cli::Reply;
    let Some(mut prompt) = app.backup_prompt.take() else {
        return Ok(());
    };
    let input = zeroize::Zeroizing::new(input);
    app.status_note = Some("backup: working…".into());
    redraw(term, app)?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut task = tokio::task::spawn_blocking(move || {
        let reply = prompt.answer_with_progress(&input, &mut |phase| {
            let _ = tx.send(phase);
        });
        (prompt, reply)
    });
    let (prompt, reply) = loop {
        tokio::select! {
            done = &mut task => break done?,
            Some(phase) = rx.recv() => {
                app.status_note = Some(format!("backup: {}", phase.describe()));
                redraw(term, app)?;
            }
        }
    };
    app.status_note = None;
    let mut prompt = prompt;
    if let Some(plan) = prompt.take_review() {
        let (file, dir) = prompt
            .import_paths()
            .map(|(f, d)| (f.to_owned(), d.to_owned()))
            .unwrap_or_default();
        let view = crate::mode::backup_import::ImportView::new(plan, &file, &dir);
        app.input.clear();
        app.backup_import = Some(BackupImport {
            view,
            prompt: Some(prompt),
        });
        return redraw(term, app);
    }
    match reply {
        Reply::Ask(mut lines) => {
            lines.push(prompt.prompt());
            app.backup_prompt = Some(prompt);
            command_lines(term, lines)
        }
        Reply::Done { lines, .. } => command_lines(term, lines),
    }
}

/// The backup import review overlay plus the prompt that holds the
/// password needed to seal the rollback snapshot.
pub(super) struct BackupImport {
    pub(super) view: crate::mode::backup_import::ImportView,
    /// Taken (and dropped, with its password) when the plan is applied.
    pub(super) prompt: Option<crate::backup::cli::Prompt>,
}

/// Act on a decision from the import review: cancel/close print a short
/// record to scrollback; apply runs on a blocking thread with its phases
/// shown in the overlay. Nothing is reloaded or activated.
pub(super) async fn backup_import_event(
    term: &mut Term,
    app: &mut App,
    ev: crate::mode::backup_import::ImportEvent,
) -> Result<()> {
    use crate::mode::backup_import::ImportEvent;
    match ev {
        ImportEvent::None => redraw(term, app),
        ImportEvent::Cancel | ImportEvent::Close => {
            let Some(b) = app.backup_import.take() else {
                return Ok(());
            };
            app.status_note = None;
            let lines = b.view.transcript();
            redraw(term, app)?;
            command_lines(term, lines)
        }
        ImportEvent::Apply => {
            let Some(b) = app.backup_import.as_mut() else {
                return Ok(());
            };
            let Some(mut prompt) = b.prompt.take() else {
                return Ok(());
            };
            let Some(plan) = b.view.begin_apply() else {
                b.prompt = Some(prompt);
                return Ok(());
            };
            redraw(term, app)?;
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let mut task = tokio::task::spawn_blocking(move || {
                let result = prompt.apply_reviewed(plan, &mut |phase| {
                    let _ = tx.send(phase);
                });
                (prompt, result)
            });
            let (_prompt, result) = loop {
                tokio::select! {
                    done = &mut task => break done?,
                    Some(phase) = rx.recv() => {
                        if let Some(b) = app.backup_import.as_mut() { b.view.set_phase(phase.describe()); }
                        redraw(term, app)?;
                    }
                }
            };
            if let Some(b) = app.backup_import.as_mut() {
                b.view.finish(result);
            }
            redraw(term, app)
        }
    }
}

pub(super) struct AccountForm {
    pub(super) editor: crate::wizard::AccountEditor,
    pub(super) focus: usize,
    pub(super) editing: bool,
    pub(super) confirm: bool,
    pub(super) error: Option<String>,
}

impl AccountForm {
    pub(super) fn masked(&self) -> bool {
        true
    }
    pub(super) fn draw(&self, buf: &mut Buffer, area: Rect, input: &str) {
        use ratatui::widgets::{Paragraph, Widget};
        let hints = "↑/↓ or Tab: select  Enter: edit/apply  Ctrl+S: save  Esc: cancel";
        let Some(body) =
            crate::mode::overlay::frame(buf, area, "Account edit", &self.editor.title(), hints)
        else {
            return;
        };
        let mut rows: Vec<Line<'static>> = self
            .editor
            .form_rows()
            .into_iter()
            .enumerate()
            .map(|(i, row)| {
                Line::from(format!(
                    " {} {}",
                    if i == self.focus { ">" } else { " " },
                    row
                ))
            })
            .collect();
        rows.push(Line::from(""));
        if self.confirm {
            rows.push(Line::from(
                " Save changes without testing? y: save  n: return",
            ));
        } else if self.editing {
            rows.push(Line::from(format!(" {}", self.editor.prompt())));
            rows.push(Line::from(if input.is_empty() {
                " > ".to_string()
            } else {
                " > ••••".to_string()
            }));
        } else {
            rows.push(Line::from(
                " Select a field to change; Ctrl+S reviews save.",
            ));
        }
        if let Some(error) = &self.error {
            rows.push(Line::from(format!(" account: {error}")));
        }
        Paragraph::new(rows).render(body, buf);
    }
}

pub(super) fn account_editor_input(term: &mut Term, app: &mut App, input: &str) -> Result<()> {
    use crate::wizard::{AccountEditReply, ACCOUNT_EDIT_SAVED};
    let Some(form) = app.account_editor.as_mut() else {
        return Ok(());
    };
    let result = form.editor.answer(input);
    match result {
        Ok(AccountEditReply::Ask) => {
            form.error = None;
            if !form.editor.form_credential_pending() {
                form.editing = false;
            }
        }
        Err(e) => {
            form.error = Some(e);
            if form.confirm {
                form.confirm = false;
                form.editing = false;
            }
        }
        Ok(reply) => {
            let message = match reply {
                AccountEditReply::Cancel => "Account edit cancelled; nothing saved.",
                AccountEditReply::Saved(false) => "Account unchanged.",
                AccountEditReply::Saved(true) => ACCOUNT_EDIT_SAVED,
                AccountEditReply::Ask => unreachable!(),
            };
            if message == ACCOUNT_EDIT_SAVED {
                app.model_probe = None;
            }
            app.account_editor = None;
            app.status_note = None;
            command_lines(term, [message.into()])?;
        }
    }
    Ok(())
}

pub(super) fn account_status_lines(
    accounts: &[crate::account_ui::AccountStatus],
    width: usize,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    if accounts.is_empty() {
        let mut block = StatusBlock::new("Accounts", width, 11);
        block.row(
            2,
            "No accounts configured. Use /account add [id].",
            STATUS_DIM,
        );
        return block.lines;
    }
    for account in accounts {
        if !out.is_empty() {
            out.push(Line::from(""));
        }
        let mut block = StatusBlock::new("Account", width, 11);
        block.field(
            "ID",
            if account.active {
                format!("{} (active)", account.id)
            } else {
                account.id.clone()
            },
        );
        block.field("Endpoint", &account.endpoint);
        block.field("Protocol", &account.protocol);
        block.field("Vendor", account.vendor);
        block.field("Credentials", account.credentials);
        block.field("Models", &account.models);
        block.muted("Discovery", &account.discovery);
        if account.discovery_failed {
            block.row(2, "Last discovery attempt failed.", STATUS_DIM);
        }
        if account.health.is_empty() {
            block.muted("Health", "no active cooldown");
        }
        for health in &account.health {
            block.field_styled("Health", health, Style::new().fg(Color::Yellow));
        }
        out.extend(block.lines);
    }
    out.push(Line::from(Span::styled(
        "  Discovery is an offline snapshot; health is from recent real requests.",
        STATUS_DIM,
    )));
    out.push(Line::from(Span::styled(
        "  /account add [id] · edit <id> · remove <id> · test <id>",
        STATUS_DIM,
    )));
    out
}

pub(super) async fn handle_account_command(
    term: &mut Term,
    app: &mut App,
    arg: &str,
) -> Result<bool> {
    use crate::{account::AccountStore, account_ui, discovery, wizard};
    let Some(home) = crate::paths::nanopi_home() else {
        return command_lines(term, ["account: cannot resolve ~/.nanopi".into()]).map(|_| false);
    };
    let words: Vec<_> = arg.split_whitespace().collect();
    if let ["edit", id] = words.as_slice() {
        match wizard::AccountEditor::open(&home, id) {
            Ok(editor) => {
                app.account_editor = Some(AccountForm {
                    editor,
                    focus: 0,
                    editing: false,
                    confirm: false,
                    error: None,
                });
            }
            Err(e) => command_lines(term, [format!("account: {e}")])?,
        }
        return Ok(false);
    }
    if let ["add"] | ["add", _] = words.as_slice() {
        let id = words.get(1).copied();
        let (flow, reply) = match wizard::start_account_flow(&home, id) {
            Ok(started) => started,
            Err(e) => return command_lines(term, [format!("account: {e}")]).map(|_| false),
        };
        app.profile_wizard = Some(ProfileWizard {
            name: id.unwrap_or_default().into(),
            flow,
            target: wizard::WizardTarget::in_dir(&home),
            account_home: Some(home),
            prompt: String::new(),
        });
        return profile_wizard_drive(term, app, reply).await.map(|_| false);
    }
    if words.is_empty() {
        match crate::mode::account_panel::AccountPanel::open(&home) {
            Ok(panel) => app.account_panel = Some(panel),
            Err(e) => command_lines(term, [format!("account: {e}")])?,
        }
        return Ok(false);
    }
    if matches!(words.as_slice(), ["list"] | ["show", _]) {
        let id = words.get(1).copied();
        match AccountStore::load_in(&home).and_then(|store| {
            account_ui::account_statuses(&home, &store, id, Some(&app.account_id))
        }) {
            Ok(accounts) => {
                print_status(term, account_status_lines(&accounts, status_width(term)))?
            }
            Err(e) => command_lines(term, [format!("account: {e}")])?,
        }
        return Ok(false);
    }
    let result: std::result::Result<Vec<String>, String> = async {
        match words.as_slice() {
            ["import"] | ["import", "--dry-run"] => Ok(account_ui::import_lines(&home, words.len() == 2).0),
            ["remove" | "delete" | "rm", id] => {
                if *id == app.account_id { return Err("switch away from the active account before removing it".into()); }
                AccountStore::remove_in(&home, id)?;
                Ok(vec![format!("account `{id}` removed (credentials and profile references retained)")])
            }
            ["test", id] => {
                let store = AccountStore::load_in(&home)?;
                let list = discovery::refresh_accounts(&home, &store, Some(id), true).await?.remove(0);
                Ok(vec![account_ui::test_line(&list)])
            }
            _ => Err("usage: /account [list | show <id> | add [id] | edit <id> | remove <id> (alias: delete, rm) | test <id> | import [--dry-run]]".into()),
        }
    }.await;
    let changed = result.is_ok()
        && matches!(
            words.as_slice(),
            ["remove" | "delete" | "rm", _] | ["import"]
        );
    command_lines(
        term,
        result.unwrap_or_else(|e| vec![format!("account: {e}")]),
    )?;
    Ok(changed)
}
