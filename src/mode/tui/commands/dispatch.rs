use crate::mode::theme::SECTION;
use crate::mode::tui::*;

/// `/agents transfer`: the user's side of `agent_transfer`.
pub(in crate::mode::tui) fn transfer_agent(
    query: &str,
    model: Option<&str>,
    cwd: &std::path::Path,
) -> (String, Color) {
    let Some(reg) = crate::agent_registry::global() else {
        return ("no agent registry in this session".into(), Color::Yellow);
    };
    let rows = agent_detail::collect_rows(&reg.snapshot(), std::time::Instant::now());
    let id = match agent_detail::resolve_agent(query, &rows) {
        Ok(id) => id,
        Err(e) => return (e, Color::Yellow),
    };
    use crate::tool::agent::{transfer_agent, TransferReason};
    match transfer_agent(&reg, &id, TransferReason::Other, model, None, cwd) {
        Ok(t) => (
            format!(
                "⇄ {id}: moving from {} to {}; it keeps its context",
                t.from, t.to
            ),
            Color::Cyan,
        ),
        Err(e) => (e, Color::Yellow),
    }
}

/// `/agents continue`: resolve the agent among this run's, then deliver
/// the message the way the `send_message` tool does: a running agent
/// gets it in its brief, an ended one is continued with its context. The
/// lines to print say which happened (or why nothing did).
pub(in crate::mode::tui) fn continue_agent(
    query: &str,
    message: Option<&str>,
    cwd: &std::path::Path,
) -> Vec<(String, Color)> {
    let Some(reg) = crate::agent_registry::global() else {
        return vec![("no agent registry in this session".into(), Color::Yellow)];
    };
    let rows = agent_detail::collect_rows(&reg.snapshot(), std::time::Instant::now());
    let id = match agent_detail::resolve_agent(query, &rows) {
        Ok(id) => id,
        Err(e) => return vec![(e, Color::Yellow)],
    };
    let row = rows.iter().find(|r| r.id == id);
    let who = match row.and_then(|r| r.codename.clone()) {
        Some(name) => format!("{name} ({id})"),
        None => id.clone(),
    };
    let message = message.unwrap_or(CONTINUE_DEFAULT);
    let out = crate::tool::agent_ctl::deliver_message(&reg, &id, message, cwd);
    if out.is_error {
        return vec![(
            format!("cannot continue {who}: {}", out.content),
            Color::Yellow,
        )];
    }
    let delivered = serde_json::from_str::<serde_json::Value>(&out.content)
        .ok()
        .and_then(|v| v["delivered"].as_str().map(str::to_string));
    let mut lines = vec![match delivered.as_deref() {
        Some("amended") => (
            format!("✎ {who} is still running: your message was added to its brief"),
            Color::Cyan,
        ),
        _ => (
            format!("↻ {who} continues where it stopped, with its earlier context"),
            Color::Cyan,
        ),
    }];
    lines.push((
        format!(
            "  {}",
            agents_strip::truncate_to_width(&agents_strip::sanitize(message), 200)
        ),
        Color::DarkGray,
    ));
    if let Some(note) = serde_json::from_str::<serde_json::Value>(&out.content)
        .ok()
        .and_then(|v| v["note"].as_str().map(str::to_string))
    {
        lines.push((format!("  {note}"), Color::Yellow));
    }
    lines
}

/// `/agents merge|resolve <query>` (M5). Merge runs git and the verify
/// command off the UI thread; its outcome is added to the conversation
/// like an agent report, so the orchestrator learns it too. Resolve
/// dispatches a conflict-fix agent (never started automatically).
pub(in crate::mode::tui) fn merge_or_resolve_agent(query: &str, resolve: bool) -> (String, Color) {
    let Some(reg) = crate::agent_registry::global() else {
        return ("no agent registry in this session".into(), Color::Yellow);
    };
    let rows = agent_detail::collect_rows(&reg.snapshot(), std::time::Instant::now());
    let id = match agent_detail::resolve_agent(query, &rows) {
        Ok(id) => id,
        Err(e) => return (e, Color::Yellow),
    };
    if resolve {
        return match crate::tool::agent::resolve_agent_conflict(&reg, &id) {
            Ok(msg) => (format!("⚒ {msg}"), Color::Cyan),
            Err(e) => (format!("cannot resolve {id}: {e}"), Color::Yellow),
        };
    }
    if let Err(e) = crate::tool::agent::check_mergeable(&reg, &id) {
        return (format!("cannot merge {id}: {e}"), Color::Yellow);
    }
    let reg2 = reg.clone();
    let id2 = id.clone();
    tokio::task::spawn_blocking(move || {
        let line = crate::tool::agent::merge_agent_now(&reg2, &id2)
            .unwrap_or_else(|e| format!("cannot merge: {e}"));
        reg2.push_entry(format!("[agent {id2} worktree, /agents merge] {line}"));
    });
    (
        format!("⇢ merging {id}'s worktree (verify first, if configured); the outcome follows"),
        Color::Cyan,
    )
}

/// How many agents of this run are still going (queued or running).
pub(in crate::mode::tui) fn live_agents(
    reg: Option<&crate::agent_registry::AgentRegistry>,
) -> usize {
    reg.map_or(0, |r| {
        r.snapshot()
            .iter()
            .filter(|e| !e.state.is_terminal())
            .count()
    })
}

/// Plural-aware "N agent(s)".
pub(in crate::mode::tui) fn agents_phrase(n: usize) -> String {
    format!("{n} agent{}", if n == 1 { "" } else { "s" })
}

/// Esc / Ctrl-C during a turn: cancel the orchestrator's turn token and
/// nothing else. The registry is taken by shared reference and only read
/// (to tell the user what is still running): dispatched agents are
/// stopped by `/agents stop`, by the orchestrator's `stop_agent`, or by
/// quitting, never by interrupting the turn.
pub(in crate::mode::tui) fn cancel_turn(
    app: &mut App,
    cancel: Option<&CancellationToken>,
    reg: Option<&crate::agent_registry::AgentRegistry>,
) {
    // Esc / Ctrl+C: the thinking ticker dies at once, not when the
    // turn's event channel finally closes.
    end_thinking(app);
    let Some(ct) = cancel else { return };
    crate::diagnostics::emit(
        crate::diagnostics::Metric::CancelRequested,
        crate::diagnostics::Label::None,
        crate::diagnostics::Numbers {
            items: Some(1),
            ..Default::default()
        },
    );
    if app
        .pending_chat
        .as_ref()
        .is_some_and(|chat| chat.gate.withdraw())
    {
        app.chat_withdrawn = true;
        ct.cancel();
        recover_pending_chat(app);
        app.status_note = Some("withdrawing…".into());
        return;
    }
    if app.chat_withdrawn {
        return;
    }
    ct.cancel();
    app.turn_was_cancelled = true;
    app.status_note = Some(match live_agents(reg) {
        0 => "cancelling…".to_string(),
        n => format!(
            "turn cancelled; {} still running — /agents stop to stop them",
            agents_phrase(n)
        ),
    });
}

/// A new draft or an active form owns the editor. Keep the original
/// verbatim in a separate recovery stack until the editor is empty.
pub(in crate::mode::tui) fn recover_pending_chat(app: &mut App) {
    let Some(chat) = app.pending_chat.take() else {
        return;
    };
    if app.input.is_empty()
        && !dock_overlay_open(app)
        && app.capture == CaptureMode::None
        && app.capture_key_for.is_none()
        && app.profile_wizard.is_none()
        && app.account_editor.is_none()
        && app.profile_editor.is_none()
        && app.account_panel.is_none()
        && app.profile_picker.is_none()
        && app.backup_prompt.is_none()
        && app.backup_import.is_none()
        && app.base_confirm.is_none()
        && app.ask_user.is_none()
        && app.sudo_pending.is_none()
    {
        app.input.restore_draft(&chat.draft);
        sync_palette(app);
    } else {
        app.recovered_chats.push_back(chat.draft);
    }
}

pub(in crate::mode::tui) const BASE_USAGE: &str = "Usage: /base | /base migrate <directory>";

pub(in crate::mode::tui) fn parse_base_args(arg: &str) -> KeyAction {
    if arg.contains(['\n', '\r']) {
        return KeyAction::BaseUsage;
    }
    let arg = arg.trim();
    if arg.is_empty() {
        return KeyAction::ShowBase;
    }
    let Some(("migrate", rest)) = arg.split_once(char::is_whitespace) else {
        return KeyAction::BaseUsage;
    };
    let rest = rest.trim();
    // The whole tail is one path, not a list of shell words. An outer
    // matching quote pair is optional; no shell escapes are interpreted.
    let path = if rest.starts_with(['"', '\'']) {
        let quote = rest.chars().next().unwrap();
        let Some(path) = rest[1..].strip_suffix(quote) else {
            return KeyAction::BaseUsage;
        };
        path
    } else {
        rest
    };
    if path.is_empty() || path.chars().any(char::is_control) {
        KeyAction::BaseUsage
    } else {
        KeyAction::RequestBaseMove(path.to_owned())
    }
}

pub(in crate::mode::tui) fn base_move_busy(app: &App, turn_active: bool) -> bool {
    turn_active
        || app.status == Status::Streaming
        || compacting(app)
        || app.summarize_task.is_some()
        || app.command_task.is_some()
        || app.dream_task.is_some()
        || app.goal_eval.is_some()
        || app.background_pending
        || live_agents(crate::agent_registry::global().as_deref()) > 0
}

pub(in crate::mode::tui) const ORCHESTRATOR_USAGE: &str = "Usage: /orchestrator [on | off]";

pub(in crate::mode::tui) const PROFILE_USAGE: &str =
    "Usage: /profile [use [name] | show | list | create <name> [--copy] | edit [name] | copy_as_new <source> <new> | rename <old> <new> | delete <name> [--yes]] (aliases: mv, rm)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::mode::tui) enum ModelChoice {
    Named(crate::account::ModelRef),
    Current(String),
    Raw(String),
}

/// State of a `/profile create` wizard running inside the TUI.
pub(in crate::mode::tui) struct ProfileWizard {
    pub(in crate::mode::tui) name: String,
    pub(in crate::mode::tui) flow: crate::wizard::Flow,
    pub(in crate::mode::tui) target: crate::wizard::WizardTarget,
    pub(in crate::mode::tui) account_home: Option<PathBuf>,
    /// The question currently shown in the status line.
    pub(in crate::mode::tui) prompt: String,
}

pub(in crate::mode::tui) struct ProfileDeleteConfirm {
    pub(in crate::mode::tui) name: String,
    pub(in crate::mode::tui) menu: MenuState<ProfileDeleteChoice>,
}

#[derive(Clone, Copy)]
pub(in crate::mode::tui) enum ProfileDeleteChoice {
    Cancel,
    Delete,
}

/// A parsed `/profile` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::mode::tui) enum ProfileCmd {
    /// Bare `/profile` or `/profile list`.
    List,
    /// `/profile use [name]`: switch now; no name opens the picker.
    Use(Option<String>),
    /// `/profile show`: the active profile and its effective routing.
    Show,
    /// `/profile create <name>`: run the setup wizard for a new profile.
    /// With `--copy`, copy the active profile's config instead.
    Create {
        name: String,
        copy: bool,
    },
    CopyAsNew {
        source: String,
        name: String,
    },
    /// `/profile rename <old> <new>` (alias `mv`).
    Rename {
        old: String,
        new: String,
    },
    Edit(Option<String>),
    Delete {
        name: String,
        confirmed: bool,
    },
}

pub(in crate::mode::tui) fn parse_profile_args(arg: &str) -> Result<ProfileCmd, String> {
    let words: Vec<&str> = arg.split_whitespace().collect();
    let named = |name: &str| -> Result<String, String> {
        crate::profile::validate_name(name)?;
        Ok(name.to_string())
    };
    match words.as_slice() {
        [] | ["list"] | ["ls"] => Ok(ProfileCmd::List),
        ["create", name] | ["new", name] => {
            named(name).map(|name| ProfileCmd::Create { name, copy: false })
        }
        ["create", name, "--copy"] | ["new", name, "--copy"] => {
            named(name).map(|name| ProfileCmd::Create { name, copy: true })
        }
        ["copy_as_new", source, name] => Ok(ProfileCmd::CopyAsNew {
            source: named(source)?,
            name: named(name)?,
        }),
        ["rename" | "mv", old, new] => Ok(ProfileCmd::Rename {
            old: named(old)?,
            new: named(new)?,
        }),
        ["use"] => Ok(ProfileCmd::Use(None)),
        ["use", name] => named(name).map(|n| ProfileCmd::Use(Some(n))),
        ["show"] => Ok(ProfileCmd::Show),
        ["edit"] => Ok(ProfileCmd::Edit(None)),
        ["edit", name] => named(name).map(|n| ProfileCmd::Edit(Some(n))),
        ["delete" | "rm", name] | ["delete" | "rm", name, "--yes"] => {
            named(name).map(|name| ProfileCmd::Delete {
                name,
                confirmed: words.len() == 3,
            })
        }
        _ => Err(PROFILE_USAGE.to_string()),
    }
}

/// `/orchestrator` only reports or toggles delegation: `None` = bare
/// (show the current mode), `Some(on)` = set it. Profile selection and
/// routing details live under `/profile use|show`.
pub(in crate::mode::tui) fn parse_orchestrator_args(arg: &str) -> Result<Option<bool>, String> {
    match arg.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => Ok(None),
        ["on"] => Ok(Some(true)),
        ["off"] => Ok(Some(false)),
        ["use", ..] => {
            Err("/orchestrator use was removed; switch profiles with /profile use [name].".into())
        }
        ["show", ..] => {
            Err("/orchestrator show was removed; see routing with /profile show.".into())
        }
        _ => Err(ORCHESTRATOR_USAGE.into()),
    }
}

/// `/mcp` as styled transcript lines. The wording lives in
/// `mcp::report` (pure and tested); this only picks colours, matching
/// `/tools`: green heading, cyan names, dim detail.
pub(in crate::mode::tui) fn mcp_report_lines(
    mcp: &crate::mcp::manager::McpManager,
    orchestrator: bool,
    width: usize,
) -> Vec<Line<'static>> {
    use crate::mcp::manager::ServerState;
    use crate::mcp::report::{self, Line as R};
    let rows = mcp.status();
    let path = crate::paths::global_mcp_path();
    let input = report::Input {
        rows: &rows,
        config_notes: mcp.config_notes(),
        disabled: mcp.disabled_reason(),
        config_path: path.as_deref(),
        orchestrator,
        width,
    };
    let dim = Style::default().fg(Color::DarkGray);
    let state_colour = |s: ServerState| match s {
        ServerState::Connected => Color::Green,
        ServerState::Connecting => Color::Yellow,
        ServerState::Failed => Color::Red,
        ServerState::Skipped => Color::Yellow,
    };
    report::report(&input)
        .into_iter()
        .map(|line| match line {
            R::Heading(t) => Line::from(vec![Span::styled(
                t,
                Style::default().fg(SECTION).add_modifier(Modifier::BOLD),
            )]),
            R::Note(t) => Line::from(vec![Span::styled(t, dim)]),
            R::Warn(t) => Line::from(vec![Span::styled(t, Style::default().fg(Color::Yellow))]),
            R::Row {
                name,
                state,
                summary,
            } => Line::from(vec![
                Span::styled(format!("  {name} "), Style::default().fg(Color::Cyan)),
                Span::styled(
                    format!("[{}]", state.label()),
                    Style::default().fg(state_colour(state)),
                ),
                Span::styled(format!(" {summary}"), Style::default().fg(Color::Gray)),
            ]),
            R::Detail(t) => Line::from(vec![Span::styled(
                format!("      {t}"),
                dim.add_modifier(Modifier::DIM),
            )]),
            R::Reason { state, text } => Line::from(vec![Span::styled(
                format!("      {text}"),
                Style::default().fg(match state {
                    ServerState::Connected => Color::Yellow,
                    s => state_colour(s),
                }),
            )]),
            R::Blank => Line::from(""),
        })
        .collect()
}

pub(in crate::mode::tui) fn dispatch_slash(cmd: SlashCmd, arg: String) -> KeyAction {
    match cmd {
        SlashCmd::Compact => KeyAction::Compact,
        SlashCmd::Quit => KeyAction::RequestQuit,
        SlashCmd::Base => parse_base_args(&arg),
        SlashCmd::Model if arg.trim().is_empty() => KeyAction::OpenModelPicker,
        SlashCmd::Model => {
            let words: Vec<&str> = arg.split_whitespace().collect();
            match words.as_slice() {
                ["refresh"] => KeyAction::RefreshModels(None),
                ["refresh", id] => KeyAction::RefreshModels(Some((*id).to_owned())),
                _ => KeyAction::SwapModel(ModelChoice::Raw(arg.trim().to_owned())),
            }
        }
        SlashCmd::Account => KeyAction::Account(arg),
        SlashCmd::Stats => KeyAction::Stats(arg),
        SlashCmd::Backup => KeyAction::Backup(arg),
        SlashCmd::NewSession => KeyAction::NewSession,
        SlashCmd::Resume => KeyAction::OpenResumePicker,
        SlashCmd::Fork => KeyAction::OpenForkPicker,
        SlashCmd::Hotkeys => KeyAction::ShowHotkeys,
        SlashCmd::ImageTest => KeyAction::ShowTestImage,
        SlashCmd::Image => KeyAction::ShowImage(arg),
        SlashCmd::ListSkills => KeyAction::ShowSkills,
        SlashCmd::ListTools => KeyAction::ShowTools(arg.trim().to_string()),
        SlashCmd::Mcp => KeyAction::ShowMcp,
        SlashCmd::WorkerUsage => KeyAction::ShowWorkerUsage,
        // PI's /name: bare shows current, `/name X` sets it. See
        // packages/coding-agent/src/modes/interactive/interactive-
        // mode.ts:5699-5721.
        SlashCmd::Name => {
            if arg.is_empty() {
                KeyAction::ShowCurrentName
            } else {
                KeyAction::ApplyName(arg)
            }
        }
        SlashCmd::Sessions => match parse_sessions_args(&arg) {
            Ok(SessionsCmd::List) => KeyAction::ListSessions,
            Ok(SessionsCmd::Clean(mode)) => KeyAction::CleanSessions(mode),
            Err(msg) => KeyAction::SessionsUsage(msg),
        },
        SlashCmd::Jobs => match parse_jobs_args(&arg) {
            Ok(cmd) => KeyAction::Jobs(cmd),
            Err(msg) => KeyAction::JobsUsage(msg),
        },
        SlashCmd::Watch => match parse_watch_args(&arg) {
            Ok(cmd) => KeyAction::Watch(cmd),
            Err(msg) => KeyAction::WatchUsage(msg),
        },
        SlashCmd::Agents => match parse_agents_args(&arg) {
            Ok(AgentsCmd::Clean(mode)) => KeyAction::CleanAgents(mode),
            Ok(AgentsCmd::Stop(target)) => KeyAction::StopAgents(target),
            Ok(AgentsCmd::List) => KeyAction::ListAgents,
            Ok(AgentsCmd::Pick) => KeyAction::OpenAgentsPicker,
            Ok(AgentsCmd::Panel(id)) => KeyAction::OpenAgentPanel(id),
            Ok(AgentsCmd::Continue { query, message }) => {
                KeyAction::ContinueAgent { query, message }
            }
            Ok(AgentsCmd::Transfer { query, model }) => KeyAction::TransferAgent { query, model },
            Ok(AgentsCmd::Merge(q)) => KeyAction::MergeAgent(q),
            Ok(AgentsCmd::Resolve(q)) => KeyAction::ResolveAgent(q),
            Ok(AgentsCmd::ClosePanel) => KeyAction::CloseAgentPanel,
            Ok(AgentsCmd::CloseLegacy) => KeyAction::CloseAgentPanelLegacy,
            Err(msg) => KeyAction::AgentsUsage(msg),
        },
        SlashCmd::Copy => KeyAction::CopyLastReply,
        // PI's /export (interactive-mode.ts:5501-5544):
        //   * bare `/export` → HTML file in cwd, auto-named
        //   * `/export <path.html>` → HTML at that path
        //   * `/export <path.jsonl>` → JSONL at that path
        //   * `/export <path>` no extension → HTML at path.html
        SlashCmd::Export => KeyAction::ApplyExport(arg),
        // /import always inline; PI errors on bare /import.
        SlashCmd::Import => KeyAction::ApplyImport(arg),
        // /skill:<name>: hand back a StartTurn with the full raw
        // string so run_turn's expander does the heavy lifting.
        // Matches PI's approach — the palette entry is UX; expansion
        // is done in one place (agent-session.ts:1301).
        SlashCmd::Skill(name) => {
            let full = if arg.is_empty() {
                format!("/skill:{name}")
            } else {
                format!("/skill:{name} {arg}")
            };
            KeyAction::StartTurn(full)
        }
        SlashCmd::Reload => KeyAction::Reload,
        SlashCmd::Settings => KeyAction::ShowSettings,
        SlashCmd::Keybindings => KeyAction::ShowKeybindings,
        // `arg` is already the trimmed remainder after the first space,
        // computed by the caller. Reusing it rather than reimplementing
        // PI's split keeps plugin commands consistent with `/name`,
        // `/export` and `/import`; a plugin command that treated
        // whitespace differently would be the odd one out.
        SlashCmd::Plugin(name) => KeyAction::RunPluginCommand { name, args: arg },
        SlashCmd::Orchestrator => match parse_orchestrator_args(&arg) {
            Ok(Some(v)) => KeyAction::SetOrchestrator(v),
            Ok(None) => KeyAction::ShowOrchestrator,
            Err(msg) => KeyAction::OrchestratorUsage(msg),
        },
        SlashCmd::Profile => match parse_profile_args(&arg) {
            Ok(cmd) => KeyAction::Profile(cmd),
            Err(msg) => KeyAction::ProfileUsage(msg),
        },
        SlashCmd::Goal => match crate::goal::parse_args(&arg) {
            Ok(cmd) => KeyAction::Goal(cmd),
            Err(msg) => KeyAction::GoalLoopUsage(format!("{msg}\n{}", crate::goal::USAGE)),
        },
        SlashCmd::Background => KeyAction::Background(arg),
        SlashCmd::Memory => KeyAction::Memory(arg),
        SlashCmd::Dream => KeyAction::Dream(arg),
        SlashCmd::Effort => match parse_effort_args(&arg) {
            Ok(cmd) => KeyAction::Effort(cmd),
            Err(msg) => KeyAction::GoalLoopUsage(msg),
        },
        SlashCmd::Personality => match parse_personality_args(&arg) {
            Ok(cmd) => KeyAction::Personality(cmd),
            Err(msg) => KeyAction::GoalLoopUsage(msg),
        },
        SlashCmd::Loop => match crate::loops::parse_args(&arg) {
            Ok(cmd) => KeyAction::Loop(cmd),
            Err(msg) => KeyAction::GoalLoopUsage(format!("{msg}\n{}", crate::loops::USAGE)),
        },
    }
}

/// ORC-01/02: lightweight in-place swap between the Agent's standing
/// tool registry/prompt and the orchestrator-restricted set. Mutates
/// ONLY `agent.registry`, `agent.context.tools`, and the system prompt
/// base (via `set_system_base`) — it never touches `AgentRegistry`
/// (running background agents are unaffected, T-06-04/D-01).
///
/// `on = true`: if `app.saved_registry` is empty, stash the Agent's
/// CURRENT registry there first (so toggling on twice in a row does
/// not stash the orchestrator registry as "the original" — idempotent
/// per the plan's behavior list), then swap in
/// `ToolRegistry::orchestrator()`.
///
/// `on = false`: restore `app.saved_registry` if present (preserving
/// any plugin tools that were registered before the swap), else leave
/// the registry untouched (nothing to restore).
///
/// Either way, `context.tools` is refreshed from the resulting registry
/// (T-06-04: registry and context.tools must never drift) and the
/// system prompt base is recomposed via `compose_system_prompt_mode`
/// with the matching `orchestrator` flag, through the same
/// `set_system_base` → `refresh_system_prompt` path `build_fresh` /
/// `hydrate_resumed` use, so the prompt composition matches exactly.
pub(in crate::mode::tui) fn apply_orchestrator_mode(app: &mut App, agent: &mut Agent, on: bool) {
    if on {
        if app.saved_registry.is_none() {
            app.saved_registry = Some(agent.registry.clone());
        }
        agent.registry = interactive_orchestrator_registry(app);
    } else if let Some(saved) = app.saved_registry.take() {
        agent.registry = saved;
    } else {
        // `on = false` with no `saved_registry` to restore means orchestrator
        // mode was never actually turned on for THIS agent (either it was
        // genuinely already off, or a prior "on" toggle was lost mid-turn —
        // see `try_apply_orchestrator_toggle`/CR-02). Either way this is a
        // silent no-op otherwise: nothing in the registry/prompt changes and
        // there is no error, no log line. Surface it so the CR-02 symptom
        // (if it ever recurs) is visible rather than swallowed.
        crate::note!(
            "nanopi: /orchestrator off requested with no saved registry to restore \
             (mode was already off for this agent)"
        );
    }
    agent.context.tools = agent.registry.all_specs();
    let prompt = orchestrator_aware_base_prompt(agent, on);
    agent.set_system_base(prompt);
}

/// The TUI orchestrator's registry: the closed
/// [`ToolRegistry::orchestrator`] list plus `ask_user`, which only an
/// interactive main agent can have (someone is there to answer), and
/// without `job_wait` ([`ToolRegistry::make_jobs_interactive`]).
pub(in crate::mode::tui) fn interactive_orchestrator_registry(app: &App) -> ToolRegistry {
    let mut r = crate::tool::ToolRegistry::orchestrator();
    r.add_ask_user(app.ask_user_tool.clone());
    r.make_jobs_interactive();
    r
}

/// Whether the turn about to start is driven by unattended automation:
/// a live (not paused) `/goal`, a `/loop` iteration, or a watch
/// notice. A paused goal
/// waits for the user, and a plain chat turn between loop iterations
/// has the user at the keyboard, so both keep `ask_user`.
///
/// Milestone-2 hook: a preflight interview (interactive, read-only
/// preparation and goal acceptance/evidence agreement before `/goal`
/// starts; a lighter one for `/loop`) belongs BEFORE automation flips
/// this to true — i.e. in `handle_goal_cmd`/`handle_loop_cmd` before
/// the kickoff `StartTurn`, while `ask_user` is still available.
pub(in crate::mode::tui) fn unattended_automation_turn(app: &App) -> bool {
    app.goal.as_ref().is_some_and(|g| g.paused.is_none())
        || (app.loop_turn && app.loop_state.is_some())
        || app.watch_turn
}

/// Show or hide `ask_user` in the model's tool schemas for one turn.
/// The registry keeps the tool (so `/orchestrator` save/restore and
/// the system prompt stay as they are); only `context.tools`, what the
/// request declares, changes. Nothing happens without `ask_user`
/// registered, so non-orchestrator and print-mode agents are untouched.
pub(in crate::mode::tui) fn set_ask_user_schema_visible(agent: &mut Agent, visible: bool) {
    const NAME: &str = "ask_user";
    let Some(tool) = agent.registry.get(NAME) else {
        return;
    };
    let present = agent.context.tools.iter().any(|t| t.name == NAME);
    if visible && !present {
        agent.context.tools.push(tool.spec());
    } else if !visible && present {
        agent.context.tools.retain(|t| t.name != NAME);
    }
}

/// The system prompt base for `agent` as its registry stands, in the
/// given mode — **the one place the TUI recomposes it**, so the MCP
/// catalogue is applied by construction wherever that happens.
///
/// Every path that changes the orchestrator mode or the registry ends
/// here: startup, `/orchestrator`, `/new`, `/resume`, `/import` and
/// `/fork` (each rebuilds the Agent and then calls
/// `apply_orchestrator_mode`) and `/reload` (which recomposes in place).
/// They used to carry their own copies of this call, and `/reload`'s once
/// drifted from the others; the catalogue would have drifted the same
/// way. Read at call time, not cached: it is whatever the channel serves
/// now.
pub(in crate::mode::tui) fn orchestrator_aware_base_prompt(
    agent: &Agent,
    orchestrator: bool,
) -> String {
    let tool_names = agent.registry.names();
    let mut prompt = crate::agent::build::compose_system_prompt_mode(
        &agent.cwd,
        &tool_names,
        &agent.skills,
        agent.no_context_files,
        &agent.prompt_overrides,
        orchestrator,
        &crate::mcp::catalogue::available(),
    );
    if orchestrator && tool_names.iter().any(|n| n == "agent") {
        if let Some(routing) = crate::tool::agent::worker_routing() {
            prompt.push_str(&crate::agent::system_prompt::worker_roster(&routing));
        } else if let Some(parent) =
            crate::tool::agent::installed_launch_spec().and_then(|s| s.parent)
        {
            // Workers inherit this model: its `/account` ceiling applies.
            let best = crate::paths::nanopi_home().map_or(
                crate::worker_routing::DEFAULT_MAX_DIFFICULTY,
                |home| {
                    crate::worker_routing::account_ceiling_in(
                        &home,
                        &parent.account_id,
                        &parent.model,
                    )
                },
            );
            prompt.push_str("\n\n");
            prompt.push_str(&crate::agent::system_prompt::highest_difficulty_line(Some(
                best,
            )));
        }
        if let Some(home) = crate::paths::nanopi_home() {
            let tags = crate::stats::outcome::known_tags_in(
                &home,
                crate::agent::system_prompt::KNOWN_TAGS_IN_PROMPT,
            );
            let line = crate::agent::system_prompt::known_tags_line(&tags);
            if !line.is_empty() && !prompt.ends_with('\n') {
                prompt.push_str("\n\n");
            }
            prompt.push_str(&line);
        }
    }
    prompt
}

/// Outcome of attempting to flip `app.orchestrator`, pulled out as a pure
/// decision function so the CR-02 fix (refuse-when-busy) has a test seam
/// that does not require a `Term`/`agent_slot` (see the identical note on
/// `handle_reload`'s lack of one).
#[derive(Debug, PartialEq, Eq)]
pub(in crate::mode::tui) enum OrchestratorToggleOutcome {
    /// The value changed and was applied to a present Agent.
    Applied,
    /// `new_val` already equalled `app.orchestrator` — nothing to do.
    Unchanged,
    /// A turn is in flight (the Agent is out of `agent_slot`): the toggle
    /// is refused and `app.orchestrator` is left untouched.
    RefusedBusy,
}

/// The Agent is moved OUT of `agent_slot` for the duration of a turn (see
/// the identical note in `handle_reload`), so a toggle attempted mid-turn
/// would previously find the slot empty, silently skip applying the
/// change, yet still flip `app.orchestrator` and report success — leaving
/// the status line lying about the real registry/prompt (T-06-06) with
/// nothing left to reconcile it once the turn ends. Refuse instead:
/// `app.orchestrator` is left untouched when the slot is empty.
pub(in crate::mode::tui) fn try_apply_orchestrator_toggle(
    app: &mut App,
    agent: Option<&mut Agent>,
    new_val: bool,
) -> OrchestratorToggleOutcome {
    if new_val == app.orchestrator {
        return OrchestratorToggleOutcome::Unchanged;
    }
    match agent {
        Some(a) => {
            app.orchestrator = new_val;
            apply_orchestrator_mode(app, a, new_val);
            OrchestratorToggleOutcome::Applied
        }
        None => OrchestratorToggleOutcome::RefusedBusy,
    }
}

/// Output of `/stats …` for a session in `cwd` (the current repo is the
/// directory name of its repo root, as the baseline records it).
pub(in crate::mode::tui) fn stats_command_lines(arg: &str, cwd: &std::path::Path) -> Vec<String> {
    use crate::stats::tool_durations::{parse_stats_args, StatsCmd};
    // Typed by the user here, so it may change the rubric.
    if let StatsCmd::ChangeDifficulty(change) = parse_stats_args(arg) {
        return crate::stats::db_path()
            .ok_or_else(|| "cannot resolve NANOPI_HOME".to_string())
            .and_then(|path| crate::stats::rubric::change_lines(&path, &change))
            .unwrap_or_else(|e| vec![format!("stats: {e}")]);
    }
    crate::stats::command_lines(arg, cwd).0
}

/// Rebuild the orchestrator's prompt, which lists the points, if the active
/// rubric changed since the last turn. Called as a turn starts.
pub(in crate::mode::tui) fn refresh_rubric_prompt(app: &mut App, agent: &mut Agent) {
    let version = crate::agent::difficulty::active_rubric().version;
    if std::mem::replace(&mut app.prompt_rubric, version) != version && app.orchestrator {
        let base = orchestrator_aware_base_prompt(agent, true);
        agent.set_system_base(append_personality_to_base(&base, agent.personality));
    }
}
