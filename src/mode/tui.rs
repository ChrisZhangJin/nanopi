//! PI-style inline TUI (opt-in via `--tui`, default when stdin is TTY).
//!
//! Not alt-screen. Terminal scrollback is preserved. Layout:
//!
//!   [startup one-shot printed to stdout]
//!     nanopi v0.6+  claude-opus-4-7  session abc12345
//!     escape · ctrl+c/d exit · / commands · ! bash
//!
//!   [conversation history — printed to stdout via insert_before]
//!     > user turn 1
//!     assistant reply 1
//!     [tool_call: bash …]
//!     [bash → 97 bytes]
//!     assistant reply 2
//!     …
//!
//!   [docked inline region — 5 rows, always at bottom]
//!     ┌───────────────────────────────────────┐   ← input box top border
//!     │ > user typing here_                   │
//!     └───────────────────────────────────────┘   ← input box bottom border
//!     ~/nanopi (main)                              ← cwd + branch
//!     42% context (auto) · ↑1.2k ↓340 · $0.05    ← metrics
//!
//! Keys:
//!   Enter      submit
//!   Backspace  delete char
//!   Ctrl-C     cancel turn (if streaming) / exit (if idle)
//!   Ctrl-D     exit
//!   /base      show or migrate global data directory
//!   /quit      exit
//!   /compact   force context compaction
//!
//! MVP: single-line input; multi-line + Emacs keys come in v0.7 S2.

use std::io::{self, Stdout, Write as _};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEvent,
    KeyEventKind, KeyModifiers,
};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout, Rect, Size};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Widget};
use ratatui::{Terminal, TerminalOptions, Viewport};
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;

use crate::agent::loop_::{Agent, HooksConfig};
use crate::agent::permission::PermissionGate;
use crate::event::{AgentEvent, SteerMessage};
use crate::mode::agent_detail;
use crate::mode::agents_strip::{self, AgentsView, StripOpts};
use crate::mode::exit_signal::ExitSignals;
use crate::mode::inline_image::{self, Support};
use crate::render::menu::{MenuAction, MenuItem, MenuState};
use crate::render::text_buffer::{Action as TbAction, TextBuffer};
use crate::session::{self, SessionChoice};
use crate::settings;
use crate::tool::ToolRegistry;

/// Slash commands available in the palette.
///
/// `Copy` is deliberately dropped so `Skill(String)` can carry the
/// invocation name — a small refactor from v0.8 to match PI's
/// autocomplete provider (`interactive-mode.ts:649-661`) which
/// includes a `skill:<name>` entry per loaded skill.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SlashCmd {
    Compact,
    Quit,
    Base,
    Model,
    Account,
    /// `/feedback [on | off | recent [n] | models [n | --since DATE] | revise <ref> <verdict> [rationale]]`:
    /// task ratings (`crate::feedback`) and the recording on/off switch.
    Feedback,
    /// `/backup export [options]` | `/backup import <file> [options]`: encrypted backup of
    /// global user data (`crate::backup`). Asks for the password in a
    /// masked modal; never touches the running session.
    Backup,
    /// Start a fresh session in the same cwd.
    NewSession,
    /// Open a picker over recent sessions in this cwd and switch to
    /// the one selected.
    Resume,
    /// Open the fork picker (same as Esc-Esc) — DFS tree render
    /// across the parent chain, selecting any entry forks from
    /// there. PI has a separate `/tree` for tree navigation; we
    /// collapsed both into `/fork` since our picker already shows
    /// the full tree with all entry types.
    Fork,
    /// Dump a keybinding cheat-sheet into scrollback.
    Hotkeys,
    /// Display a fixed inline test image in scrollback.
    ImageTest,
    /// `/image <path>`: display a local image file in scrollback.
    Image,
    WorkerUsage,
    /// `/sessions [list] | /sessions clean [--older-than <N>d] [--all-but-active]`:
    /// list every session file on this machine, or prune them with the
    /// same protections as the startup prune (`crate::session_gc`).
    /// Parsed at dispatch time by `parse_sessions_args`.
    Sessions,
    /// Enter capture mode; next Enter sets the session's `name`.
    Name,
    /// Copy the last assistant message to the OS clipboard via OSC 52.
    Copy,
    /// `/agents clean [--older <days> | --keep <n>]` — D-10/ARC-05:
    /// prune the archive on demand. Payload is the raw argument
    /// string, parsed by `parse_agents_args` at dispatch time.
    Agents,
    /// Enter capture mode; next Enter writes a JSONL copy of the
    /// current session to the typed path.
    Export,
    /// Enter capture mode; next Enter loads a JSONL from the typed
    /// path as a new session and switches to it.
    Import,
    /// Invoke a skill via `/skill:<name>`. Payload is the skill name;
    /// dispatch_slash turns it back into a StartTurn with the
    /// `/skill:<name> <arg>` string so run_turn's expansion path
    /// still handles it.
    Skill(String),
    /// List all loaded skills into scrollback (name · description ·
    /// source · path). Doesn't take an arg. PI does this implicitly
    /// on startup; nanopi adds the on-demand relist.
    ListSkills,
    /// List every tool the model can call, with its source (built-in
    /// or the plugin `.wasm` that supplied it). The registry is the
    /// same one handed to the provider, so this is ground truth —
    /// asking the model to list its own tools is not: it will happily
    /// present plugin tools as built-ins, or invent skills.
    ListTools,
    /// `/mcp`: every server in `mcp.json` with its state (connected,
    /// failed, skipped), endpoint and tools, into scrollback. Read-only
    /// and answered from the manager's cached state — it never issues a
    /// request, so it is safe while a turn streams and with a wedged
    /// server.
    Mcp,
    /// Re-read config.toml + settings.toml + skills without exiting
    /// the session. Mirrors PI's `/reload` — new skills installed
    /// mid-session become visible to the model on the next turn.
    Reload,
    /// v0.9.3: print current interaction settings + path to settings.toml.
    Settings,
    /// v0.9.3: print the keybindings submenu (list of ActionId + spec + toml key).
    Keybindings,
    /// v0.11.0: a command registered by a WASM plugin. Payload is the
    /// command name; the handler is looked up in `App::commands_cache`
    /// at dispatch time rather than carried here, so `SlashCmd` stays
    /// `PartialEq` and cheap for the palette's filter.
    Plugin(String),
    /// `/orchestrator [on | off]`: bare shows the delegation mode,
    /// `on`/`off` set it. Profile selection lives under `/profile use`.
    Orchestrator,
    /// `/profile [use [name] | show | list | create <name> | edit [name] | copy_as_new <source> <new> | rename <old> <new> | delete <name> [--yes]]`:
    /// manage config profiles (see `crate::profile`). Parsed at
    /// dispatch time by `parse_profile_args`.
    Profile,
    /// `/goal [condition | clear]`: keep working until a model judges
    /// the condition met (`crate::goal`).
    Goal,
    /// `/loop [interval] [prompt] | stop | status`: re-run a prompt
    /// while the session is idle (`crate::loops`).
    Loop,
    /// `/background [list]`: hand a goal / loop to a background worker
    /// and quit (`crate::background`), or list the workers.
    Background,
    /// `/memory [show|forget|restore|disclosure]` (`crate::memory`).
    Memory,
    /// `/dream [--since Nd [--yes] | status | log]`: distill daily notes.
    Dream,
    /// `/effort [low|medium|high|xhigh|max|auto]`: the thinking level
    /// (the same one Shift+Tab cycles), shown or set.
    Effort,
    // Not here: /thinking. PI exposes thinking-budget control as a
    // keybinding (Shift+Tab cycle), not a slash command — see
    // packages/coding-agent/src/core/keybindings.ts:73-76.
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsRow { Thinking, HideThinking, AutoCompact, DefaultTrust, Keybindings }

fn settings_row_label(sf: &crate::settings_toml::SettingsFile, row: SettingsRow) -> String {
    match row {
        SettingsRow::Thinking => format!("Effort (thinking)       {}", sf.thinking_level.map(|l| l.to_string()).unwrap_or_else(|| "auto".into())),
        SettingsRow::HideThinking => format!("Hide thinking output    {}", if sf.hide_thinking.unwrap_or(false) { "on" } else { "off" }),
        SettingsRow::AutoCompact => format!("Auto-compact            {}", if sf.auto_compact.unwrap_or(true) { "on" } else { "off" }),
        SettingsRow::DefaultTrust => format!("Default project trust   {}", match sf.default_project_trust.unwrap_or(crate::settings_toml::TrustLevelSer::Ask) {
            crate::settings_toml::TrustLevelSer::Ask => "ask",
            crate::settings_toml::TrustLevelSer::Trusted => "trusted",
            crate::settings_toml::TrustLevelSer::Distrusted => "distrusted",
        }),
        SettingsRow::Keybindings => "Keybindings             >".into(),
    }
}

fn build_settings_menu(sf: &crate::settings_toml::SettingsFile) -> MenuState<SettingsRow> {
    let rows = [SettingsRow::Thinking, SettingsRow::HideThinking, SettingsRow::AutoCompact, SettingsRow::DefaultTrust, SettingsRow::Keybindings];
    MenuState::new(rows.iter().map(|r| MenuItem::new(settings_row_label(sf, *r), "Enter/Space to change", *r)).collect())
}

fn build_keybindings_menu(bindings: &crate::keys::KeyBindings) -> MenuState<crate::keys::ActionId> {
    let items: Vec<_> = crate::keys::ActionId::all().iter().map(|a| {
        let spec = bindings.get(*a).map(|s| s.to_string()).unwrap_or_else(|| "(unbound)".into());
        MenuItem::new(format!("{:<32} {}", a.label(), spec), "Enter to rebind, Esc to cancel", *a)
    }).collect();
    MenuState::new(items)
}

fn cycle_settings_row(app: &mut App, row: SettingsRow) {
    use crate::agent::thinking::ThinkingLevel as L;
    use crate::settings_toml::TrustLevelSer as T;
    match row {
        SettingsRow::Thinking => {
            let next = match app.settings_file.thinking_level {
                None => Some(L::Minimal), Some(L::Minimal) => Some(L::Low),
                Some(L::Low) => Some(L::Medium), Some(L::Medium) => Some(L::High),
                Some(L::High) => Some(L::Xhigh), Some(L::Xhigh) => Some(L::Max),
                Some(L::Max) => None,
            };
            app.settings_file.thinking_level = next;
        }
        SettingsRow::HideThinking => { let c = app.settings_file.hide_thinking.unwrap_or(false); app.settings_file.hide_thinking = Some(!c); }
        SettingsRow::AutoCompact => { let c = app.settings_file.auto_compact.unwrap_or(true); app.settings_file.auto_compact = Some(!c); }
        SettingsRow::DefaultTrust => {
            let c = app.settings_file.default_project_trust.unwrap_or(T::Ask);
            app.settings_file.default_project_trust = Some(match c { T::Ask => T::Trusted, T::Trusted => T::Distrusted, T::Distrusted => T::Ask });
        }
        SettingsRow::Keybindings => {}
    }
    let _ = crate::settings_toml::save(&app.settings_file);
}

fn slash_items() -> Vec<MenuItem<SlashCmd>> {
    vec![
        MenuItem::new("/model", "Switch the orchestrator model (/model refresh [account] re-discovers models)", SlashCmd::Model),
        MenuItem::new("/account", "Manage global provider accounts", SlashCmd::Account),
        MenuItem::new(
            "/feedback",
            "Task ratings: on | off | recent [n] | models [n|--since DATE] | revise <id|agent-id> <verdict> [rationale]",
            SlashCmd::Feedback,
        ),
        MenuItem::new(
            "/backup",
            "Encrypted backup of profiles, accounts, skills, MCP, memory, sessions: export [--include-sessions] | import <file>",
            SlashCmd::Backup,
        ),
        MenuItem::new(
            "/new",
            "Start a fresh session in this cwd",
            SlashCmd::NewSession,
        ),
        MenuItem::new(
            "/resume",
            "Open a picker over past sessions",
            SlashCmd::Resume,
        ),
        MenuItem::new("/fork", "Fork the session at a past turn", SlashCmd::Fork),
        MenuItem::new(
            "/sessions",
            "Session files on this machine: list (size, age, protected) | clean [--older-than <N>d] [--all-but-active]",
            SlashCmd::Sessions,
        ),
        MenuItem::new("/usage", "Show main and worker token usage and budget remaining", SlashCmd::WorkerUsage),
        MenuItem::new("/name", "Set the current session's name", SlashCmd::Name),
        MenuItem::new("/copy", "Copy last assistant reply", SlashCmd::Copy),
        MenuItem::new(
            "/export",
            "Export current session to JSONL",
            SlashCmd::Export,
        ),
        MenuItem::new("/import", "Import a session from JSONL", SlashCmd::Import),
        MenuItem::new(
            "/agents",
            "Agents: pick one to watch live (Enter) | <id> | list | close | continue <id|name> [message] | stop <id|name|all> | clean [--older <days> | --keep <n>]",
            SlashCmd::Agents,
        ),
        MenuItem::new("/compact", "Force context compaction", SlashCmd::Compact),
        MenuItem::new(
            "/image",
            "Show a local image (PNG, JPEG, GIF) here: /image <path> — not sent to the model",
            SlashCmd::Image,
        ),
        MenuItem::new("/image-test", "Show the nanopi logo (checks inline images work here)", SlashCmd::ImageTest),
        MenuItem::new("/hotkeys", "Show all keyboard shortcuts", SlashCmd::Hotkeys),
        MenuItem::new("/skills", "List all loaded skills", SlashCmd::ListSkills),
        MenuItem::new(
            "/tools",
            "List all callable tools + their source",
            SlashCmd::ListTools,
        ),
        MenuItem::new(
            "/mcp",
            "Show MCP servers: state, endpoint, tools",
            SlashCmd::Mcp,
        ),
        MenuItem::new(
            "/reload",
            "Reload skills, config, settings",
            SlashCmd::Reload,
        ),
        MenuItem::new(
            "/settings",
            "Show interaction settings + settings.toml path",
            SlashCmd::Settings,
        ),
        MenuItem::new(
            "/keybindings",
            "List keybindings + how to override",
            SlashCmd::Keybindings,
        ),
        MenuItem::new(
            "/orchestrator",
            "Show or toggle orchestrator mode: /orchestrator [on | off]",
            SlashCmd::Orchestrator,
        ),
        MenuItem::new(
            "/profile",
            "Profiles: use [name] | show | list | create <name> | edit [name] | copy_as_new <source> <new> | rename <old> <new> | delete <name> --yes",
            SlashCmd::Profile,
        ),
        MenuItem::new(
            "/goal",
            "Keep working until a condition holds: /goal <condition> | /goal (status) | /goal clear",
            SlashCmd::Goal,
        ),
        MenuItem::new(
            "/loop",
            "Re-run a prompt: /loop [5m] [prompt] (no interval = self-paced) | /loop stop",
            SlashCmd::Loop,
        ),
        MenuItem::new(
            "/effort",
            "Thinking effort: /effort low | medium | high | xhigh | max | auto (bare: show what the model receives)",
            SlashCmd::Effort,
        ),
        MenuItem::new(
            "/memory",
            "Memory: index + recent | show <id> | forget <id> | restore <id> | disclosure [general|full]",
            SlashCmd::Memory,
        ),
        MenuItem::new(
            "/dream",
            "Distill daily notes into memory | --since 7d [--yes] | status | log | schedule",
            SlashCmd::Dream,
        ),
        MenuItem::new(
            "/background",
            "Keep the goal / loop working in the background and quit (nanopi --foreground brings it back) | list",
            SlashCmd::Background,
        ),
        MenuItem::new("/base", "Show global data directory | migrate <directory>", SlashCmd::Base),
        MenuItem::new("/quit", "Exit the session", SlashCmd::Quit),
        MenuItem::new("/exit", "Exit the session", SlashCmd::Quit),
    ]
}

/// Palette items for the currently-loaded skills. Called every time
/// the palette opens so a mid-session `/new` or `/resume` picks up
/// its target session's skill list.
fn skill_menu_items(skills: &[crate::resources::Skill]) -> Vec<MenuItem<SlashCmd>> {
    skills
        .iter()
        .map(|s| {
            MenuItem::new(
                format!("/skill:{}", s.name),
                palette_desc(&s.description),
                SlashCmd::Skill(s.name.clone()),
            )
        })
        .collect()
}

/// Every row the palette can offer right now: built-ins, then skills,
/// then plugin commands.
///
/// The ONE place the command vocabulary is assembled. `sync_palette`
/// builds the menu from it and `submit_or_chat` asks it what exists —
/// so "unknown" means unknown to the palette after plugins have
/// registered, not unknown to a second hand-maintained list. A second
/// list is exactly the bug that once routed fourteen commands to the
/// model when the line had a leading space.
fn palette_items(app: &App) -> Vec<MenuItem<SlashCmd>> {
    // Built-ins first, then skills, then plugin commands: a built-in
    // always sorts above a plugin row, so even if the reserved-name
    // guard ever failed the built-in stays reachable.
    let mut items = slash_items();
    items.extend(skill_menu_items(&app.skills_cache));
    items.extend(command_menu_items(&app.commands_cache));
    items
}

/// The same vocabulary as bare names (no leading `/`), for the
/// unknown-command check.
fn known_command_names(app: &App) -> Vec<String> {
    palette_items(app)
        .into_iter()
        .map(|i| i.label.trim_start_matches('/').to_string())
        .collect()
}

/// Truncate a description so a long one doesn't blow out the palette
/// row. Matches PI's autocomplete label rules
/// (interactive-mode.ts prefixAutocompleteDescription).
fn palette_desc(desc: &str) -> String {
    const MAX: usize = 80;
    if desc.chars().count() <= MAX {
        return desc.to_string();
    }
    let mut out: String = desc.chars().take(MAX).collect();
    out.push('…');
    out
}

/// One palette row per plugin command. The `[plugin]` suffix costs a
/// little width but earns it: the collision rules refuse rather than
/// rename, so when something is missing or misbehaving the user needs
/// to know which plugin to look at.
fn command_menu_items(cmds: &[crate::command::PluginCommand]) -> Vec<MenuItem<SlashCmd>> {
    cmds.iter()
        .map(|c| {
            MenuItem::new(
                format!("/{}", c.spec.name),
                palette_desc(&format!("{} [{}]", c.spec.description, c.plugin_name)),
                SlashCmd::Plugin(c.spec.name.clone()),
            )
        })
        .collect()
}

/// `/tools`'s "who's watching me" section (§5.1 / §9 of
/// `docs/v0.12-events.md`): the callable-tools list only answers "what
/// can the model call", not "what is observing every turn" — a plugin
/// with no exported tools but a `list-events` subscription would
/// otherwise be invisible from `/tools`. Returns an empty `Vec` when
/// nothing is subscribed, so the section is omitted entirely rather than
/// growing a permanently-empty heading.
fn subscriptions_section(subs: &[(String, Vec<String>)]) -> Vec<Line<'static>> {
    if subs.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![Line::from(vec![Span::styled(
        format!("Watching events ({} plugins)", subs.len()),
        Style::default()
            .fg(Color::Indexed(108))
            .add_modifier(Modifier::BOLD),
    )])];
    for (plugin, events) in subs {
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {plugin:<20} "),
                Style::default().fg(Color::Cyan),
            ),
            Span::styled(events.join(", "), Style::default().fg(Color::DarkGray)),
        ]));
    }
    lines
}

/// `/tools`'s "what can each plugin do to me" section. The callable
/// tool list answers "what can the model call" and
/// [`subscriptions_section`] answers "what is watching me"; neither
/// answers "what was this plugin granted" — and `allow_tools` makes
/// that the difference between a plugin that formats text and one that
/// can run `bash`.
///
/// Empty slice → empty `Vec`, so the section is omitted rather than
/// growing a permanently-empty heading in every non-`wasm` build. Same
/// rule as [`subscriptions_section`]. Note this is NOT the same as a
/// plugin with no grants: that plugin still gets a row, reading `no
/// grants`, because "installed, powerless" and "not installed" must
/// not look identical.
fn grants_section(grants: &[crate::plugin_grants::PluginGrants]) -> Vec<Line<'static>> {
    if grants.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![Line::from(vec![Span::styled(
        format!("Plugin grants ({} plugins)", grants.len()),
        Style::default()
            .fg(Color::Indexed(108))
            .add_modifier(Modifier::BOLD),
    )])];
    for g in grants {
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {:<20} ", g.plugin_name),
                Style::default().fg(Color::Cyan),
            ),
            Span::styled(g.summary(), Style::default().fg(Color::DarkGray)),
        ]));
    }
    lines
}

/// Upper bound on everything after the terminal is restored: the MCP
/// servers' own 5 s `SHUTDOWN_BUDGET` plus room for a session-end hook.
/// Past it the exit happens anyway (see `run_tui_mode`).
const SHUTDOWN_BUDGET: std::time::Duration = std::time::Duration::from_secs(7);

const FOOTER_ROWS: u16 = 2;
const DOCK_HEIGHT: u16 = 4 + 1 + 3 + FOOTER_ROWS; // palette + status + input + footer

/// Max input content lines shown at once when no overlay menu is open and
/// the agents strip (Phase 5, `src/mode/agents_strip.rs`) is empty. The
/// input box grows with the buffer up to this, then scrolls to keep the
/// cursor visible (Claude Code's bounded-viewport model, sized to our
/// fixed inline dock — see `draw_dock`). 5 = DOCK_HEIGHT − status(1) −
/// borders(2) − footer(2), i.e. it reclaims the otherwise-blank palette
/// rows when no dropdown is up. When the strip is non-empty, `draw_dock`
/// subtracts the strip's row count from this budget (never below 1) —
/// ratatui 0.29's `Viewport::Inline` cannot grow `DOCK_HEIGHT` per frame
/// (see 05-03-PLAN.md rendering_decision), so the strip takes its rows
/// from this budget rather than the fixed dock height.
const MAX_INPUT_LINES: usize = 5;

/// Rows a dropdown overlay needs before the agents strip is allowed to
/// take one for itself. At the standard `DOCK_HEIGHT` the overlay gets
/// exactly 4 (`10 - status(1) - input(3) - footer(2)`), which is under
/// this bar — so while a menu is open the strip hides entirely rather
/// than shrinking the menu. The strip is ambient status; the menu is
/// what the user is actively looking at.
const OVERLAY_MIN_ROWS: u16 = 5;

/// Outcome of [`startup_orchestrator_decision`].
#[derive(Debug, PartialEq, Eq)]
struct OrchestratorDecision {
    /// Whether orchestrator mode is applied to the initial agent.
    on: bool,
    /// A line to print when the two inputs conflict, so neither choice
    /// is made silently.
    note: Option<&'static str>,
}

/// Decide whether a starting TUI session runs as an orchestrator, from
/// the `[experimental]` config and any `--tools` allowlist.
///
/// Split out of `run_tui_mode` so it can be tested: inline, it sat in
/// the middle of a 200-line async startup path that no test reaches,
/// which meant the commit's headline behaviour — "the interactive main
/// agent is an orchestrator by default" — could be deleted outright
/// with the whole suite still green.
///
/// An explicit `--tools` allowlist suppresses the DEFAULT, because
/// [`ToolRegistry::orchestrator`] is a closed list that never consults
/// the allowlist: applying it would both discard the restriction the
/// user asked for and WIDEN the set, handing the model an `agent` tool
/// whose children run the full standard registry. A restriction flag
/// must never end up granting more. An explicit `orchestrator = true`
/// still wins — the user named both, so honour the more specific
/// request and say so rather than silently picking one.
pub fn startup_orchestrator_enabled(experimental: &crate::config::ExperimentalConfig, tools_allow: &[String]) -> bool {
    startup_orchestrator_decision(experimental, tools_allow).on
}

fn startup_orchestrator_decision(
    experimental: &crate::config::ExperimentalConfig,
    tools_allow: &[String],
) -> OrchestratorDecision {
    let wanted = experimental.orchestrator_enabled();
    if tools_allow.is_empty() {
        return OrchestratorDecision { on: wanted, note: None };
    }
    if wanted && experimental.orchestrator_is_explicit() {
        return OrchestratorDecision {
            on: true,
            note: Some(
                "note: --tools is ignored in orchestrator mode (its tool set is fixed); \
                 use `/orchestrator off` for an allowlisted single agent",
            ),
        };
    }
    OrchestratorDecision { on: false, note: None }
}

/// The non-orchestrator tool registry for a TUI session, honouring an
/// explicit `--tools` allowlist.
///
/// The TUI is always the top-level interactive process, so with no
/// allowlist it gets the main-process-only control tools
/// (CTL-02/03/04/06) on top of the standard set. Every site that
/// rebuilds the registry mid-session — `/new`, `/resume`, `/import`,
/// `/fork` — must go through here (via [`rebuild_registry`]): calling
/// `standard_with_allowlist(&[])` directly returns the bare standard
/// set, which silently drops `list_agents`/`stop_agent`/`send_message`
/// for the rest of the session.
///
/// **MCP tools are registered here, for the same reason.** A fresh
/// registry has none, so a rebuild that skipped this step would make
/// every MCP tool vanish at `/new` with nothing to say why. The
/// connections are the manager's and are made once; this only copies
/// the already-built tools in. It must stay a step of *this* function
/// rather than something the callers remember, and it runs before the
/// registry reaches `apply_orchestrator_mode`, which saves the registry
/// it is handed: tools registered earlier come back on
/// `/orchestrator off`, tools registered into the live registry later
/// would leak into the orchestrator's closed four-tool list.
fn tui_registry(
    tools_allow: &[String],
    mcp: Option<&crate::mcp::manager::McpManager>,
) -> Result<ToolRegistry, String> {
    let mut registry = if tools_allow.is_empty() {
        ToolRegistry::standard_with_control()
    } else {
        ToolRegistry::standard_with_allowlist(tools_allow)?
    };
    // An allowlist excludes MCP outright (see `manager::skip_reason`,
    // which already declines to connect). Checked here as well because
    // `standard_with_allowlist` builds a registry with no plugin
    // allowlist set, so `register_external` would accept everything:
    // an allowlist must only ever narrow, and this is the line that
    // keeps a manager reaching this point from widening it.
    //
    // Refusals (a name already taken) are dropped: the manager makes
    // MCP names collide-free among themselves, and `mcp__`-prefixed
    // names do not occur among built-ins, so the only possible clash is
    // a plugin tool, which reports it from its side.
    if let (true, Some(mcp)) = (tools_allow.is_empty(), mcp) {
        mcp.register_into(&mut registry);
    }
    Ok(registry)
}

/// The registry for a mid-session rebuild. The one thing the
/// rebuild sites call, so that none of them can forget MCP.
fn rebuild_registry(app: &App) -> ToolRegistry {
    tui_registry(&app.tools_allow, Some(&app.mcp))
        .unwrap_or_else(|_| crate::tool::ToolRegistry::standard_with_control())
}

// ─────────────────────────────────────────────────────────────────────
// Entry
// ─────────────────────────────────────────────────────────────────────

pub async fn run_tui_mode(
    base_move: &mut Option<crate::base::Move>,
    mut discovery_refresh: Option<tokio::task::JoinHandle<()>>,
    temporary_profile_endpoint: bool,
    account_id: String,
    // `None` = no explicit `api_kind`; the vendor picks the transport.
    api_kind: Option<crate::provider::ApiKind>,
    // `config.provider` — explicit vendor id overriding the
    // base_url/model sniff.
    cfg_provider: Option<String>,
    base_url: &str,
    model: &str,
    api_key: &str,
    cwd: PathBuf,
    no_hooks: bool,
    approve: Option<bool>,
    continue_session: bool,
    session_id: Option<String>,
    fork_id: Option<String>,
    // `--session-id`: use this exact session, creating it if missing.
    exact_session_id: Option<String>,
    skill_load: crate::agent::build::SkillLoadPolicy,
    no_context_files: bool,
    prompt_overrides: crate::agent::prompt_override::PromptOverrides,
    // `config.inline_think_tags` — escape hatch for the inline
    // `<think>` splitter (on by default). `None` leaves it on.
    inline_think_tags: Option<bool>,
    // `--tools` allowlist. Empty = all built-in tools load.
    tools_allow: Vec<String>,
) -> Result<i32> {
    // Hidden serial review worker (the launch spec is installed by main).
    crate::review_pipeline::start(crate::review_pipeline::Ctx::default());
    let permission = PermissionGate::from_cli(no_hooks, approve);

    let choice = session::resolve_session(
        &cwd,
        continue_session,
        session_id.as_deref(),
        fork_id.as_deref(),
        exact_session_id.as_deref(),
    )
    .map_err(|e| anyhow::anyhow!("resolve session: {e}"))?;
    let (session_path, header) = match &choice {
        SessionChoice::Resume(p) => {
            let (h, _e) = session::read_session(p)
                .map_err(|e| anyhow::anyhow!("read resumed session: {e}"))?;
            (p.clone(), h)
        }
        SessionChoice::New => session::new_session(&cwd, model, base_url)
            .map_err(|e| anyhow::anyhow!("create session: {e}"))?,
        SessionChoice::NewWithId(id) => {
            // PI warns here too — a typo'd --session-id silently starting
            // a fresh conversation instead of resuming is worth a line on
            // stderr (main.ts:390-399).
            eprintln!(
                "nanopi: no session found with id '{id}' for this directory; \
                 creating a new one with that id"
            );
            session::new_session_with_id(&cwd, model, base_url, Some(id))
                .map_err(|e| anyhow::anyhow!("create session: {e}"))?
        }
    };
    let _ = session::set_active_session(&cwd, &session_path);

    // Session retention, best-effort, now that this run's session file
    // is known. Runs before the terminal enters raw mode, so a debug
    // line from it lands on a normal stderr. Never fails startup.
    {
        let cfg = crate::config::load_config(&cwd).unwrap_or_default().session_config();
        let current = session_path.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::session_gc::startup_prune(cfg, Some(&current))
        })
        .await;
    }

    let provider = crate::provider::build(
        api_kind,
        base_url,
        api_key,
        model,
        Some(crate::vendor::pick_vendor(
            cfg_provider.as_deref(),
            Some(base_url),
            model,
        )),
        inline_think_tags,
    );
    let provider = crate::provider::latency::wrap(provider, crate::paths::nanopi_home(), &account_id, model);
    // TUI is always the top-level, interactive process (never a spawned
    // child): wire up CTL-02/03/04/06's main-process-only control tools
    // (only meaningful with the unrestricted default set).
    //
    // Validated before anything is spawned: a typo'd `--tools` must fail
    // without first paying for every MCP server's startup.
    let mut registry = tui_registry(&tools_allow, None).map_err(|e| anyhow::anyhow!("{e}"))?;


    // Connect every `mcp.json` server and register their tools into the
    // standard registry. Before the Agent is built, so the tools are in
    // the prompt and the `tools` array from the first turn, and before
    // orchestrator mode can save the registry (see `tui_registry`).
    // Servers are stopped after the terminal is restored, below.
    let mcp = crate::mcp::manager::McpManager::start_for_session(
        crate::mcp::manager::SessionKind::Tui,
        &tools_allow,
    )
    .await;
    mcp.register_into(&mut registry);
    // Any exit before the graceful `shutdown` at the bottom — the `?`s
    // between here and `run_app`, a panic that unwinds — still kills the
    // servers' process groups. See `McpManager::kill_now`.
    let _mcp_kill_guard = mcp.kill_on_drop();
    // The socket child agents reach those servers through (`mcp::ipc`).
    // Held for the whole session so a drop on any exit path removes the
    // socket; the explicit stop is below, ahead of the servers'.
    #[cfg(unix)]
    let _mcp_ipc = crate::mcp::ipc::start_for_session(&mcp);

    // v0.11.0: `tool_exec_mode` + `[[extensions]]` come from
    // config.toml, which isn't in this function's parameter list.
    // Re-read it here; a parse failure already surfaced through
    // load_settings, so fall back to defaults rather than re-report.
    let cfg_for_build = crate::config::load_config(&cwd).unwrap_or_default();
    // See the matching comment in `mode/print.rs`: a settings error is
    // always a user-config mistake, and the old `HooksConfig::default()`
    // fallback silently disarmed every hook in the file.
    let hooks = settings::load_settings(&cwd).map_err(|e| anyhow::anyhow!("{e}"))?;

    use crate::agent::build::{print_skill_diagnostics, AgentBuildInputs};
    let skill_load_for_rebuilds = skill_load.clone();
    let prompt_overrides_for_rebuilds = prompt_overrides.clone();
    let settings_file = crate::settings_toml::load();
    let agent: Agent = if let SessionChoice::Resume(_) = &choice {
        let mut a = Agent::load_session(&session_path, &cwd)
            .map_err(|e| anyhow::anyhow!("load session: {e}"))?;
        let diags = a.hydrate_resumed(
            provider,
            registry,
            permission,
            hooks,
            model.to_string(),
            base_url.to_string(),
            api_key.to_string(),
            skill_load,
            no_context_files,
            prompt_overrides,
            &cfg_for_build.extensions,
        );
        print_skill_diagnostics(&diags);
        a
    } else {
        let (mut a, diags) = Agent::build_fresh(AgentBuildInputs {
            cwd: cwd.clone(),
            registry,
            provider,
            session_path: session_path.clone(),
            session_id: header.id.clone(),
            permission,
            hooks,
            model: model.to_string(),
            base_url: base_url.to_string(),
            api_key: api_key.to_string(),
            skill_load,
            no_context_files,
            prompt_overrides,
            initial_follow_up: None,
            tool_exec_mode: cfg_for_build.tool_exec_mode(),
            tool_exec_overrides: cfg_for_build.tool_exec_overrides.clone(),
            extensions: cfg_for_build.extensions.clone(),
        });
        print_skill_diagnostics(&diags);
        seed_default_effort(&mut a, settings_file.thinking_level);
        a
    };

    let agent_slot: Arc<Mutex<Option<Agent>>> = Arc::new(Mutex::new(Some(agent)));

    // Session-start hook fires once.
    {
        let g = agent_slot.lock().await;
        if let Some(a) = g.as_ref() {
            a.fire_session_start("startup").await;
        }
    }

    // ── Startup banner (one-shot to stdout, scrolls up like normal
    // output). Printed BEFORE we enter raw mode so println! behaves.
    let loaded_skills = {
        let g = agent_slot.lock().await;
        g.as_ref().map(|a| a.skills.clone()).unwrap_or_default()
    };
    // Decide inline-image support now, before the TUI reads the keyboard
    // (the terminal may be asked its name), and greet with the logo.
    if *inline_image::init_support() == Support::Iterm2 {
        print_startup_logo();
    }
    print_startup_banner(model, &header.id, &loaded_skills);

    // Installed only now: before this point there is nothing to shut
    // down in an orderly way that `_mcp_kill_guard`'s default-disposition
    // death does not already cover, and a SIGTERM that has to wait out a
    // slow startup would look like a hang. After this, SIGTERM/SIGHUP
    // become an exit code out of `run_app` (see `exit_signal`).
    let mut exit_signals = ExitSignals::install();
    let mut terminal = setup_terminal()?;
    // From here on there IS a drain loop, so `host-notify` may queue
    // instead of writing to stderr. Before this point (and in `-p`
    // mode, which never gets here) it writes through `note!`, because a
    // line queued for a drain that never runs is a line the user never
    // sees.
    #[cfg(feature = "wasm")]
    crate::wasm::notify::install_sink();
    // And from here on there is a turn loop, so `host-send-user-message`
    // has somewhere to put a message. No `cfg`: `plugin_send` is
    // non-gated on purpose, and without the feature nothing ever calls
    // `send`. Installed with NO channel yet — that state means "queue
    // it, a turn will pick it up", which is different from "not
    // installed", which is `-p` mode and refuses. `-p` never reaches
    // this line, which is the whole of Q4's implementation.
    crate::plugin_send::install(crate::plugin_send::Sink { steer_tx: None });
    let mut app = App::new(
        header.id.to_string(),
        model.to_string(),
        cwd.clone(),
        api_kind,
        skill_load_for_rebuilds,
        no_context_files,
        prompt_overrides_for_rebuilds,
        cfg_for_build.extensions.clone(),
        tools_allow.clone(),
        // Shared by every session, like a shell history: Up recalls
        // what was typed before, also after a restart or /new. It used
        // to be per session, so a new session always started empty.
        crate::paths::history_path().unwrap_or_else(|| session_path.with_extension("history.txt")),
    );
    // v0.9.3: apply settings.toml (keybindings, hide_thinking, etc.).
    app.bindings = crate::settings_toml::bindings_from(&settings_file);
    app.settings_file = settings_file;
    // v0.9.3: remember vendor pick for footer + future rebuilds. The
    // `config.provider` override has to be stashed on App too — every
    // later pick_vendor() (model swap, /new, /fork) reads it from there,
    // and it used to sit at None forever, silently ignoring the field.
    app.cfg_provider = cfg_provider.clone();
    app.account_id = account_id;
    app.max_replay_entries = cfg_for_build
        .max_replay_entries
        .unwrap_or(DEFAULT_MAX_REPLAY_ENTRIES);
    app.inline_think_tags = inline_think_tags;
    app.mcp = mcp;
    // ORC-02: seed from config.toml's `[experimental] orchestrator`
    // (single source of truth, Pitfall 4) and apply the swap to the
    // initial agent before the first turn if it's on by default.
    //
    let decision = startup_orchestrator_decision(&cfg_for_build.experimental, &tools_allow);
    if let Some(msg) = decision.note {
        crate::note!("{}", msg);
    }
    app.orchestrator = decision.on;
    if app.orchestrator {
        let mut g = agent_slot.lock().await;
        if let Some(a) = g.as_mut() {
            apply_orchestrator_mode(&mut app, a, true);
        }
    }
    let initial_vendor = crate::vendor::pick_vendor(cfg_provider.as_deref(), Some(base_url), model);
    app.set_footer_vendor(initial_vendor, base_url);
    // Prime the skills cache from the just-built agent so the very
    // first `/` palette open includes /skill:<name> entries.
    refresh_status(&mut app, &agent_slot).await;

    // On resume (--continue / --session / --fork), repaint the prior
    // transcript into scrollback so the user sees the conversation they
    // are picking up on — mirrors the in-session `/resume` behavior (and
    // PI). Without this, --continue loaded the history into context but
    // left the screen blank below the banner.
    if let SessionChoice::Resume(_) = &choice {
        let entries = session::read_session(&session_path)
            .map(|(_, e)| e)
            .unwrap_or_default();
        if !entries.is_empty() {
            let short = &header.id.to_string()[..8.min(header.id.to_string().len())];
            let title = match header.name.as_deref() {
                Some(n) => format!("─── Resumed session {short} · {n} ───"),
                None => format!("─── Resumed session {short} ───"),
            };
            insert_line(
                &mut terminal,
                Line::from(vec![Span::styled(
                    title,
                    Style::default()
                        .fg(Color::Indexed(108))
                        .add_modifier(Modifier::BOLD),
                )]),
            )?;
            insert_line(&mut terminal, Line::from(""))?;
            replay_history(&mut terminal, &mut app, &entries)?;
        }
    }

    // `nanopi --foreground`: continue the goal / loop the background
    // worker was running.
    if let Some(st) = crate::background::take_restore() {
        restore_from_background(&mut terminal, &mut app, st)?;
    }

    // Agents dispatched from the TUI run in the background by default so
    // the user can keep talking while they work; reports arrive later.
    if let Some(reg) = crate::agent_registry::global() {
        reg.set_background_default(true);
        // Esc cancels the orchestrator's turn, never the agents: even a
        // foreground dispatch (`background:false`, `parallel`, `chain`)
        // runs detached from the turn and keeps going if it is cancelled.
        reg.set_detach_foreground(true);
    }
    if temporary_profile_endpoint {
        if let Some(home) = crate::paths::nanopi_home() {
            open_profile_setup(&mut terminal, &mut app, &home, crate::profile::current(), false)?;
        }
    }
    let mut result =
        run_app(&mut terminal, &mut app, agent_slot.clone(), &mut exit_signals, &mut discovery_refresh).await;
    // SIGHUP means the terminal is gone, so the next draw usually fails
    // before the signal arm gets a turn and `run_app` returns that error.
    // The signal is the real reason; report it rather than a draw error.
    if result.is_err() {
        if let Some(code) = exit_signals.try_recv() {
            result = Ok(code);
        }
    }
    // Leave the panel's alternate screen (a signal can end the loop with
    // it open) and write what it held back to the real scrollback.
    app.model_probe = None;
    let _ = close_agent_panel(&mut terminal, &mut app);
    // TUI quit: stop every live agent child before anything else.
    if let Some(reg) = crate::agent_registry::global() {
        reg.kill_all();
    }
    let _ = teardown_terminal(&mut terminal);

    // The rest is what can block: an MCP server that ignores stdin EOF,
    // a session-end hook, a dead HTTP server. Bounded as a whole, and cut
    // short by a second signal; either way the exit still happens, with
    // the same code the orderly path would have returned.
    let graceful = async {
        // Channel first: a child must not start a call into a server that
        // is being stopped, and this also cancels the calls already in
        // flight.
        #[cfg(unix)]
        crate::mcp::ipc::shutdown_global();
        // After the terminal is restored, not before: stopping a server
        // that ignores stdin EOF can take a second or two, and doing it
        // under the alt screen makes quitting look hung.
        app.mcp.shutdown().await;

        // Session-end hook.
        let g = agent_slot.lock().await;
        if let Some(a) = g.as_ref() {
            a.fire_session_shutdown("quit").await;
        }
    };
    let cut_short = tokio::select! {
        _ = graceful => None,
        _ = tokio::time::sleep(SHUTDOWN_BUDGET) => {
            Some(*result.as_ref().unwrap_or(&1))
        }
        code = exit_signals.recv() => Some(code),
    };
    if let Some(code) = cut_short {
        // Last resort for what `shutdown` did not finish: SIGKILL the
        // servers' process groups and end HTTP sessions (bounded by
        // `DELETE_TIMEOUT`). Then leave without unwinding the runtime,
        // which would wait on whatever blocked us.
        app.mcp.kill_now();
        #[cfg(unix)]
        crate::mcp::ipc::shutdown_global();
        std::process::exit(code);
    }

    if matches!(result, Ok(0)) {
        *base_move = app.base_move.take();
    }

    // Closing line: the resume hint, and only that.
    //
    // A `✓ session <first 8 chars> saved` line used to sit above it.
    // The abbreviation stops one character short of the first `-`, so
    // `01a06af4-a1e9-…` printed as a bare `01a06af4` — which reads like
    // a whole id rather than a prefix, next to the full one on the line
    // below. And since v7 ids share their leading timestamp bits, two
    // sessions from the same day differ only in those last digits, so
    // the eye is being asked to do exactly the comparison it is worst
    // at. The full id below already says everything the short one did.
    //
    // `app.session_id`, NOT the `header` bound at startup: `/new`,
    // `/resume`, `/fork` and `/import` all switch the live session and
    // update `app.session_id`, but that binding is never reassigned. So
    // ending a run in a session you switched into printed the id of the
    // one you STARTED in — and this line sent you back to a
    // conversation you had abandoned.
    let sid = app.session_id.clone();
    // `let _ =`, not `println!`: after SIGHUP stdout is a dead terminal,
    // and `println!` panics on the write error, turning a clean exit
    // into code 101.
    let _ = writeln!(
        io::stdout(),
        "\n\x1b[2mTo resume:  nanopi --continue    or    nanopi --session {sid}\x1b[0m"
    );

    result
}

/// The logo above the startup banner, in plain terminal mode (the TUI
/// has not started). Rows are reserved first and the cursor is saved
/// below them, so wherever the terminal leaves the cursor after the
/// image, the banner starts on the line under it.
fn print_startup_logo() {
    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let Some((width, height)) =
        inline_image::image_box(cols.min(40), rows, 0, inline_image::dimensions(inline_image::LOGO_PNG))
    else {
        return;
    };
    let Ok(sequence) = inline_image::encode(inline_image::LOGO_PNG, width, height) else {
        return;
    };
    let mut out = io::stdout();
    let _ = write!(
        out,
        "{}\x1b7\x1b[{height}A\x1b[3G{sequence}\x1b8",
        "\n".repeat(usize::from(height))
    );
    let _ = out.flush();
}

fn print_startup_banner(model: &str, session_id: &str, skills: &[crate::resources::Skill]) {
    let sid_short = &session_id[..8.min(session_id.len())];
    // Title line: bold nanopi + dim details.
    println!(
        "\x1b[1mnanopi\x1b[0m \x1b[2mv{} ({})  {}  session {}\x1b[0m",
        env!("CARGO_PKG_VERSION"),
        crate::build_id(),
        model,
        sid_short
    );
    // Loaded resources — mirrors PI's `showLoadedResources` startup
    // section (interactive-mode.ts:1480). Skills grouped by source.
    if !skills.is_empty() {
        print_startup_skills(skills);
    }
    // Hint line, dim.
    println!(
        "\x1b[2mCtrl-C interrupt · Ctrl-D exit · / commands · /skills to relist · Enter submit\x1b[0m"
    );
    println!();
}

/// Print a compact "Skills" section listing all loaded skills grouped
/// by source. Same shape as PI's addLoadedSection for skills.
fn print_startup_skills(skills: &[crate::resources::Skill]) {
    use crate::resources::SkillSource;
    let mut by_source: std::collections::BTreeMap<&str, Vec<&crate::resources::Skill>> =
        std::collections::BTreeMap::new();
    for s in skills {
        let key = match s.source {
            SkillSource::User => "user",
            SkillSource::Project => "project",
            SkillSource::Cli => "cli",
        };
        by_source.entry(key).or_default().push(s);
    }
    let total = skills.len();
    println!(
        "\x1b[2mSkills ({total}): \x1b[0m{}",
        skills
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    // Per-source breakdown, one line each — dim.
    for (src, list) in by_source {
        let names: Vec<String> = list.iter().map(|s| s.name.clone()).collect();
        println!("  \x1b[2m{src}:\x1b[0m {}", names.join(", "));
    }
}

// ─────────────────────────────────────────────────────────────────────
// Terminal setup / teardown  (NO alt-screen — inline mode preserves
// scrollback the way PI does)
// ─────────────────────────────────────────────────────────────────────

type Term = Terminal<DockBackend>;

/// The crossterm backend, plus one answer ratatui would otherwise ask
/// the terminal for. Building an inline viewport asks where the cursor
/// is; while the TUI's `EventStream` reads input, that query cannot be
/// answered in time and the TUI quit with "The cursor position could not
/// be read". When the dock is rebuilt the cursor position is known
/// exactly (it was just put there), so it is handed over instead.
struct DockBackend {
    inner: CrosstermBackend<Stdout>,
    cursor: Option<ratatui::layout::Position>,
    inline_size: Option<Size>,
}

impl DockBackend {
    fn new() -> Self {
        Self { inner: CrosstermBackend::new(io::stdout()), cursor: None, inline_size: None }
    }

    fn at(cursor: ratatui::layout::Position) -> Self {
        Self { cursor: Some(cursor), ..Self::new() }
    }
}

impl io::Write for DockBackend {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        io::Write::flush(&mut self.inner)
    }
}

impl ratatui::backend::Backend for DockBackend {
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
    {
        self.cursor = None;
        self.inner.draw(content)
    }
    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.cursor = None;
        self.inner.append_lines(n)
    }
    fn hide_cursor(&mut self) -> io::Result<()> {
        self.inner.hide_cursor()
    }
    fn show_cursor(&mut self) -> io::Result<()> {
        self.inner.show_cursor()
    }
    fn get_cursor_position(&mut self) -> io::Result<ratatui::layout::Position> {
        match self.cursor.take() {
            Some(p) => Ok(p),
            None => self.inner.get_cursor_position(),
        }
    }
    fn set_cursor_position<P: Into<ratatui::layout::Position>>(&mut self, position: P) -> io::Result<()> {
        self.cursor = None;
        self.inner.set_cursor_position(position)
    }
    fn clear(&mut self) -> io::Result<()> {
        self.inner.clear()
    }
    fn clear_region(&mut self, clear_type: ratatui::backend::ClearType) -> io::Result<()> {
        self.inner.clear_region(clear_type)
    }
    fn size(&self) -> io::Result<ratatui::layout::Size> {
        self.inner.size()
    }
    fn window_size(&mut self) -> io::Result<ratatui::backend::WindowSize> {
        self.inner.window_size()
    }
    fn flush(&mut self) -> io::Result<()> {
        ratatui::backend::Backend::flush(&mut self.inner)
    }
}

fn setup_terminal() -> Result<Term> {
    enable_raw_mode()?;
    // From here until teardown, a bare `\n` on stderr staircases.
    crate::render::raw_tty::set_raw_mode(true);
    let mut stdout = io::stdout();
    crossterm::execute!(stdout, EnableBracketedPaste)?;
    let backend = DockBackend::new();
    let mut terminal = Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Inline(DOCK_HEIGHT),
        },
    )?;
    terminal.backend_mut().inline_size = Some(terminal.size()?);
    Ok(terminal)
}

fn teardown_terminal(term: &mut Term) -> Result<()> {
    // Clear the dock area before restoring so the user's shell prompt
    // lands on a clean line.
    let _ = term.clear();
    disable_raw_mode()?;
    crate::render::raw_tty::set_raw_mode(false);
    // Notices queued after the loop's last tick have no drainer left
    // (T4.7). Raw mode is already off, so these go out as plain `\n`.
    crate::render::raw_tty::flush_pending_to_stderr();
    crossterm::execute!(term.backend_mut(), DisableBracketedPaste)?;
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// App state (dock only — scrollback content is stdout, no buffer)
// ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    Idle,
    Streaming,
}

struct App {
    input: TextBuffer,
    /// When Some, the slash-command palette is open and consumes keys
    /// (except letters, which the TextBuffer still gets for filtering).
    palette: Option<MenuState<SlashCmd>>,
    /// Prefix before the token being completed; None for command-word rows.
    palette_arg_prefix: Option<String>,
    /// Disk-backed argument rows for the open `(command, subcommand)` slot,
    /// so typing filters in memory instead of re-reading accounts/profiles.
    palette_arg_cache: Option<ArgCandidateCache>,
    /// When Some, the model picker is open — takes priority over the
    /// slash palette. Payload is the target model id.
    model_picker: Option<MenuState<ModelChoice>>,
    model_probe: Option<ModelProbe>,
    /// When Some, the fork picker (Esc double-tap) is open. Payload is
    /// `(source_session_path, entry_index_in_that_session)` — used to
    /// call `session::fork_session_at` on Enter. The source path may
    /// point at the current session OR any ancestor along the
    /// `parent_id` chain, so the user can revive tails that were cut
    /// off by earlier forks.
    fork_picker: Option<MenuState<(PathBuf, usize)>>,
    /// When Some, the `/resume` picker over past sessions in this
    /// cwd is open. Payload is the file path of the chosen session.
    resume_picker: Option<MenuState<PathBuf>>,
    /// When Some, the bare `/agents` picker over every agent of this run
    /// (finished ones included) is open. Payload is the agent id. Esc only
    /// closes it; it never reaches the turn or the registry.
    agents_picker: Option<MenuState<String>>,
    /// The agent shown in the read-only live panel (routing state).
    agent_panel_id: Option<String>,
    /// The panel's full-screen terminal and caches while it is open.
    agent_panel: Option<AgentPanel>,
    /// One shared status check for all live agents (`crate::agent_watch`).
    agent_watch: crate::agent_watch::Watch,
    /// The check in flight, with the snapshot it was asked about.
    agent_watch_task: Option<AgentWatchTask>,
    /// The connection the check uses; cached while the agent is in its
    /// slot, since a running turn takes it out.
    agent_watch_conn: Option<(String, String, String)>,
    /// Watch lines waiting for an idle moment to be printed.
    agent_watch_lines: Vec<(String, Color)>,
    /// Deterministic warnings already printed (`agent:warning`), so none repeats.
    agent_watch_warned: std::collections::HashSet<String>,
    /// When the deterministic warning scan last ran (file reads), so a
    /// 120 ms UI tick does at most one snapshot per interval.
    agent_watch_scan_due: Option<std::time::Instant>,
    /// The watched-set of the last "check unavailable" line: the line prints
    /// once per state, not again on every 120 s retry while nothing changed.
    agent_watch_unavailable_seen: Option<Vec<String>>,
    /// Per-agent live timeline readers, filled by the background poll
    /// (`poll_agent_timelines`); the UI tick only copies their last view.
    agent_timelines: std::collections::HashMap<String, AgentTimelineCache>,
    /// Deterministic watchdog dedup state (design §3.1). Memory only.
    agent_watchdog: crate::agent_watch::WatchdogNotifier,
    /// Per-process key for argument fingerprints (design §3.2). Memory only.
    agent_watchdog_key: crate::agent_watch::RunKey,
    /// Resolved `[watchdog]` policy, loaded at startup (`config::WatchdogConfig`).
    watchdog_cfg: crate::config::WatchdogConfig,
    settings_menu: Option<MenuState<SettingsRow>>,
    keybindings_menu: Option<MenuState<crate::keys::ActionId>>,
    capture_key_for: Option<crate::keys::ActionId>,
    /// A sudo command waiting for the user's y/n (`crate::sudo`). While
    /// set, keys go to [`handle_sudo_key`] instead of the input box.
    sudo_pending: Option<crate::sudo::SudoRequest>,
    /// The orchestrator's `ask_user` tool, connected to `ask_user_rx`.
    /// Added to the registry only in orchestrator mode
    /// ([`apply_orchestrator_mode`]).
    ask_user_tool: crate::tool::ask_user::AskUserTool,
    /// Requests from that tool, drained by [`poll_ask_user`].
    ask_user_rx: crate::tool::ask_user::AskUserReceiver,
    /// The open `ask_user` overlay (owns every key while open).
    ask_user: Option<AskUserPrompt>,
    /// `/profile create <name>` in progress: while Some, Enter feeds the
    /// input line to the wizard and Esc / Ctrl-C cancel it.
    profile_wizard: Option<ProfileWizard>,
    account_editor: Option<AccountForm>,
    /// `/backup …` in progress: owns the input line (masked while it
    /// asks for a password) until it finishes or Esc cancels it.
    backup_prompt: Option<crate::backup::cli::Prompt>,
    /// `/backup import` after the bundle was read: the interactive review
    /// overlay (owns every key) and the prompt that applies the plan.
    backup_import: Option<BackupImport>,
    /// `/profile edit|create` overlay (owns every key while open).
    profile_editor: Option<crate::mode::profile_editor::ProfileEditor>,
    profile_picker: Option<Vec<String>>,
    profile_delete: Option<ProfileDeleteConfirm>,
    base_confirm: Option<crate::base::Move>,
    base_move: Option<crate::base::Move>,
    /// `/goal`: the active goal, the last one that resolved, a counter
    /// that tells a stale verdict from a current one, and the running
    /// evaluation.
    goal: Option<crate::goal::Goal>,
    goal_done: Option<crate::goal::Finished>,
    goal_gen: u64,
    goal_eval: Option<tokio::task::JoinHandle<GoalEvalResult>>,
    /// A `/goal` waiting on its preflight alignment interview. Nothing
    /// of the goal runs while this is set; the confirmed agreement is
    /// what finally starts it.
    goal_prep: Option<GoalPrep>,
    /// The first goal turn, ready but waiting for an idle session (a
    /// turn was still running when the agreement was confirmed).
    goal_kickoff: Option<String>,
    /// `/loop`: the running loop, and whether the current turn is one
    /// of its iterations.
    loop_state: Option<crate::loops::LoopState>,
    loop_turn: bool,
    /// The next `StartTurn` was typed by the user (keyboard), so it is
    /// attended even while a goal is live: `ask_user` stays available.
    user_typed_turn: bool,
    /// `schedule_wakeup` is registered on the agent (self-paced loop).
    wakeup_tool_on: bool,
    /// Tool calls the current turn has made, `schedule_wakeup` aside —
    /// the goal's "is it still doing work" signal.
    turn_tool_calls: usize,
    /// `/background` was asked for mid-turn: hand off when it ends.
    background_pending: bool,
    /// `/background now` stopped agents: told to the worker's next goal
    /// turn so it can dispatch them again.
    background_note: Option<String>,
    /// Back from the background with a goal step owed: judge the last
    /// worker turn, or run the turn the worker had decided on.
    goal_restore: Option<GoalRestore>,
    /// A failed interactive turn waiting to be retried automatically.
    turn_retry: Option<TurnRetry>,
    /// Automatic retries already spent on the current user prompt.
    turn_retries: u32,
    /// The next StartTurn is an automatic retry: no echo, no reset.
    retry_turn_starting: bool,
    settings_file: crate::settings_toml::SettingsFile,
    /// After picking a fork target: modal asking whether to summarize
    /// the cut-off branch. Three options match PI's UX:
    /// No summary / Summarize (default prompt) / Summarize with custom
    /// prompt. On Chosen, dispatch RunSummary.
    summary_prompt: Option<MenuState<SummaryChoice>>,
    /// A fork the user picked that is waiting on a summary decision.
    /// Carries the fork target and the cut-off entries so the summary
    /// LLM call doesn't need to re-read the session file.
    pending_fork: Option<PendingFork>,
    /// What the next Enter submit should do — chat turn, or
    /// consumed by a slash-command capture flow (`/name` /
    /// summarize-custom / `/export` / `/import`).
    capture: CaptureMode,
    /// While a branch summary is being generated, hold the join handle
    /// so the main loop can poll for completion via `is_finished`.
    summarize_task: Option<tokio::task::JoinHandle<SummarizeOutcome>>,
    /// Timestamp of the last Esc keypress. Second Esc within 500ms on
    /// an empty editor opens the fork picker (PI's `doubleEscapeAction`
    /// = "fork"; see packages/coding-agent/src/modes/interactive/
    /// interactive-mode.ts:2644).
    last_esc_at: Option<std::time::Instant>,
    status: Status,
    session_id: String,
    model: String,
    should_exit: bool,
    cwd: PathBuf,
    /// Git branch of `cwd` as the dock shows it. `draw_dock` only reads
    /// this; `refresh_git_branch` (on the tick) re-reads `.git/HEAD`.
    git_branch: GitBranchCache,
    /// Which wire protocol to build follow-up Providers with — used
    /// by `/model` swap and fork-agent rebuild so a session that
    /// started on Anthropic stays on Anthropic. `None` = unspecified,
    /// let the vendor decide per base_url (a `/model` swap can change
    /// the answer, so this stays an Option rather than being resolved
    /// once at startup).
    api_kind: Option<crate::provider::ApiKind>,
    /// v0.9.3: keybindings loaded from settings.toml + defaults.
    bindings: crate::keys::KeyBindings,
    /// v0.9.3: cached `config.provider` string used by every
    /// `pick_vendor()` call at Agent build. Populated at startup.
    cfg_provider: Option<String>,
    account_id: String,
    /// `config.max_replay_entries` — how many trailing session entries
    /// `replay_history` repaints into scrollback on resume. Cosmetic
    /// only (full history still loads into context). Defaults to 40.
    max_replay_entries: usize,
    /// `config.inline_think_tags` — escape hatch for the inline
    /// `<think>` splitter (on by default), threaded to every follow-up
    /// `provider::build()` call the same way `cfg_provider` is.
    inline_think_tags: Option<bool>,
    /// Vendor and resolved transport of the live provider, for the footer.
    footer_vendor: Option<Box<dyn crate::vendor::Vendor>>,
    footer_api_kind: crate::provider::ApiKind,
    active_profile: String,
    /// Cumulative main-session usage (budgets, goals, reports).
    usage: crate::event::Usage,
    /// Main usage since the current account/model became active; the
    /// footer's token counts and cache hit come from here only.
    endpoint_usage: crate::event::Usage,
    context_chars: usize,
    turn_count: u32,
    /// Cached thinking level from the current Agent, for the footer.
    /// Synced by `refresh_status` (or immediately after `/effort`).
    thinking: Option<crate::agent::thinking::ThinkingLevel>,
    /// Partial assistant text still being streamed on the "current
    /// line". Flushed to scrollback via insert_before on newline / turn
    /// end.
    stream_buf: String,
    /// Same, for `ThinkingDelta` events (Anthropic reasoning traces).
    /// Rendered dim italic to distinguish from the model's actual reply.
    thinking_buf: String,
    /// Markdown parser state (mostly: are we inside a ``` fenced block?).
    /// Kept across TextDelta lines within a single turn.
    md_state: crate::render::markdown::MdState,
    /// Most recent tool result — content, is_error flag (so the
    /// expanded rows land in the matching green/red zone), and an
    /// `expanded` bool that flips true on Ctrl+O so a second press
    /// doesn't duplicate the dump.
    last_tool_output: Option<LastTool>,
    /// Tool calls whose bars are not yet drawn, keyed by call id and
    /// kept in arrival order. On the matching tool-result marker we
    /// colour a bar green (success) or red (failure) using the
    /// marker's separator (`→` vs `✗`).
    ///
    /// A `Vec`, not an `Option`: with `tool_exec_mode = "parallel"`
    /// (the default) every `ToolCall` in a batch arrives before the
    /// first `ToolResult`, so a single slot meant the last call
    /// overwrote its predecessors — the first card was then labelled
    /// with the wrong tool and the rest rendered with no header line
    /// at all. Order is preserved for the orphan flush, which has no
    /// ids to match against.
    pending_tool_calls: Vec<(String, PendingBar)>,
    /// When Some, a tool is currently executing — show a live BLUE
    /// "$ command  Elapsed X.Xs" strip inside the dock (PI-style
    /// working state, see img/PI_work_status.jpg). Cleared when
    /// ToolResult arrives.
    tool_started_at: Option<std::time::Instant>,
    /// When the assistant is streaming (or awaiting first token), show
    /// a `⣷ thinking (X.Xs)` strip in the dock. `None` = idle.
    turn_started_at: Option<std::time::Instant>,
    /// Optional short status shown to the right of the input box
    /// (e.g. "cancelling…", "compacting…").
    status_note: Option<String>,
    /// Set by CancelTurn (Esc / Ctrl+C during streaming); consumed by
    /// the recv-None wrap-up so the transcript gets an
    /// "[Operation aborted]" marker matching PI's UX.
    turn_was_cancelled: bool,
    /// Skill-load policy remembered from startup so `/new`, `/fork`,
    /// `/resume`, and `/model` can rebuild the Agent with the same
    /// discovery rules the user asked for on the command line.
    skill_load: crate::agent::build::SkillLoadPolicy,
    /// `--no-context-files` policy, remembered from startup so `/new`,
    /// `/fork`, `/resume`, and `/model` rebuild the Agent with the same
    /// AGENTS.md/CLAUDE.md discovery rule.
    no_context_files: bool,
    /// `--system-prompt` / `--append-system-prompt` policy, remembered
    /// from startup so `/new`, `/fork`, `/resume`, and `/model` rebuild
    /// the Agent with the same prompt policy the user asked for on the
    /// command line.
    prompt_overrides: crate::agent::prompt_override::PromptOverrides,
    /// `[[extensions]]` remembered from startup so `/new`, `/fork`,
    /// `/resume`, and `/import` rebuild the Agent with the same plugin
    /// set. Kept here rather than re-read per rebuild so a config edit
    /// mid-session can't swap plugins under a live registry — plugin
    /// reload needs an unregister path that doesn't exist yet.
    extensions: Vec<crate::config::ExtensionConfig>,
    /// `--tools` allowlist, remembered from startup so `/new`, `/fork`,
    /// `/resume`, and `/model` rebuild the Agent with the same
    /// restricted built-in tool set. Empty = no restriction. Already
    /// validated at startup, so rebuilds can't hit an unknown name.
    tools_allow: Vec<String>,
    /// Most recent skill invocation, captured collapsed on scrollback.
    /// Ctrl-O expands it once. `None` outside a skill invocation.
    last_skill_block: Option<CollapsedSkill>,
    /// Snapshot of agent.skills so `sync_palette` can list `/skill:X`
    /// entries without reaching into the agent (which is behind an
    /// async lock). Refreshed by `refresh_status` after every rebuild.
    skills_cache: Vec<crate::resources::Skill>,
    /// Snapshot of agent.plugin_commands, refreshed by `refresh_status`
    /// alongside `skills_cache` and for the same reason. Always empty
    /// in a build without `--features wasm`.
    commands_cache: Vec<crate::command::PluginCommand>,
    /// Snapshot of agent.event_subscribers.subscriptions(), refreshed by
    /// `refresh_status` alongside `commands_cache`. `(plugin_name, sorted
    /// event names)` per plugin, non-gated (`src/subscriber.rs`), so this
    /// field carries no WASM feature gate into `tui.rs`. Always empty in
    /// a build without `--features wasm`.
    subscriptions_cache: Vec<(String, Vec<String>)>,
    /// Pre-rendered grant rows for `/tools`, refreshed in
    /// `refresh_status` beside `subscriptions_cache`. Non-gated
    /// (`src/plugin_grants.rs`); always empty without `--features
    /// wasm`, which is why the section is omitted rather than empty.
    plugin_grants_cache: Vec<crate::plugin_grants::PluginGrants>,
    /// In-flight plugin command, run on the blocking pool.
    ///
    /// Not awaited inline: `handle_action` runs inside the `select!`
    /// key arm, and a guest call there would freeze the ticker, the SSE
    /// stream and key handling for up to the full epoch budget — longer
    /// if a model-driven tool call already holds the plugin's mutex,
    /// since epoch interruption cannot preempt a thread parked in
    /// `lock()`. The main loop's tick polls this the same way it polls
    /// `summarize_task`.
    command_task:
        Option<tokio::task::JoinHandle<(String, Result<crate::command::CommandAction, String>)>>,
    /// In-flight `/dream`, polled on the tick like `command_task`.
    dream_task: Option<tokio::task::JoinHandle<Result<crate::memory::DreamReport, String>>>,
    /// In-flight `/compact`. It runs off the event loop (the agent is
    /// taken out of its slot, like a turn) so the progress panel keeps
    /// animating and the input stays editable.
    compact_task: Option<tokio::task::JoinHandle<CompactOutcome>>,
    /// Messages entered while compaction runs. They are handled only
    /// once it finishes, in order.
    compact_queue: std::collections::VecDeque<String>,
    /// The compaction panel was on screen at the last tick (one more
    /// redraw clears it when it goes).
    compact_shown: bool,
    /// Recent reports waiting for the details shortcut.
    collapsed_reports: std::collections::VecDeque<String>,
    /// Current height of the inline dock (see `wanted_dock_height`).
    dock_h: u16,
    /// Phase 5 agents strip (UI-01): cached, display-only snapshot of
    /// background agents. Refreshed ONLY on the 120ms tick arm (D-07,
    /// UI-04) — never from agent events or key handling — so the dock
    /// never does filesystem IO off the tick.
    agents_view: AgentsView,
    /// Ctrl+G toggle (UI-02). When true, `draw_dock` shows each agent's
    /// latest activity in the in-dock rows instead of its description,
    /// and the toggle also prints the full detail block into scrollback
    /// (ratatui 0.29's inline viewport can't grow per-frame, so the
    /// "~40% of screen" expanded view from D-04 lives in scrollback
    /// instead — see 05-03-PLAN.md rendering_decision).
    agents_strip_expanded: bool,
    /// Real terminal row count (NOT the fixed `DOCK_HEIGHT` inline
    /// viewport), used only for the short-terminal check (D-08:
    /// `strip_height` collapses to its header row below 15 rows).
    /// Defaults to 24; kept current by the main loop each iteration via
    /// `term.size()`.
    term_rows: u16,
    /// ORC-01/02/05: whether orchestrator mode is currently applied to
    /// the live Agent's registry/prompt. Single source of truth — the
    /// status-line segment and the toggle handler both read/write only
    /// this field (T-06-06). Seeded at startup from
    /// `config.experimental.orchestrator`.
    orchestrator: bool,
    /// The Agent's tool registry as it was BEFORE orchestrator mode was
    /// last turned on, so turning it off restores exactly what was
    /// there (including any plugin tools) rather than rebuilding from
    /// scratch. `None` when orchestrator mode is off. Rebuild sites
    /// (`/model`, `/new`, `/resume`, `/fork`) reset this to the freshly
    /// built registry before re-applying the mode, so toggling off
    /// after a rebuild restores the NEW registry, not a stale one.
    saved_registry: Option<crate::tool::ToolRegistry>,
    /// Owns every MCP server connection for the life of the process.
    /// Here, not in the registry: registries are rebuilt and dropped at
    /// `/new` and friends, connections must not be.
    mcp: Arc<crate::mcp::manager::McpManager>,
}

impl App {
    fn set_footer_vendor(&mut self, vendor: Box<dyn crate::vendor::Vendor>, base_url: &str) {
        self.footer_api_kind = crate::provider::effective_kind(self.api_kind, Some(vendor.as_ref()), base_url);
        self.footer_vendor = Some(vendor);
    }

    fn new(
        session_id: String,
        model: String,
        cwd: PathBuf,
        api_kind: Option<crate::provider::ApiKind>,
        skill_load: crate::agent::build::SkillLoadPolicy,
        no_context_files: bool,
        prompt_overrides: crate::agent::prompt_override::PromptOverrides,
        extensions: Vec<crate::config::ExtensionConfig>,
        tools_allow: Vec<String>,
        history_path: PathBuf,
    ) -> Self {
        let (ask_user_tool, ask_user_rx) = crate::tool::ask_user::channel();
        // Read once at startup, not per tick: the watchdog policy is fixed for
        // the session (design §3.1).
        let watchdog_cfg = crate::config::load_config(&cwd).unwrap_or_default().watchdog_config();
        Self {
            input: TextBuffer::with_history(history_path),
            palette: None,
            palette_arg_prefix: None,
            palette_arg_cache: None,
            model_picker: None,
            model_probe: None,
            status: Status::Idle,
            session_id,
            model,
            should_exit: false,
            git_branch: GitBranchCache::default(),
            cwd,
            api_kind,
            bindings: crate::keys::KeyBindings::default(),
            cfg_provider: None,
            account_id: "@default".into(),
            max_replay_entries: DEFAULT_MAX_REPLAY_ENTRIES,
            inline_think_tags: None,
            footer_vendor: None,
            footer_api_kind: crate::provider::ApiKind::Openai,
            active_profile: crate::profile::current(),
            usage: crate::event::Usage::default(),
            endpoint_usage: crate::event::Usage::default(),
            context_chars: 0,
            turn_count: 0,
            stream_buf: String::new(),
            thinking_buf: String::new(),
            pending_tool_calls: Vec::new(),
            tool_started_at: None,
            turn_started_at: None,
            status_note: None,
            md_state: crate::render::markdown::MdState::default(),
            last_tool_output: None,
            fork_picker: None,
            last_esc_at: None,
            summary_prompt: None,
            pending_fork: None,
            summarize_task: None,
            thinking: None,
            turn_was_cancelled: false,
            resume_picker: None,
            agents_picker: None,
            agent_panel_id: None,
            agent_panel: None,
            agent_watch: crate::agent_watch::Watch::default(),
            agent_watch_task: None,
            agent_watch_conn: None,
            agent_watch_lines: Vec::new(),
            agent_watch_warned: std::collections::HashSet::new(),
            agent_watch_scan_due: None,
            agent_watch_unavailable_seen: None,
            agent_timelines: std::collections::HashMap::new(),
            agent_watchdog: crate::agent_watch::WatchdogNotifier::default(),
            agent_watchdog_key: crate::agent_watch::RunKey::random(),
            watchdog_cfg,
            settings_menu: None,
            keybindings_menu: None,
            capture_key_for: None,
            sudo_pending: None,
            ask_user_tool,
            ask_user_rx,
            ask_user: None,
            profile_wizard: None,
            account_editor: None,
            backup_prompt: None,
            backup_import: None,
            profile_editor: None,
            profile_picker: None,
            profile_delete: None,
            base_confirm: None,
            base_move: None,
            goal: None,
            goal_done: None,
            goal_gen: 0,
            goal_eval: None,
            goal_prep: None,
            goal_kickoff: None,
            loop_state: None,
            loop_turn: false,
            user_typed_turn: false,
            wakeup_tool_on: false,
            turn_tool_calls: 0,
            background_pending: false,
            background_note: None,
            goal_restore: None,
            turn_retry: None,
            turn_retries: 0,
            retry_turn_starting: false,
            settings_file: crate::settings_toml::SettingsFile::default(),
            capture: CaptureMode::None,
            skill_load,
            no_context_files,
            prompt_overrides,
            extensions,
            tools_allow,
            last_skill_block: None,
            skills_cache: Vec::new(),
            commands_cache: Vec::new(),
            subscriptions_cache: Vec::new(),
            plugin_grants_cache: Vec::new(),
            command_task: None,
            dream_task: None,
            compact_task: None,
            compact_queue: Default::default(),
            compact_shown: false,
            collapsed_reports: Default::default(),
            dock_h: DOCK_HEIGHT,
            agents_view: AgentsView::new(),
            agents_strip_expanded: false,
            term_rows: 24,
            orchestrator: false,
            saved_registry: None,
            mcp: Arc::new(crate::mcp::manager::McpManager::empty()),
        }
    }
}

/// What the input box should do with the next Enter submit besides
/// starting a chat turn. Each slash command that needs free-form text
/// input flips this into its dedicated mode; the Submit path checks
/// this flag before falling through to StartTurn.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CaptureMode {
    None,
    /// After picking "Summarize with custom prompt" on the fork
    /// summary modal — text becomes the summarizer's system prompt.
    CustomSummary,
}

/// Three options in the post-fork "Summarize branch?" modal — mirrors
/// PI's showBranchSummarySelector at
/// `packages/coding-agent/src/modes/interactive/interactive-mode.ts:4736-4779`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SummaryChoice {
    /// Fork immediately, no summary marker inserted.
    NoSummary,
    /// Ask the model to summarize the cut-off tail with the default
    /// system prompt (see `agent::branch_summary::DEFAULT_SUMMARIZER_SYSTEM`).
    DefaultSummary,
    /// Prompt user for custom instructions, then summarize with them.
    CustomSummary,
}

/// A fork target the user picked and confirmed but hasn't yet committed
/// because the summary modal is open. When summary decision arrives
/// (or capture-mode Enter fires), this is consumed by the fork
/// execution path.
#[derive(Debug, Clone)]
struct PendingFork {
    /// Which session file the picker rows point into (may be current
    /// session or an ancestor).
    source_path: PathBuf,
    /// Entry index within source_path at which to fork.
    target_entry_idx: usize,
    /// If target was a user Message, its text (for editor prefill).
    prefill: Option<String>,
    /// The tail from the CURRENT session that's about to be abandoned.
    /// Passed to `summarize_branch` when the user picks a summary
    /// option. Empty when a summary doesn't make sense (target is on
    /// an ancestor session — the whole current session becomes moot).
    cut_off: Vec<crate::session::SessionEntry>,
}

/// Result the async summarize task hands back to the main loop.
#[derive(Debug)]
enum SummarizeOutcome {
    /// Summarization succeeded → carry the summary text into the fork.
    Ok {
        summary: Option<String>,
        fork: PendingFork,
    },
    /// Something went wrong assembling the request. Reported to user
    /// but fork proceeds without a summary.
    Err { error: String, fork: PendingFork },
}

/// A ToolCall event we've received but not yet drawn to scrollback.
/// We wait until the tool_result marker so we can pick the bar color
/// (green success / red failure).
#[derive(Debug, Clone)]
struct PendingBar {
    leading: String,
    body: String,
    /// What the status strip shows while this call is pending.
    wait: BarWait,
}

/// How a pending call shows in the status strip.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum BarWait {
    /// A real orchestrator tool run: the blue bar with its clock.
    #[default]
    Run,
    /// A background `agent` dispatch: returns at once, nothing special.
    Quiet,
    /// A foreground call that only waits on workers:
    /// `⏳ waiting for <who>` with the elapsed time.
    Workers(String),
}

/// Classify a tool call for the status strip. `bg_default` is the
/// registry's background default for omitted `background`.
fn bar_wait(name: &str, args: &serde_json::Value, bg_default: bool) -> BarWait {
    let names = |list: &[serde_json::Value]| -> String {
        let named: Vec<String> = list.iter().filter_map(|t| {
            t.get("name").or_else(|| t.get("description")).and_then(|v| v.as_str())
                .map(|s| agents_strip::sanitize(s))
        }).collect();
        match (named.len(), list.len()) {
            (n, total) if n == total && n > 0 && n <= 3 => named.join(", "),
            (_, 1) => "1 agent".to_string(),
            (_, total) => format!("{total} agents"),
        }
    };
    match name.to_ascii_lowercase().as_str() {
        "agent" => {
            let background = args.get("background").and_then(|v| v.as_bool()).unwrap_or(bg_default);
            if background {
                return BarWait::Quiet;
            }
            if let Some(list) = args.get("tasks").and_then(|v| v.as_array()) {
                BarWait::Workers(names(list))
            } else if let Some(list) = args.get("chain").and_then(|v| v.as_array()) {
                BarWait::Workers(format!("chain of {}", names(list)))
            } else {
                BarWait::Workers(names(std::slice::from_ref(args)))
            }
        }
        "stop_agent" => BarWait::Workers(
            args.get("id").and_then(|v| v.as_str()).map(|s| agents_strip::sanitize(s))
                .unwrap_or_else(|| "agents".into()),
        ),
        _ => BarWait::Run,
    }
}

/// Remove and return the pending bar for `call_id`.
///
/// Falls back to the oldest pending entry when the id is unknown,
/// which covers providers that renumber tool_call ids between the
/// stream and the result. Dropping the bar instead would leave a
/// headerless card, and an out-of-order label is still strictly more
/// informative than none.
fn take_pending_bar(app: &mut App, call_id: &str) -> Option<PendingBar> {
    let idx = app
        .pending_tool_calls
        .iter()
        .position(|(id, _)| id == call_id)
        .or(if app.pending_tool_calls.is_empty() {
            None
        } else {
            Some(0)
        })?;
    Some(app.pending_tool_calls.remove(idx).1)
}

#[derive(Debug, Clone)]
struct LastTool {
    content: String,
    is_error: bool,
    expanded: bool,
}

/// A skill invocation captured on scrollback in collapsed form. Ctrl-O
/// expands it once (append-only), matching how tool output expansion
/// works today. Mirrors PI's `SkillInvocationMessageComponent`
/// (skill-invocation-message.ts).
#[derive(Debug, Clone)]
struct CollapsedSkill {
    name: String,
    #[allow(dead_code)]
    location: String,
    base_dir: String,
    body: String,
    user_message: Option<String>,
    expanded: bool,
}

// ─────────────────────────────────────────────────────────────────────
// Key → action
// ─────────────────────────────────────────────────────────────────────

#[derive(Debug)]
enum KeyAction {
    Nothing,
    StartTurn(String),
    /// v0.11.0: user typed + hit Enter WHILE the agent was streaming.
    /// The text is routed into the running turn's steer channel as a
    /// `SteerMessage::Steering` instead of starting a new turn.
    /// Matches Pi's behavior (type mid-stream → steer the agent).
    SteerTurn(String),
    /// v0.11.0: the user picked a plugin command out of the palette.
    RunPluginCommand {
        name: String,
        args: String,
    },
    /// v0.11.0: the blocking plugin-command task finished. Dispatched
    /// by the main loop's tick, the same way `SummaryFinished` is.
    PluginCommandFinished {
        name: String,
        outcome: Result<crate::command::CommandAction, String>,
    },
    CancelTurn,
    Exit,
    ShowBase,
    RequestBaseMove(String),
    ConfirmBaseMove(crate::base::Move),
    CancelBaseMove,
    BaseUsage,
    Compact,
    OpenModelPicker,
    SwapModel(ModelChoice),
    Account(String),
    Feedback(String),
    Backup(String),
    /// A decision in the backup import review overlay.
    BackupImport(crate::mode::backup_import::ImportEvent),
    /// A decision in the `/profile edit|create` overlay.
    ProfileEditor(crate::mode::profile_editor::EditorEvent),
    /// `/model refresh [account]`: force model discovery, then open the picker.
    RefreshModels(Option<String>),
    /// Shift+Tab (PI's `app.thinking.cycle`): step through Off →
    /// Minimal → Low → Medium → High → Xhigh → Max → Off and apply
    /// the next level to the current Agent.
    CycleThinking,
    ExpandLastTool,
    /// Ctrl+G (UI-02): flip `agents_strip_expanded`. A no-op when the
    /// agents strip is empty — nothing to expand (D-05, display-only).
    ToggleAgentsStrip,
    /// Esc, when the strip is expanded and no turn/tool is running
    /// (05-03-PLAN.md interfaces: must consume the Esc so it doesn't
    /// also arm the double-Esc fork-picker timer).
    CollapseAgentsStrip,
    /// `/new`: swap the Agent for a fresh session in the same cwd.
    NewSession,
    /// `/resume`: open a picker over sessions on disk.
    OpenResumePicker,
    /// User picked a session in the resume picker.
    ResumeSession(PathBuf),
    /// `/hotkeys`: dump keybinding help into scrollback.
    ShowHotkeys,
    ShowTestImage,
    /// `/image <path>` (the raw argument; empty shows usage).
    ShowImage(String),
    /// v0.9.3: `/settings` — dump interaction settings + toml path.
    ShowSettings,
    /// v0.9.3: `/keybindings` — dump keybindings + toml override key.
    ShowKeybindings,
    /// `/skills`: dump the loaded skill list into scrollback.
    ShowSkills,
    /// `/tools`: dump the live tool registry into scrollback.
    ShowTools,
    /// `/mcp`: print the MCP server report into scrollback.
    ShowMcp,
    ShowWorkerUsage,
    /// Bare `/name` — print the session's current name to scrollback.
    ShowCurrentName,
    /// `/name X` — set the session name to `X` on the header.
    ApplyName(String),
    /// `/agents clean ...` parsed successfully — run the prune.
    CleanAgents(crate::archive::CleanMode),
    /// `/sessions` / `/sessions list` — list every session file.
    ListSessions,
    /// `/sessions clean ...` parsed successfully — run the prune.
    CleanSessions(SessionsClean),
    /// `/sessions ...` with bad arguments — print usage, delete nothing.
    SessionsUsage(String),
    /// `/agents list` — print the agents with id, name and state, the
    /// finished ones of this run marked as such.
    ListAgents,
    /// Bare `/agents` — open the picker over every agent of this run.
    OpenAgentsPicker,
    /// `/agents continue <agent> [message]`.
    ContinueAgent { query: String, message: Option<String> },
    /// `/agents merge <agent>` / `/agents resolve <agent>` (M5).
    MergeAgent(String),
    ResolveAgent(String),
    /// `/agents stop <id|name-prefix|all>` — stop agents. Works while a
    /// turn is streaming; never touches the turn.
    StopAgents(AgentStopTarget),
    /// `/agents ...` with bad/missing arguments — print the usage
    /// line, delete nothing (T-02-19).
    AgentsUsage(String),
    /// `/orchestrator on/off` parsed successfully;
    /// `Some(bool)` = explicit `on`/`off`. Runs the in-place
    /// registry/prompt swap on the current Agent and takes effect from
    /// the next turn (D-02).
    SetOrchestrator(bool),
    /// Bare `/orchestrator`: report the current mode, change nothing.
    ShowOrchestrator,
    /// `/orchestrator <bad arg>` — print the usage line, change
    /// nothing (T-06-05).
    OrchestratorUsage(String),
    /// `/profile ...` parsed successfully.
    Profile(ProfileCmd),
    /// `/profile ...` with bad arguments — print usage, change nothing.
    ProfileUsage(String),
    /// Enter while the profile wizard runs: the answer to its question.
    ProfileWizardInput(String),
    /// Esc / Ctrl-C while the profile wizard runs.
    ProfileWizardCancel,
    /// `/goal …` parsed.
    Goal(crate::goal::GoalCmd),
    /// `/loop …` parsed (Esc on an empty idle prompt sends `Stop`).
    Loop(crate::loops::LoopCmd),
    /// `/goal` or `/loop` with bad arguments.
    GoalLoopUsage(String),
    /// `/background [list]`.
    Background(String),
    /// `/effort …` parsed.
    Effort(EffortCmd),
    /// Picker Enter: open the read-only live panel for this agent.
    OpenAgentPanel(String),
    /// Esc on an empty idle prompt, or `/agents close`.
    CloseAgentPanel,
    /// Esc on an empty idle prompt (or `/goal clear`) while a `/goal`
    /// alignment interview is still asking: nothing was started.
    CancelGoalPrep,
    /// PgUp (+1) / PgDn (-1), or Shift+↑/↓ while the prompt is empty:
    /// scroll the panel by a page.
    ScrollAgentPanel(i32),
    /// Home with an empty prompt: jump the panel to the top.
    ScrollAgentPanelTop,
    /// End with an empty prompt: back to the panel's live bottom.
    ScrollAgentPanelBottom,
    /// Tab (empty prompt): cycle the panel between activity and timeline.
    SwitchAgentPanelTab,
    /// `/memory …` (raw arguments).
    Memory(String),
    /// `/dream …` (raw arguments).
    Dream(String),
    /// A Dream run finished.
    DreamFinished(Result<crate::memory::DreamReport, String>),
    /// A background `/compact` finished.
    CompactFinished(CompactOutcome),
    /// A `/goal` line inside a longer message: set the goal; the text
    /// before it goes with the first goal turn.
    GoalInline { preamble: String, condition: String },
    /// `/copy`: copy the last assistant message via OSC 52.
    CopyLastReply,
    /// `/export [path]` — write the current session to a file.
    /// Empty path auto-generates `./nanopi-session-<ts>_<8>.html`.
    /// `.jsonl` extension picks JSONL, everything else defaults to HTML.
    ApplyExport(String),
    /// `/import <path>` — load a JSONL and switch to it. Bare
    /// `/import` (empty) prints a usage warning.
    ApplyImport(String),
    /// User double-tapped Esc on an empty editor — build the
    /// user-message picker from the current session.
    OpenForkPicker,
    /// User selected a fork target in the picker — but the fork isn't
    /// executed yet. If the target sits inside the current session and
    /// isn't the very last entry, we open the "Summarize branch?"
    /// modal first (PendingFork stashed on the App). Otherwise the
    /// fork runs immediately as if the user picked "No summary".
    ForkChosen(PathBuf, usize),
    /// User picked one of the 3 summary options. `Custom` transitions
    /// into capture mode, waiting for the user to type instructions.
    SummaryChosen(SummaryChoice),
    /// While capture_custom_prompt is on, the input box's Enter fires
    /// this instead of a chat turn: the typed text is the custom
    /// summarization prompt.
    RunCustomSummary(String),
    /// A queued summarize task finished; commit its output to a fork.
    /// Dispatched by the main loop's tick when `summarize_task.
    /// is_finished()`.
    SummaryFinished(SummarizeOutcome),
    /// User pressed Esc in the summary modal — abandon the pending
    /// fork, don't switch sessions.
    CancelPendingFork,
    /// `/reload`: re-read config.toml / settings.toml / skills without
    /// exiting the session. New skills become visible on the next turn.
    Reload,
    /// T4.6: the submission read as a command and the palette has no
    /// such name. Scrollback only — it never reaches the model and
    /// never enters the session transcript, the same rule
    /// [`crate::command::CommandAction::Error`] follows.
    UnknownCommand {
        word: String,
        suggestion: Option<String>,
    },
}

/// Dispatch one key event. Palette (if open) claims navigation keys
/// first; everything else flows through TextBuffer. After the key is
/// handled, the palette's open/closed state is re-synced against the
/// input buffer (open ⇔ first line starts with `/`).
fn interpret_key(app: &mut App, k: KeyEvent) -> KeyAction {
    if app.base_confirm.is_some() {
        return match sudo_key_decision(k) {
            Some(true) => KeyAction::ConfirmBaseMove(app.base_confirm.take().unwrap()),
            Some(false) => {
                app.base_confirm = None;
                KeyAction::CancelBaseMove
            }
            None => KeyAction::Nothing,
        };
    }
    if let Some(confirm) = app.profile_delete.as_mut() {
        return match confirm.menu.handle_key(k) {
            MenuAction::Chosen(ProfileDeleteChoice::Delete) => {
                let name = app.profile_delete.take().unwrap().name;
                KeyAction::Profile(ProfileCmd::Delete { name, confirmed: true })
            }
            MenuAction::Chosen(ProfileDeleteChoice::Cancel) | MenuAction::Cancel => {
                app.profile_delete = None;
                KeyAction::Nothing
            }
            _ => KeyAction::Nothing,
        };
    }
    if let Some(b) = app.backup_import.as_mut() {
        return match b.view.handle_key(k) {
            crate::mode::backup_import::ImportEvent::None => KeyAction::Nothing,
            ev => KeyAction::BackupImport(ev),
        };
    }
    if let Some(e) = app.profile_editor.as_mut() {
        return match e.handle_key(k) {
            crate::mode::profile_editor::EditorEvent::None => KeyAction::Nothing,
            ev => KeyAction::ProfileEditor(ev),
        };
    }
    if let Some(form) = app.account_editor.as_mut() {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if k.code == KeyCode::Esc || (ctrl && k.code == KeyCode::Char('c')) {
            app.input.clear();
            return KeyAction::ProfileWizardCancel;
        }
        if form.confirm {
            if matches!(k.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                return KeyAction::ProfileWizardInput("y".into());
            }
            if matches!(k.code, KeyCode::Char('n') | KeyCode::Char('N')) { form.confirm = false; }
            return KeyAction::Nothing;
        }
        if ctrl && k.code == KeyCode::Char('s') && !form.editing {
            match form.editor.form_confirm() { Ok(()) => { form.confirm = true; form.error = None; }, Err(e) => form.error = Some(e) }
            return KeyAction::Nothing;
        }
        if form.editing {
            if k.code == KeyCode::Enter && k.modifiers.is_empty() {
                let text = app.input.as_string(); app.input.clear();
                return KeyAction::ProfileWizardInput(text);
            }
            match k.code {
                KeyCode::Char(_) if !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => { app.input.handle_key(k); }
                KeyCode::Backspace | KeyCode::Delete | KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End if k.modifiers.is_empty() => { app.input.handle_key(k); }
                _ => {}
            }
        } else {
            match k.code {
                KeyCode::Up | KeyCode::BackTab => form.focus = (form.focus + 3) % 4,
                KeyCode::Down | KeyCode::Tab => form.focus = (form.focus + 1) % 4,
                KeyCode::Enter => { form.editor.form_select(form.focus); form.editing = true; form.error = None; }
                _ => {}
            }
        }
        return KeyAction::Nothing;
    }
    if app.profile_wizard.is_some() || app.account_editor.is_some() || app.backup_prompt.is_some() || app.profile_picker.is_some() {
        let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
        if (k.code == KeyCode::Esc && k.modifiers.is_empty()) || ctrl_c {
            app.input.clear();
            return KeyAction::ProfileWizardCancel;
        }
        // Own all keys, including a leading '/', and never record an answer in history.
        if k.code == KeyCode::Enter && k.modifiers.is_empty() {
            let text = app.input.as_string();
            app.input.clear();
            return KeyAction::ProfileWizardInput(text);
        }
        match k.code {
            KeyCode::Char(_) if !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => { app.input.handle_key(k); }
            KeyCode::Backspace | KeyCode::Delete | KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End
                if k.modifiers.is_empty() => { app.input.handle_key(k); }
            _ => {}
        }
        return KeyAction::Nothing;
    }
    if let Some(action) = app.capture_key_for {
        if k.code == KeyCode::Esc {
            app.capture_key_for = None;
            app.keybindings_menu = Some(build_keybindings_menu(&app.bindings));
            return KeyAction::Nothing;
        }
        let spec = crate::keys::KeySpec { code: k.code, mods: k.modifiers };
        app.bindings.set(action, spec);
        app.settings_file.keybindings = app.bindings.overrides();
        let _ = crate::settings_toml::save(&app.settings_file);
        app.capture_key_for = None;
        app.keybindings_menu = Some(build_keybindings_menu(&app.bindings));
        return KeyAction::Nothing;
    }
    if app.keybindings_menu.is_some() {
        let m = app.keybindings_menu.as_mut().unwrap();
        match m.handle_key(k) {
            MenuAction::Chosen(action) => { app.keybindings_menu = None; app.capture_key_for = Some(action); return KeyAction::Nothing; }
            MenuAction::Cancel => { app.keybindings_menu = None; app.settings_menu = Some(build_settings_menu(&app.settings_file)); return KeyAction::Nothing; }
            MenuAction::Nothing | MenuAction::Filled(_) | MenuAction::ChosenRaw(_) => {
                return KeyAction::Nothing
            }
        }
    }
    if app.settings_menu.is_some() {
        let m = app.settings_menu.as_mut().unwrap();
        match m.handle_key(k) {
            MenuAction::Chosen(row) => {
                if row == SettingsRow::Keybindings {
                    app.settings_menu = None;
                    app.keybindings_menu = Some(build_keybindings_menu(&app.bindings));
                } else {
                    cycle_settings_row(app, row);
                    app.settings_menu = Some(build_settings_menu(&app.settings_file));
                }
                return KeyAction::Nothing;
            }
            MenuAction::Cancel => { app.settings_menu = None; return KeyAction::Nothing; }
            MenuAction::Nothing | MenuAction::Filled(_) | MenuAction::ChosenRaw(_) => {
                return KeyAction::Nothing
            }
        }
    }
    // Ctrl+O — expand the last tool output (PI's `app.tools.expand`).
    if app.bindings.matches(crate::keys::ActionId::ExpandLastTool, k) {
        return KeyAction::ExpandLastTool;
    }
    // Ctrl+G — toggle the agents strip (UI-02, D-05: the ONLY strip key;
    // no key here ever stops/approves/messages an agent).
    if app.bindings.matches(crate::keys::ActionId::ToggleAgentsStrip, k) {
        return KeyAction::ToggleAgentsStrip;
    }

    // ── Summary modal (highest priority once open) ──────────────────
    if app.summary_prompt.is_some() {
        let m = app.summary_prompt.as_mut().unwrap();
        match m.handle_key(k) {
            MenuAction::Chosen(choice) => {
                app.summary_prompt = None;
                return KeyAction::SummaryChosen(choice);
            }
            MenuAction::Cancel => {
                app.summary_prompt = None;
                return KeyAction::CancelPendingFork;
            }
            // Tab in a modal picker is a no-op — nothing to autocomplete
            // when the user is choosing one of a fixed short list.
            MenuAction::Nothing | MenuAction::Filled(_) | MenuAction::ChosenRaw(_) => {
                return KeyAction::Nothing
            }
        }
    }
    // ── Resume picker ───────────────────────────────────────────────
    if app.resume_picker.is_some() {
        let m = app.resume_picker.as_mut().unwrap();
        match m.handle_key(k) {
            MenuAction::Chosen(path) => {
                app.resume_picker = None;
                app.input.clear();
                return KeyAction::ResumeSession(path);
            }
            MenuAction::Cancel => {
                app.resume_picker = None;
                app.input.clear();
                return KeyAction::Nothing;
            }
            MenuAction::Nothing | MenuAction::Filled(_) | MenuAction::ChosenRaw(_) => {
                return KeyAction::Nothing
            }
        }
    }
    // ── Agents picker ───────────────────────────────────────────────
    // Handled here, ahead of the "Esc during a streaming turn" rule below,
    // so that Esc closes the picker and nothing else: it must not reach
    // `CancelTurn`, and no key in here touches the registry. Enter hands
    // the chosen id to `OpenAgentPanel`, which only reads.
    if app.agents_picker.is_some() {
        let m = app.agents_picker.as_mut().unwrap();
        match m.handle_key(k) {
            MenuAction::Chosen(id) => {
                app.agents_picker = None;
                app.input.clear();
                return KeyAction::OpenAgentPanel(id);
            }
            MenuAction::Cancel => {
                app.agents_picker = None;
                app.input.clear();
                return KeyAction::Nothing;
            }
            // `ChosenRaw`: Enter on a filter that matches no agent. There is
            // nothing to open, so the picker stays and the filter can be
            // edited.
            MenuAction::Nothing | MenuAction::Filled(_) | MenuAction::ChosenRaw(_) => {
                return KeyAction::Nothing
            }
        }
    }
    // ── Live agent panel (read-only) ───────────────────────────────
    // The panel never takes the keyboard: only PgUp/PgDn (view scrolling)
    // and Esc-to-close are claimed; everything else is the orchestrator's.
    if app.agent_panel_id.is_some()
        && app.palette.is_none()
        && app.model_picker.is_none()
        && app.fork_picker.is_none()
        && app.resume_picker.is_none()
    {
        match k.code {
            KeyCode::PageUp => return KeyAction::ScrollAgentPanel(1),
            KeyCode::PageDown => return KeyAction::ScrollAgentPanel(-1),
            // Mac keyboards have no PageUp/PageDown keys: Fn+↑/↓ send
            // them, and Shift+↑/↓ pages here as the portable equivalent.
            // Home/End jump to the top/bottom. All three are claimed only
            // with an empty prompt, so input history (plain ↑/↓), cursor
            // movement in typed text and the account/wizard forms — which
            // are handled further up and return before this block — stay
            // untouched.
            KeyCode::Up | KeyCode::Down
                if k.modifiers.contains(KeyModifiers::SHIFT) && app.input.is_empty() =>
            {
                return KeyAction::ScrollAgentPanel(if k.code == KeyCode::Up { 1 } else { -1 });
            }
            KeyCode::Home | KeyCode::End if app.input.is_empty() => {
                return if k.code == KeyCode::Home {
                    KeyAction::ScrollAgentPanelTop
                } else {
                    KeyAction::ScrollAgentPanelBottom
                };
            }
            // Only with an empty prompt, so prompt completion is untouched.
            // Allowed while the orchestrator streams: switching a read-only
            // view cancels nothing (unlike Esc below, which stays the
            // streaming turn's interrupt).
            KeyCode::Tab
                if k.modifiers.is_empty()
                    && app.input.is_empty() =>
            {
                return KeyAction::SwitchAgentPanelTab
            }
            KeyCode::Esc
                if k.modifiers.is_empty()
                    && app.status != Status::Streaming
                    && app.input.is_empty() =>
            {
                return KeyAction::CloseAgentPanel
            }
            _ => {}
        }
    }
    // ── Fork picker (opens summary modal on Chosen) ─────────────────
    if app.fork_picker.is_some() {
        let m = app.fork_picker.as_mut().unwrap();
        match m.handle_key(k) {
            MenuAction::Chosen(payload) => {
                app.fork_picker = None;
                let (path, idx) = payload;
                return KeyAction::ForkChosen(path, idx);
            }
            MenuAction::Cancel => {
                app.fork_picker = None;
                return KeyAction::Nothing;
            }
            MenuAction::Nothing | MenuAction::Filled(_) | MenuAction::ChosenRaw(_) => {
                return KeyAction::Nothing
            }
        }
    }

    // ── Expanded agents strip + idle: Esc collapses instead of its
    // usual double-tap/cancel behavior (05-03-PLAN.md interfaces: must
    // consume the key so it never also arms the double-Esc timer).
    if app.agents_strip_expanded
        && app.bindings.matches(crate::keys::ActionId::ToolCancel, k)
        && app.turn_started_at.is_none()
        && app.tool_started_at.is_none()
    {
        return KeyAction::CollapseAgentsStrip;
    }

    // ── Esc during a streaming turn = interrupt (PI's app.interrupt,
    // keybindings.ts:66). Cancels the current run; the turn wrap-up
    // will insert an "[Operation aborted]" marker.
    if k.code == KeyCode::Esc && k.modifiers.is_empty() && app.status == Status::Streaming {
        return KeyAction::CancelTurn;
    }

    // ── Esc while an automatic turn retry is waiting cancels it; the
    // error already shown stays as the turn's outcome.
    if k.code == KeyCode::Esc
        && k.modifiers.is_empty()
        && app.turn_retry.is_some()
        && app.status != Status::Streaming
    {
        cancel_turn_retry(app);
        return KeyAction::Nothing;
    }

    // ── Esc on an empty, idle prompt stops a running /loop (Claude
    // Code's gesture). Consumed, so it does not also arm the fork
    // picker's double-tap.
    if k.code == KeyCode::Esc
        && k.modifiers.is_empty()
        && app.loop_state.is_some()
        && app.input.is_empty()
        && app.palette.is_none()
        && app.model_picker.is_none()
        && app.status != Status::Streaming
    {
        return KeyAction::Loop(crate::loops::LoopCmd::Stop);
    }

    // ── Esc on an empty, idle prompt aborts a `/goal` alignment
    // interview: nothing was started, so there is nothing to undo but
    // the questions. (The overlay's own Esc does the same while a
    // question is open.)
    if k.code == KeyCode::Esc
        && k.modifiers.is_empty()
        && app.goal_prep.is_some()
        && app.input.is_empty()
        && app.palette.is_none()
        && app.model_picker.is_none()
        && app.status != Status::Streaming
    {
        return KeyAction::CancelGoalPrep;
    }

    // ── Esc double-tap → open fork picker ───────────────────────────
    // Only when the editor is empty, no menu open, not streaming, and
    // the previous Esc was < 500ms ago. First-Esc-on-empty just records
    // the time (no visible effect). Matches PI's `lastEscapeTime`
    // check (see interactive-mode.ts:2644).
    if k.code == KeyCode::Esc
        && k.modifiers.is_empty()
        && app.input.is_empty()
        && app.palette.is_none()
        && app.model_picker.is_none()
        && app.status != Status::Streaming
    {
        let now = std::time::Instant::now();
        let is_double = app
            .last_esc_at
            .map(|prev| now.duration_since(prev) < std::time::Duration::from_millis(500))
            .unwrap_or(false);
        if is_double {
            app.last_esc_at = None;
            return KeyAction::OpenForkPicker;
        }
        app.last_esc_at = Some(now);
        return KeyAction::Nothing;
    }

    // ── Shift+Tab cycles thinking level (PI's app.thinking.cycle). ──
    // Fires regardless of streaming state — advancing the setting is
    // safe mid-turn (next turn picks it up), and PI allows the same.
    if app.bindings.matches(crate::keys::ActionId::ThinkingCycle, k) {
        return KeyAction::CycleThinking;
    }
    // ── Model picker (highest priority when open) ───────────────────
    if app.model_picker.is_some() {
        let m = app.model_picker.as_mut().unwrap();
        match m.handle_key(k) {
            MenuAction::Chosen(model_id) => {
                app.model_picker = None;
                app.input.clear();
                return KeyAction::SwapModel(model_id);
            }
            // Typed an id the catalogue doesn't have — take it at face
            // value. The catalogue always trails new model releases, and
            // being unable to name a model your key can serve is the
            // exact problem this picker had.
            MenuAction::ChosenRaw(typed) => {
                app.model_picker = None;
                app.input.clear();
                return KeyAction::SwapModel(ModelChoice::Raw(typed));
            }
            MenuAction::Cancel => {
                app.model_picker = None;
                app.input.clear();
                return KeyAction::Nothing;
            }
            MenuAction::Nothing | MenuAction::Filled(_) => return KeyAction::Nothing,
        }
    }
    // ── Palette owns navigation keys when open. ─────────────────────
    if app.palette.is_some() {
        // While a recalled history entry is shown, Up/Down keep walking
        // history. A recalled `/command` opens the palette, which used to
        // take Up/Down from then on, so history stopped at that entry.
        let browsing_history = app.input.history_position().is_some()
            && matches!(k.code, KeyCode::Up | KeyCode::Down);
        let claims_nav = !browsing_history
            && (matches!(
                k.code,
                KeyCode::Up | KeyCode::Down | KeyCode::Esc | KeyCode::Tab
            ) || (k.code == KeyCode::Enter
                && !k.modifiers.contains(KeyModifiers::SHIFT)));
        if claims_nav {
            let m = app.palette.as_mut().unwrap();
            match m.handle_key(k) {
                MenuAction::Chosen(cmd) => {
                    // Enter submits the text as typed; only Tab fills a
                    // suggestion. `/profile use ` therefore opens the
                    // picker, rather than switching to the first profile.
                    // Split off any inline argument the user typed
                    // after the command, e.g. "/name my-experiment".
                    // dispatch_slash gets to see it so commands like
                    // /name can act immediately without a capture
                    // step (PI parity, see interactive-mode.ts:5701).
                    let full = app.input.as_string();
                    let arg = slash_line(&full)
                        .split_once(char::is_whitespace)
                        .map(|(_, rest)| rest.trim().to_string())
                        .unwrap_or_default();
                    // A goal may span lines; every one of them is the
                    // condition, not just the first.
                    let arg = match (&cmd, full.trim_start().strip_prefix("/goal")) {
                        // Reject rather than silently truncating a pasted migration path.
                        (SlashCmd::Base, _) if full.trim().contains('\n') => "\n".into(),
                        (SlashCmd::Goal, Some(rest)) if full.contains('\n') => rest.trim().to_string(),
                        _ => arg,
                    };
                    app.palette = None;
                    app.palette_arg_prefix = None;
                    app.input.push_history(&full);
                    app.input.clear();
                    return dispatch_slash(cmd, arg);
                }
                MenuAction::Filled(label) => {
                    // Replace only the incomplete token. A trailing space
                    // lets the next argument's candidates appear immediately.
                    let prefix = app.palette_arg_prefix.as_deref().unwrap_or("");
                    let completed = format!("{prefix}{label} ");
                    app.input.clear();
                    app.input.insert_str(&completed);
                    sync_palette(app);
                    return KeyAction::Nothing;
                }
                MenuAction::Cancel => {
                    app.palette = None;
                    app.input.clear();
                    return KeyAction::Nothing;
                }
                // The palette's filter is driven externally by
                // sync_palette, so it is never a free-text menu and
                // ChosenRaw never fires.
                MenuAction::Nothing | MenuAction::ChosenRaw(_) => {
                    // Enter on a filter that matches nothing means the
                    // user is writing prose, not invoking a command —
                    // "/etc/nginx/nginx.conf is misconfigured" is a
                    // question, not a typo. Send it, matching PI, where
                    // an unmatched `/word` falls through to the LLM as
                    // an ordinary message and there is no
                    // "unknown command" error anywhere
                    // (`agent-session.ts:1122-1129` runs the extension
                    // lookup, then lets unhandled text continue).
                    //
                    // Before slash_line() trimmed for the palette, a
                    // leading space was the only way to send such a
                    // line; that accident is gone, so this is the
                    // replacement — and it also frees the user from
                    // being stuck on "(no matches)" with text they
                    // cannot submit.
                    if k.code == KeyCode::Enter
                        && app.palette.as_ref().is_some_and(|m| m.is_empty())
                    {
                        let text = app.input.as_string();
                        let account_args = app.palette_arg_prefix.take()
                            .filter(|prefix| prefix.starts_with("/account "))
                            .and_then(|_| slash_line(&text).split_once(char::is_whitespace))
                            .map(|(_, rest)| rest.trim().to_owned());
                        app.palette = None;
                        app.input.push_history(&text);
                        app.input.clear();
                        // No completion match doesn't make `/account` prose.
                        return match account_args {
                            Some(arg) => dispatch_slash(SlashCmd::Account, arg),
                            None => submit_or_chat(app, text),
                        };
                    }
                    return KeyAction::Nothing;
                }
            }
        }
    }

    // ── Otherwise route through the text buffer. ────────────────────
    let action = app.input.handle_key(k);
    let out = match action {
        TbAction::Nothing => KeyAction::Nothing,
        TbAction::SlashChanged(_) => KeyAction::Nothing, // sync below opens palette
        TbAction::Cancel => {
            if app.palette.is_some() {
                app.palette = None;
                app.input.clear();
                KeyAction::Nothing
            } else if app.status == Status::Streaming {
                KeyAction::CancelTurn
            } else {
                KeyAction::Exit
            }
        }
        TbAction::Exit => KeyAction::Exit,
        TbAction::Submit(text) => {
            let mode = std::mem::replace(&mut app.capture, CaptureMode::None);
            match mode {
                CaptureMode::CustomSummary => {
                    let t = text.trim().to_string();
                    if t.is_empty() {
                        KeyAction::SummaryChosen(SummaryChoice::DefaultSummary)
                    } else {
                        KeyAction::RunCustomSummary(t)
                    }
                }
                CaptureMode::None => submit_or_chat(app, text),
            }
        }
    };
    sync_palette(app);
    out
}

/// The line shown when a turn ended because of a loop limit rather than
/// because the model finished.
fn turn_limit_notice(hit: Option<&str>, max_turns: u32) -> Option<String> {
    match hit {
        Some("max_turns") => Some(format!(
            "[turn stopped after {max_turns} model rounds (the per-turn limit) — say \"continue\" to keep going]"
        )),
        Some("token_budget") => Some(
            "[turn stopped: its token budget is used up — say \"continue\" to keep going]".to_string(),
        ),
        _ => None,
    }
}

/// Hand a mid-stream message to the running turn.
///
/// `Ok(msg)` means it reached the turn; `Err(msg)` hands the text back
/// because the queue is full or the turn has ended — the caller queues it as the
/// next turn rather than dropping it. Both arms return the message so
/// the caller can echo it either way.
///
/// Extracted from `handle_action` purely so this decision is reachable
/// from a test: `handle_action` needs a live `Term` and agent slot,
/// which is why the silent-drop bug survived in there in the first
/// place.
async fn try_steer(
    steer_tx: Option<&mpsc::Sender<SteerMessage>>,
    msg: String,
) -> Result<String, String> {
    let stx = match steer_tx {
        Some(s) => s,
        // No turn has ever run. Not reachable through the TUI today,
        // since steering is only offered while streaming, but handled
        // rather than assumed away.
        None => return Err(msg),
    };
    // Cloned so the message survives a failed send. `TrySendError` does
    // return the payload, but unwrapping it back out of the enum is
    // more code than copying a line of user input.
    // This runs on the TUI task, which must keep draining agent events.
    // Waiting for space here deadlocks when the agent is blocked sending
    // those events and cannot reach its next steer-consumption boundary.
    match stx.try_send(SteerMessage::Steering { text: msg.clone() }) {
        Ok(()) => Ok(msg),
        // Full, or the receiver is gone (`run_turn` returned between the
        // keypress and now): hand it back for the follow-up queue.
        Err(_) => Err(msg),
    }
}

/// Interpret a bare Enter submit (no capture mode active) as either
/// exit, compact, or a chat turn. Extracted so the Submit path in
/// interpret_key stays readable now that capture modes have their
/// own branches.
/// The scrollback block an unknown command produces.
///
/// Split from the handler so its wording is testable — `insert_line`
/// needs a live `Term`. Three lines at most, and the last one is not
/// optional: refusing input without saying how to send it anyway would
/// trade a wasted turn for a stuck user.
fn unknown_command_lines(word: &str, suggestion: Option<&str>) -> Vec<Line<'static>> {
    let red = Style::default().fg(Color::Red);
    let dim = Style::default().fg(Color::DarkGray);
    let mut lines = vec![Line::from(vec![Span::styled(
        format!("Unknown command: /{word}"),
        red,
    )])];
    if let Some(s) = suggestion {
        lines.push(Line::from(vec![Span::styled(
            format!("  Did you mean /{s}?"),
            dim,
        )]));
    }
    lines.push(Line::from(vec![Span::styled(
        format!("  Type / to list commands, or //{word} to send it to the model as text."),
        dim,
    )]));
    lines
}

/// What a submission starting with `/` actually is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SlashVerdict {
    /// Send it. A leading `//` escape has had one slash removed, so
    /// what the model sees is what the user meant to write.
    Prose(String),
    /// It reads as a command invocation and nothing in the palette
    /// owns the name.
    Unknown {
        word: String,
        suggestion: Option<String>,
    },
}

/// Does `word` read as a command NAME, as opposed to the head of a
/// path or a sentence?
///
/// This is the whole reason an unknown-command error is safe to add.
/// PI never errors — an unmatched `/word` just goes to the model — and
/// the case that justifies its silence is real: "/etc/nginx/nginx.conf
/// is misconfigured" is a question, not a typo. So the refusal is
/// narrowed to names a command could actually have, which is the same
/// alphabet `command::name_problem` admits: no whitespace, no
/// `/`, and here also no `.`, because every filesystem path a user
/// pastes has one or the other.
fn looks_like_command_word(word: &str) -> bool {
    !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ':'))
}

/// Edit distance, capped by the caller's threshold rather than by
/// cleverness — the inputs are two command names, so the full matrix
/// is a few hundred bytes.
///
/// In-tree on purpose: a typo hint is not worth a dependency, and the
/// obvious twenty lines are easier to audit than a fuzzy matcher whose
/// scoring nobody can predict.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != cb);
            cur[j + 1] = sub.min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// The closest known command to `word`, if one is close enough to be
/// worth naming.
///
/// Two edits, and never more than half the word — otherwise `/ab`
/// "suggests" `/cd`, which is noise dressed as help. Case-insensitive,
/// because `/Compact` is a typo the user would like fixed rather than
/// a different command.
fn closest_command(word: &str, known: &[&str]) -> Option<String> {
    let lower = word.to_lowercase();
    let budget = 2.min(lower.chars().count().div_ceil(2));
    known
        .iter()
        .map(|k| (edit_distance(&lower, &k.to_lowercase()), *k))
        .filter(|(d, _)| *d <= budget)
        .min_by_key(|(d, _)| *d)
        .map(|(_, k)| k.to_string())
}

/// Classify one submission the palette declined.
///
/// `known` is the palette's vocabulary, bare names. Pure, so the whole
/// T4.6 decision is testable without a `Term`.
fn classify_submission(text: &str, known: &[&str]) -> SlashVerdict {
    let t = text.trim();
    // A multi-line paste is prose whatever it starts with: the palette
    // only ever looked at the first line, and refusing a wall of text
    // over its first token would be a worse bug than the one being
    // fixed.
    if !t.starts_with('/') || t.contains('\n') {
        return SlashVerdict::Prose(t.to_string());
    }
    // `//foo` is the escape hatch the error message advertises: one
    // slash is eaten and the rest goes to the model verbatim. Needed
    // because a leading space no longer works — `slash_line` trims it.
    if let Some(rest) = t.strip_prefix("//") {
        return SlashVerdict::Prose(format!("/{rest}"));
    }
    let word = t[1..].split_whitespace().next().unwrap_or("");
    // Known, yet the palette declined it — only reachable if the two
    // ever disagree. Send it rather than refuse: the old behaviour is
    // the safer answer when the vocabulary is self-contradictory.
    if known.contains(&word) || !looks_like_command_word(word) {
        return SlashVerdict::Prose(t.to_string());
    }
    SlashVerdict::Unknown {
        word: word.to_string(),
        suggestion: closest_command(word, known),
    }
}

/// Only ever sees text the palette declined, so it still does not
/// RESOLVE command names — it used to carry its own list of three
/// (`/quit`, `/exit`, `/compact`), a third source of truth beside
/// `slash_items()` and `dispatch_slash`, and the reason a leading space
/// routed the other fourteen commands to the model. The palette is
/// still the only thing that resolves a command.
///
/// What it does do (T4.6) is REFUSE: text that reads as a command
/// invocation and matches nothing in [`known_command_names`] is an
/// error shown to the user, not a billed turn spent having the model
/// explain that it has never heard of `/greet`. The vocabulary it
/// checks against is the palette's own, built by [`palette_items`] —
/// no second list, and plugin commands count because they are in it.
fn submit_or_chat(app: &App, text: String) -> KeyAction {
    let t = text.trim();
    if t.is_empty() {
        return KeyAction::Nothing;
    }
    // A `/goal` line inside a longer message ("answer…\n/goal …"): set
    // the goal, and send what came before it along with the first turn.
    if let Some((preamble, condition)) = split_inline_goal(t) {
        return match crate::goal::parse_args(&condition) {
            Ok(crate::goal::GoalCmd::Set(condition)) => KeyAction::GoalInline { preamble, condition },
            Ok(_) => KeyAction::StartTurn(t.to_string()),
            Err(msg) => KeyAction::GoalLoopUsage(format!("{msg}\n{}", crate::goal::USAGE)),
        };
    }
    let known = known_command_names(app);
    let known: Vec<&str> = known.iter().map(String::as_str).collect();
    let t = match classify_submission(t, &known) {
        // Never reaches the agent, so it cannot enter the transcript.
        SlashVerdict::Unknown { word, suggestion } => {
            return KeyAction::UnknownCommand { word, suggestion };
        }
        SlashVerdict::Prose(s) => s,
    };
    let t = t.as_str();
    if app.status == Status::Streaming {
        // v0.11.0: mid-stream Enter steers the running turn instead of
        // silently doing nothing.
        return KeyAction::SteerTurn(t.to_string());
    }
    KeyAction::StartTurn(t.to_string())
}

/// `(text before, condition)` when a multi-line message has a line that
/// starts with `/goal ` — the condition is the rest of that line plus
/// every line after it. One-line messages are the palette's business.
fn split_inline_goal(text: &str) -> Option<(String, String)> {
    if !text.contains('\n') {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    let at = lines.iter().position(|l| {
        let l = l.trim_start();
        l.strip_prefix("/goal").is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    })?;
    let first = lines[at].trim_start().strip_prefix("/goal").unwrap_or("");
    let mut condition = first.trim().to_string();
    for l in &lines[at + 1..] {
        condition.push('\n');
        condition.push_str(l);
    }
    let condition = condition.trim().to_string();
    if condition.is_empty() {
        return None;
    }
    let preamble = lines[..at].join("\n").trim().to_string();
    Some((preamble, condition))
}

/// The single line every slash path parses: the first line of the
/// buffer, with leading whitespace removed.
///
/// Everything that inspects slash input MUST go through this.
/// `sync_palette` used to test the raw line while `submit_or_chat`
/// trimmed, so one leading space closed the palette and handed
/// `" /sessions"` to `submit_or_chat` — which knew only three command
/// names and forwarded the other fourteen to the model as chat text.
fn slash_line(input: &str) -> &str {
    input.lines().next().unwrap_or("").trim_start()
}

// Account subcommands that already name EXACTLY ONE required account id.
const ACCOUNT_ID_SUBS: &[&str] = &["show", "edit", "remove", "delete", "rm", "test"];

// The `/account` vocabulary exactly as the dispatcher accepts it.
const ACCOUNT_SUBS: &[(&str, &str)] = &[
    ("list", "Show all accounts"),
    ("show", "Show one account"),
    ("add", "Add an account (wizard asks for the id if omitted)"),
    ("edit", "Edit an account"),
    ("remove", "Remove an account (aliases: delete, rm)"),
    ("test", "Probe an account's endpoint"),
    ("import", "Import legacy profiles as accounts"),
];

/// Unfiltered candidate rows for one `(command, subcommand)` argument slot.
///
/// Filling the slot reads the disk (`accounts.toml`, or every profile and
/// its config), so `sync_palette` keeps the rows here and narrows them in
/// memory as the user types the partial argument. The cache is dropped
/// when the palette closes or the slot (command, subcommand, home, active
/// marker) changes.
struct ArgCandidateCache {
    key: (String, String, Option<PathBuf>, String),
    items: Vec<MenuItem<SlashCmd>>,
}

/// Profile subcommands whose next argument names an existing profile.
fn profile_arg_sub(sub: &str) -> bool {
    matches!(sub, "use" | "copy_as_new" | "edit" | "rename" | "mv" | "delete" | "rm")
}

/// Every candidate for `<command> <sub> ` before partial-prefix filtering.
/// This is the only place argument completion touches the filesystem.
fn slot_candidates(command: &str, sub: &str, home: Option<&std::path::Path>, active: &str) -> Vec<MenuItem<SlashCmd>> {
    if command == "/account" {
        // Read the map keys only; skip all account fields, including inline
        // credential values. Never resolve credentials or refresh discovery.
        #[derive(serde::Deserialize)]
        struct AccountIds {
            #[serde(default)]
            accounts: std::collections::BTreeMap<String, serde::de::IgnoredAny>,
        }
        return home
            .and_then(|h| std::fs::read_to_string(h.join(crate::account::FILE_NAME)).ok())
            .and_then(|body| toml::from_str::<AccountIds>(&body).ok())
            .into_iter()
            .flat_map(|ids| ids.accounts.into_keys())
            .filter(|id| crate::account::validate_id(id).is_ok())
            .map(|id| {
                let desc = if id == active { "active account" } else { "" };
                MenuItem::new(id, desc, SlashCmd::Account)
            })
            .collect();
    }
    let names = home.map(crate::profile::list_in).unwrap_or_else(|| vec![crate::profile::DEFAULT.into()]);
    names.into_iter().filter(|name| {
        (sub != "copy_as_new" || home.is_some_and(|h| crate::profile::config_path_in(h, name).is_file())) && (!matches!(sub, "delete" | "rm")
            || home.is_some_and(|h| check_profile_delete(h, name, active).is_ok()))
            // Only the first rename argument names an existing profile.
            && (!matches!(sub, "rename" | "mv") || name != crate::profile::DEFAULT)
    }).map(|name| {
        let model = match home.map(|home| crate::config::load_profile_config(&crate::profile::config_path_in(home, &name))) {
            Some(Ok(cfg)) => profile_model_label(&cfg),
            Some(Err(_)) => "config could not be loaded".into(),
            None => "not configured".into(),
        };
        let marker = if name == active { "active · " } else { "" };
        MenuItem::new(name, palette_desc(&format!("{marker}{}", agents_strip::sanitize(&model))), SlashCmd::Profile)
    }).collect()
}

/// Complete the final token only, never flags or free-form/multiline arguments.
/// Uncached form, for tests.
#[cfg(test)]
fn argument_candidates(line: &str, home: Option<&std::path::Path>, active: &str) -> Option<(String, Vec<MenuItem<SlashCmd>>)> {
    argument_candidates_cached(line, home, active, &mut None)
}

/// [`argument_candidates`] backed by `cache`: the disk is read once per
/// `(command, subcommand)` slot; each further keystroke filters in memory.
/// `/account` completes subcommands or existing local account IDs, never
/// credentials.
fn argument_candidates_cached(
    line: &str,
    home: Option<&std::path::Path>,
    active: &str,
    cache: &mut Option<ArgCandidateCache>,
) -> Option<(String, Vec<MenuItem<SlashCmd>>)> {
    let (command, rest) = line.split_once(char::is_whitespace)?;
    let (cmd, subs): (_, &[(&str, &str)]) = match command {
        "/account" => (SlashCmd::Account, ACCOUNT_SUBS),
        "/orchestrator" => (SlashCmd::Orchestrator, &[
            ("on", "Enable orchestrator mode"), ("off", "Disable orchestrator mode"),
        ]),
        "/profile" => (SlashCmd::Profile, &[
            ("use", "Switch profiles (no name opens the picker)"), ("show", "Show the active profile and routing"),
            ("list", "Show all profiles"), ("create", "Create a profile"),
            ("edit", "Edit a profile"), ("copy_as_new", "Copy a saved profile"), ("rename", "Rename a profile"),
            ("delete", "Delete a profile (asks for confirmation)"),
        ]),
        "/base" => (SlashCmd::Base, &[("migrate", "Move the global data directory (asks for confirmation)")]),
        "/feedback" => (SlashCmd::Feedback, &[
            ("on", "Turn feedback recording on (background reviews + decision history)"),
            ("off", "Turn feedback recording off (existing data kept)"),
            ("recent", "Show the latest ratings (with the model that did each task)"),
            ("models", "Per-model summary: [n | --since YYYY-MM-DD]"),
            ("revise", "Correct a rating: <id|agent-id> <verdict> [rationale]"),
        ]),
        "/backup" => (SlashCmd::Backup, &[
            ("export", "Write a timestamped encrypted backup in the current directory (asks for a password)"),
            ("import", "Compare, choose skip/merge/overwrite per group, then restore (asks for a password)"),
        ]),
        _ => return None,
    };
    // `/account` always answers (an empty list keeps its palette open so
    // Enter dispatches); other commands close the palette with no rows.
    let account = cmd == SlashCmd::Account;
    let rest = rest.trim_start();
    if let Some((sub, partial)) = rest.split_once(char::is_whitespace) {
        let partial = partial.trim_start();
        let prefix = format!("{command} {sub} ");
        let completes = match cmd {
            SlashCmd::Account => ACCOUNT_ID_SUBS.contains(&sub),
            SlashCmd::Profile => profile_arg_sub(sub),
            _ => false,
        };
        if !completes || partial.contains(char::is_whitespace) {
            *cache = None;
            return account.then_some((prefix, Vec::new()));
        }
        let key = (command.to_owned(), sub.to_owned(), home.map(|h| h.to_path_buf()), active.to_owned());
        if cache.as_ref().map_or(true, |c| c.key != key) {
            let items = slot_candidates(command, sub, home, active);
            *cache = Some(ArgCandidateCache { key, items });
        }
        let items: Vec<_> = cache.as_ref().map_or(&[][..], |c| &c.items[..]).iter()
            .filter(|item| item.label.starts_with(partial))
            .cloned()
            .collect();
        return (account || !items.is_empty()).then_some((prefix, items));
    }
    *cache = None;
    let items: Vec<_> = subs.iter()
        .filter(|(name, _)| {
            name.starts_with(rest)
                || (account && *name == "remove" && ["delete", "rm"].iter().any(|alias| alias.starts_with(rest)))
        })
        .map(|&(name, desc)| MenuItem::new(name, desc, cmd.clone()))
        .collect();
    (account || !items.is_empty()).then_some((format!("{command} "), items))
}

/// Sync palette state with the input buffer: open if the first line
/// starts with `/`, else close. Also refreshes the filter query. When
/// skills are loaded, their `/skill:<name>` entries are appended to
/// the built-in list — mirrors PI's autocomplete provider
/// (interactive-mode.ts:649-661).
fn sync_palette(app: &mut App) {
    if app.base_confirm.is_some() || app.profile_delete.is_some() || app.profile_wizard.is_some() || app.account_editor.is_some() || app.backup_prompt.is_some() || app.backup_import.is_some() || app.profile_editor.is_some() || app.profile_picker.is_some() || app.ask_user.is_some() {
        app.palette = None;
        app.palette_arg_prefix = None;
        app.palette_arg_cache = None;
        return;
    }
    // The palette was closed since the last sync (dispatch, Esc, a modal):
    // whatever it cached may be stale now, e.g. after `/account remove`.
    if app.palette.is_none() {
        app.palette_arg_cache = None;
    }
    let full = app.input.as_string();
    let first_line = slash_line(&full);
    // A filesystem path is not a command. `slash_line` trims, so the
    // pasted line `␣/tmp/nexusterm-paste-….png` used to read as a
    // `/tmp/…` command here: the palette opened with filter
    // `tmp/…png`, showed "(no matches)", and — the worse half — the
    // open overlay squeezed the input box to one row that rendered
    // only the LAST wrapped segment (`…3ce42b.png (line 1/1)`). The
    // buffer was intact; the display lied about what would be sent.
    // Gate on the same vocabulary `classify_submission` refuses on, so
    // the palette and dispatch can no longer disagree about what a
    // command looks like: the first token must be absent (bare `/`
    // while typing) or a name a command could actually have —
    // `looks_like_command_word` rejects `/` and `.`, i.e. every
    // filesystem path. `␣/sessions` (leading whitespace stays
    // meaningless) and `/image /tmp/x.png` (only the FIRST token is
    // judged) still open the palette.
    let first_token = first_line.strip_prefix('/').and_then(|r| r.split_whitespace().next());
    let command_shaped = first_token.map_or(true, looks_like_command_word);
    if let Some((prefix, items)) = (first_line.starts_with('/') && command_shaped && !full.contains('\n'))
        .then(|| {
            let active = if first_token == Some("account") {
                app.account_id.clone()
            } else {
                crate::profile::current()
            };
            argument_candidates_cached(first_line, crate::paths::nanopi_home().as_deref(), &active, &mut app.palette_arg_cache)
        })
        .flatten()
    {
        app.palette = Some(MenuState::new(items));
        app.palette_arg_prefix = Some(prefix);
    } else if let Some(after_slash) = first_line.strip_prefix('/') {
        if !command_shaped {
            // Not command-shaped at all (first token is a path): close
            // any palette a previous state left open instead of
            // filtering it down to "(no matches)".
            app.palette = None;
            app.palette_arg_prefix = None;
            app.palette_arg_cache = None;
        } else {
            if app.palette_arg_prefix.take().is_some() || app.palette.is_none() {
                app.palette = Some(MenuState::new(palette_items(app)));
            }
            if let Some(m) = app.palette.as_mut() {
                m.set_filter(after_slash.split_whitespace().next().unwrap_or(""));
            }
        }
    } else {
        app.palette = None;
        app.palette_arg_prefix = None;
        app.palette_arg_cache = None;
    }
}

/// `/agents` usage line, shown on any bad/missing argument (T-02-19:
/// strict parse, anything unrecognized deletes and stops nothing).
const AGENTS_USAGE: &str = "Usage: /agents | /agents <id> | \
/agents list | /agents close | /agents stop <id|name-prefix|all> | /agents continue <id|name> [message] | \
/agents merge <id|name> | /agents resolve <id|name> | /agents clean [--older <days> | --keep <n>]";

/// `/sessions` usage line, shown on any bad argument (strict parse:
/// anything unrecognized deletes nothing).
const SESSIONS_USAGE: &str = "Usage: /sessions [list] | /sessions clean [--older-than <N>d] [--all-but-active]";

/// What `/sessions clean` should delete. Protected sessions (current,
/// active, named, modified in the last hour) are kept in every mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionsClean {
    /// No flags: the configured `[session]` policy.
    Policy,
    /// `--older-than <N>d`: unmodified for at least N days.
    OlderThanDays(u64),
    /// `--all-but-active`: every unprotected session.
    AllButActive,
}

/// A parsed `/sessions` command.
#[derive(Debug, PartialEq, Eq)]
enum SessionsCmd {
    List,
    Clean(SessionsClean),
}

/// Parse the argument string after `/sessions`. Accepted: nothing or
/// `list`; `clean`; `clean --older-than <N>d` (the `d` is optional, and
/// `--older-than=<N>d` works too); `clean --all-but-active`. The two
/// flags are mutually exclusive. Anything else is `Err(SESSIONS_USAGE)`.
fn parse_sessions_args(arg: &str) -> Result<SessionsCmd, String> {
    let usage = || SESSIONS_USAGE.to_string();
    let mut parts = arg.split_whitespace();
    match parts.next() {
        None | Some("list") | Some("ls") => match parts.next() {
            None => Ok(SessionsCmd::List),
            Some(_) => Err(usage()),
        },
        Some("clean") => {
            let mut mode = SessionsClean::Policy;
            while let Some(flag) = parts.next() {
                if mode != SessionsClean::Policy {
                    return Err(usage());
                }
                let days = |v: Option<&str>| -> Result<u64, String> {
                    let v = v.ok_or_else(usage)?;
                    let v = v.strip_suffix('d').unwrap_or(v);
                    v.parse::<u64>().map_err(|_| usage())
                };
                mode = match flag {
                    "--all-but-active" => SessionsClean::AllButActive,
                    "--older-than" => SessionsClean::OlderThanDays(days(parts.next())?),
                    f => match f.strip_prefix("--older-than=") {
                        Some(v) => SessionsClean::OlderThanDays(days(Some(v))?),
                        None => return Err(usage()),
                    },
                };
            }
            Ok(SessionsCmd::Clean(mode))
        }
        _ => Err(usage()),
    }
}

/// What `/agents continue <agent>` says when no message is given.
const CONTINUE_DEFAULT: &str = "Continue from where you stopped: finish the remaining work of your task, then write your report.";

/// What `/agents stop` was asked to stop.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AgentStopTarget {
    /// Every live agent.
    All,
    /// An agent id (`a3`) or a prefix of an agent's name.
    Query(String),
}

/// A parsed `/agents` command.
#[derive(Debug, PartialEq, Eq)]
enum AgentsCmd {
    /// Bare `/agents`: the interactive picker.
    Pick,
    /// `/agents list`: the non-interactive text listing.
    List,
    /// `/agents <id>`: open the panel.
    Panel(String),
    Stop(AgentStopTarget),
    Clean(crate::archive::CleanMode),
    /// `/agents close`: close the live panel.
    Close,
    /// `/agents continue <agent> [message]`: continue an agent that ended
    /// (a limit, a failure, done) with its context, or add the message
    /// to the brief of one still running.
    Continue { query: String, message: Option<String> },
    /// `/agents merge <agent>`: retry a kept worktree's merge now (M5).
    Merge(String),
    /// `/agents resolve <agent>`: dispatch a conflict-fix agent (M5).
    Resolve(String),
}

/// Parse the argument string after `/agents` (D-10, ARC-05). Accepted:
/// nothing (the picker); `list`; a bare agent id
/// (`a3`, which no subcommand can be mistaken for); `stop <id|name-prefix|all>`; `clean`,
/// `clean --older <u64>` and `clean --keep <usize>`. Anything else
/// (including a non-numeric or trailing-garbage value) is
/// `Err(AGENTS_USAGE)` and does nothing.
fn parse_agents_args(arg: &str) -> Result<AgentsCmd, String> {
    let mut parts = arg.trim().split_whitespace();
    match parts.next() {
        None => Ok(AgentsCmd::Pick),
        Some(id) if looks_like_agent_id(&id.to_lowercase()) => match parts.next() {
            None => Ok(AgentsCmd::Panel(id.to_lowercase())),
            Some(_) => Err(AGENTS_USAGE.to_string()),
        },
        Some("close") => match parts.next() {
            None => Ok(AgentsCmd::Close),
            Some(_) => Err(AGENTS_USAGE.to_string()),
        },
        Some("continue") | Some("resume") => match parts.next() {
            None => Err(AGENTS_USAGE.to_string()),
            Some(query) => {
                let message = parts.collect::<Vec<_>>().join(" ");
                Ok(AgentsCmd::Continue {
                    query: query.to_string(),
                    message: (!message.trim().is_empty()).then_some(message),
                })
            }
        },
        Some(sub @ ("merge" | "resolve")) => match (parts.next(), parts.next()) {
            (Some(q), None) if sub == "merge" => Ok(AgentsCmd::Merge(q.to_string())),
            (Some(q), None) => Ok(AgentsCmd::Resolve(q.to_string())),
            _ => Err(AGENTS_USAGE.to_string()),
        },
        Some("list") => match parts.next() {
            None => Ok(AgentsCmd::List),
            Some(_) => Err(AGENTS_USAGE.to_string()),
        },
        Some("stop") => {
            // A name prefix may contain spaces, so the whole remainder is the query.
            let query = parts.collect::<Vec<_>>().join(" ");
            if query.is_empty() {
                Err(AGENTS_USAGE.to_string())
            } else if query.eq_ignore_ascii_case("all") {
                Ok(AgentsCmd::Stop(AgentStopTarget::All))
            } else {
                Ok(AgentsCmd::Stop(AgentStopTarget::Query(query)))
            }
        }
        Some("clean") => match parts.next() {
            None => Ok(AgentsCmd::Clean(crate::archive::CleanMode::AllButCurrent)),
            Some("--older") => {
                let days = parts
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .ok_or_else(|| AGENTS_USAGE.to_string())?;
                if parts.next().is_some() {
                    return Err(AGENTS_USAGE.to_string());
                }
                Ok(AgentsCmd::Clean(crate::archive::CleanMode::OlderThanDays(days)))
            }
            Some("--keep") => {
                let n = parts
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                    .ok_or_else(|| AGENTS_USAGE.to_string())?;
                if parts.next().is_some() {
                    return Err(AGENTS_USAGE.to_string());
                }
                Ok(AgentsCmd::Clean(crate::archive::CleanMode::KeepRecent(n)))
            }
            _ => Err(AGENTS_USAGE.to_string()),
        },
        _ => Err(AGENTS_USAGE.to_string()),
    }
}

/// `a` followed by digits: the shape of a registry agent id.
fn looks_like_agent_id(q: &str) -> bool {
    agent_detail::is_agent_id(q)
}

/// What a name query matches: the agent's role (its agent name, or the
/// inline role) or its label, case-insensitively, as a prefix.
fn agent_name_matches(info: &agents_strip::AgentInfo, query: &str) -> bool {
    let q = query.to_lowercase();
    info.role.iter().chain(std::iter::once(&info.description)).any(|n| {
        let n = n.trim().to_lowercase();
        !n.is_empty() && n.starts_with(&q)
    })
}

/// Resolve a `/agents stop <query>` query to one agent id (pure). An id
/// is taken as is, and the registry says whether it exists or is already
/// over. A name must pick exactly one live agent: stopping is not
/// undoable, so an ambiguous prefix stops nothing and lists the ids.
fn resolve_agent_query(query: &str, agents: &[agents_strip::AgentInfo]) -> Result<String, String> {
    let q = query.trim();
    if looks_like_agent_id(&q.to_lowercase()) {
        return Ok(q.to_lowercase());
    }
    // The view holds the live agents only (the strip drops a finished one
    // on the next tick), so a name can only ever pick a live agent.
    let matching: Vec<&agents_strip::AgentInfo> = agents
        .iter()
        .filter(|a| !a.state.is_terminal() && agent_name_matches(a, q))
        .collect();
    match matching.as_slice() {
        [one] => Ok(one.id.clone()),
        [] => Err(format!("no running agent matches {q:?} (/agents lists them)")),
        many => Err(format!(
            "{q:?} matches {} running agents ({}): give an id, or use `all`",
            many.len(),
            many.iter().map(|a| a.id.as_str()).collect::<Vec<_>>().join(", "),
        )),
    }
}

/// One line of `/agents stop` output: the text and whether it is an error.
#[derive(Debug, PartialEq, Eq)]
struct AgentsOut {
    text: String,
    is_error: bool,
}

/// Carry out `/agents stop` against `reg` (`agents` is the strip's
/// view, which knows the agents' names). Stops only what was asked
/// for and says what happened, in-band: an unknown or finished id is a
/// message, not a failure. Never touches a turn.
fn stop_agents(
    reg: &crate::agent_registry::AgentRegistry,
    agents: &[agents_strip::AgentInfo],
    target: &AgentStopTarget,
) -> Vec<AgentsOut> {
    let out = |text: String, is_error: bool| AgentsOut { text, is_error };
    let ids = match target {
        AgentStopTarget::All => {
            let stopped = reg.stop_all();
            return if stopped.is_empty() {
                vec![out("no running agents to stop".into(), true)]
            } else {
                vec![out(format!("stopped {}", stopped.join(", ")), false)]
            };
        }
        AgentStopTarget::Query(q) => match resolve_agent_query(q, agents) {
            Ok(id) => vec![id],
            Err(e) => return vec![out(e, true)],
        },
    };
    ids.into_iter()
        .map(|id| match reg.stop(&id) {
            Ok(()) => out(format!("stopped {id}"), false),
            Err(e) => out(e, true),
        })
        .collect()
}

/// The bare `/agents` picker over every agent of this run, finished ones
/// included (pure over `rows`; see [`open_agents_picker`] for the IO).
/// `None` when there is nothing to pick from.
fn build_agents_picker(rows: &[agent_detail::AgentRow]) -> Option<MenuState<String>> {
    if rows.is_empty() {
        return None;
    }
    let items = agent_detail::picker_items(rows)
        .into_iter()
        .map(|(label, desc, id)| MenuItem::new(label, desc, id))
        .collect();
    // Typing filters; Enter on no match does nothing (the list is closed).
    Some(MenuState::new(items).with_filter_only())
}

/// Bare `/agents`: read the registry (a snapshot, plus the head of each
/// agent's brief to name it) and build the picker, or say in one line why
/// there is none. Never blocks on an agent and never writes.
fn open_agents_picker(
    reg: Option<&crate::agent_registry::AgentRegistry>,
    now: std::time::Instant,
) -> Result<MenuState<String>, String> {
    let Some(reg) = reg else {
        return Err("no agent registry in this session".to_string());
    };
    let rows = agent_detail::collect_rows(&reg.snapshot(), now);
    build_agents_picker(&rows).ok_or_else(|| "no agents in this session".to_string())
}

// ── Dream ──────────────────────────────────────────────────────────

/// One change Dream made, as its log records it, taken apart for
/// display: `(icon, verb, colour, entry id, detail)`. `None` for lines
/// that are not a change (summaries, skips, budget notes).
fn dream_change(line: &str) -> Option<(&'static str, &'static str, Color, String, String)> {
    let id_of = |rest: &str| -> Option<(String, String)> {
        let rest = rest.strip_prefix('`')?;
        let (id, after) = rest.split_once('`')?;
        Some((id.to_string(), after.to_string()))
    };
    let (icon, verb, colour, rest) = if let Some(r) = line.strip_prefix("created ") {
        ("+", "created", Color::Green, r)
    } else if let Some(r) = line.strip_prefix("merged new evidence into ") {
        ("~", "merged", Color::Cyan, r)
    } else if let Some(r) = line.strip_prefix("marked ") {
        ("!", "review", Color::Yellow, r)
    } else if let Some(r) = line.strip_prefix("archived ") {
        ("▫", "archived", Color::Gray, r)
    } else if let Some(r) = line.strip_prefix("forgot ") {
        ("−", "forgot", Color::Red, r)
    } else if let Some(r) = line.strip_prefix("unpinned ") {
        ("↓", "unpinned", Color::Gray, r)
    } else if let Some(r) = line.strip_prefix("pinned ") {
        ("↑", "pinned", Color::Magenta, r)
    } else {
        return None;
    };
    let (id, after) = id_of(rest)?;
    // `(troubleshooting): reason`, ` needs review: reason`, `: reason`.
    let after = after.trim_start();
    let detail = if let Some(r) = after.strip_prefix('(') {
        match r.split_once("):") {
            Some((kind, why)) => format!("{kind} · {}", why.trim()),
            None => after.to_string(),
        }
    } else {
        after
            .split_once(':')
            .map(|(_, why)| why.trim().to_string())
            .unwrap_or_else(|| after.to_string())
    };
    Some((icon, verb, colour, id, detail))
}

/// A change as one aligned row: `  + created   <id>   <kind · reason>`.
fn dream_change_line(line: &str, id_width: usize, width: usize) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    let Some((icon, verb, colour, id, detail)) = dream_change(line) else {
        return Line::from(Span::styled(format!("  {}", agents_strip::sanitize(line)), dim));
    };
    let id = agents_strip::truncate_to_width(&agents_strip::sanitize(&id), id_width);
    let pad = " ".repeat(id_width.saturating_sub(agents_strip::display_width(&id)));
    let used = 2 + 2 + 9 + id_width + 3;
    let detail = agents_strip::truncate_to_width(&agents_strip::sanitize(&detail), width.saturating_sub(used + 1).max(10));
    Line::from(vec![
        Span::raw("  "),
        Span::styled(format!("{icon} "), Style::default().fg(colour).add_modifier(Modifier::BOLD)),
        Span::styled(format!("{verb:<9}"), Style::default().fg(colour)),
        Span::styled(format!("{id}{pad}"), Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(format!("   {detail}"), Style::default().fg(Color::Gray)),
    ])
}

fn dream_id_width<'a>(lines: impl Iterator<Item = &'a str>) -> usize {
    lines
        .filter_map(dream_change)
        .map(|(_, _, _, id, _)| agents_strip::display_width(&id))
        .max()
        .unwrap_or(0)
        .min(44)
}

/// The block printed when a Dream run finishes: a headline with the
/// time and counts, a row per change, the model's summary, and where
/// to look for more.
fn dream_report_lines(r: &crate::memory::DreamReport, width: usize) -> Vec<Line<'static>> {
    let dim = Style::default().fg(Color::DarkGray);
    let mut out = vec![Line::from(vec![
        Span::styled("◆ ", Style::default().fg(Color::Magenta).add_modifier(Modifier::BOLD)),
        Span::styled("Dream finished", Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(
            format!(
                " · {} · {} → {} · {}",
                crate::mode::compact_bar::fmt_elapsed(r.elapsed),
                if r.notes_processed == 1 { "1 note".to_string() } else { format!("{} notes", r.notes_processed) },
                if r.changes.len() == 1 { "1 change".to_string() } else { format!("{} changes", r.changes.len()) },
                if r.range == "unprocessed notes" { r.model.clone() } else { format!("{} · {}", r.range, r.model) }
            ),
            dim,
        ),
    ])];
    let id_width = dream_id_width(r.changes.iter().map(String::as_str));
    for change in &r.changes {
        out.push(dream_change_line(change, id_width, width));
    }
    if r.changes.is_empty() {
        out.push(Line::from(Span::styled("  no changes: nothing new worth keeping", dim)));
    }
    for summary in &r.summaries {
        out.push(Line::from(Span::styled(
            format!("  “{}”", agents_strip::truncate_to_width(&agents_strip::sanitize(summary), width.saturating_sub(6))),
            Style::default().fg(Color::Gray).add_modifier(Modifier::ITALIC),
        )));
    }
    let mut tail = format!("  ↳ {} pending", r.pending);
    if r.withheld > 0 {
        tail.push_str(&format!(" · {} withheld by disclosure", r.withheld));
    }
    tail.push_str(" · /dream log for details");
    out.push(Line::from(Span::styled(tail, dim)));
    out
}

/// A failed or stopped run: its reason first, then the summary line.
fn dream_failure_lines(e: &str) -> Vec<Line<'static>> {
    let mut lines = e.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>();
    let reason = if lines.len() > 1 { lines.pop() } else { None };
    let mut out = vec![Line::from(vec![
        Span::styled("◆ ", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
        Span::styled("Dream stopped", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
        Span::styled(
            format!(" · {}", agents_strip::sanitize(reason.unwrap_or(lines.first().copied().unwrap_or("unknown error")))),
            Style::default().fg(Color::Red),
        ),
    ])];
    if reason.is_some() {
        for l in lines {
            out.push(Line::from(Span::styled(format!("  {}", agents_strip::sanitize(l)), Style::default().fg(Color::DarkGray))));
        }
    }
    out.push(Line::from(Span::styled("  ↳ progress so far is kept · /dream log for details", Style::default().fg(Color::DarkGray))));
    out
}

/// `/dream status` and `/dream log` with structure: status labels in
/// colour and details dim beneath them; log run headings as `◆` lines
/// and each change as an aligned, coloured row.
fn dream_text_lines(text: &str, width: usize) -> Vec<Line<'static>> {
    let label_w = crate::memory::DREAM_STATUS_LABEL;
    let id_width = dream_id_width(text.lines().filter_map(|l| l.trim_start().strip_prefix("- ")));
    let dim = Style::default().fg(Color::DarkGray);
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = agents_strip::sanitize(raw);
        if let Some(head) = line.strip_prefix("## ") {
            if !out.is_empty() {
                out.push(Line::from(""));
            }
            let (title, rest) = head.split_once(" · ").unwrap_or((head, ""));
            out.push(Line::from(vec![
                Span::styled("◆ ", Style::default().fg(Color::Magenta).add_modifier(Modifier::BOLD)),
                Span::styled(title.to_string(), Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(if rest.is_empty() { String::new() } else { format!(" · {rest}") }, dim),
            ]));
        } else if let Some(change) = line.trim_start().strip_prefix("- ") {
            if let Some(summary) = change.strip_prefix("summary: ") {
                out.push(Line::from(Span::styled(
                    format!("  “{summary}”"),
                    Style::default().fg(Color::Gray).add_modifier(Modifier::ITALIC),
                )));
            } else {
                out.push(dream_change_line(change, id_width, width));
            }
        } else if line.chars().next().is_some_and(|c| !c.is_whitespace()) && line.len() > label_w {
            let (label, value) = line.split_at(line.char_indices().nth(label_w).map_or(line.len(), |(i, _)| i));
            out.push(Line::from(vec![
                Span::styled(label.to_string(), Style::default().fg(Color::Magenta).add_modifier(Modifier::BOLD)),
                Span::raw(value.to_string()),
            ]));
        } else if line.trim().is_empty() {
            out.push(Line::from(""));
        } else {
            out.push(Line::from(Span::styled(line, dim)));
        }
    }
    out
}

/// Small status blocks for slash-command scrollback. Align short values,
/// but give long paths, IDs and diagnostics a full row (no truncation).
/// `insert_line` supplies the same grapheme-aware wrapping as chat.
struct StatusBlock {
    lines: Vec<Line<'static>>,
    width: usize,
    label_width: usize,
    field_indent: usize,
}

const STATUS_DIM: Style = Style::new().fg(Color::DarkGray);

impl StatusBlock {
    fn new(title: &'static str, width: usize, label_width: usize) -> Self {
        let bold = Style::new().add_modifier(Modifier::BOLD);
        Self {
            lines: vec![Line::from(vec![
                Span::styled("◆ ", bold.fg(Color::Magenta)),
                Span::styled(title, bold),
            ])],
            ..Self::indented(width, label_width, 2)
        }
    }

    fn indented(width: usize, label_width: usize, field_indent: usize) -> Self {
        Self { lines: Vec::new(), width, label_width, field_indent }
    }

    fn field(&mut self, label: &'static str, value: impl AsRef<str>) {
        self.field_styled(label, value.as_ref(), Style::default());
    }

    fn muted(&mut self, label: &'static str, value: &str) {
        self.field_styled(label, value, STATUS_DIM);
    }

    fn field_styled(&mut self, label: &'static str, value: &str, style: Style) {
        let value = agents_strip::sanitize(value);
        let label_width = self.label_width.max(label.len());
        let inline = label_width + self.field_indent + 2 + agents_strip::display_width(&value) <= self.width;
        let mut spans = vec![self.indent(self.field_indent), Span::styled(
            format!("{label}:"), Style::new().fg(Color::Magenta),
        )];
        if inline {
            spans.push(Span::raw(" ".repeat(label_width - label.len() + 1)));
            spans.push(Span::styled(value, style));
            self.lines.push(Line::from(spans));
        } else {
            self.lines.push(Line::from(spans));
            self.row(self.field_indent + 2, &value, style);
        }
    }

    fn group(&mut self, title: &'static str) {
        self.lines.push(Line::from(vec![self.indent(2), Span::styled(
            title, Style::new().fg(Color::Magenta),
        )]));
    }

    // Drop padding rather than splitting a value that fits on its own.
    fn row(&mut self, indent: usize, text: &str, style: Style) {
        let text = agents_strip::sanitize(text);
        let text_width = agents_strip::display_width(&text);
        let indent = if text_width <= self.width {
            indent.min(self.width - text_width)
        } else {
            indent.min(self.width.saturating_sub(16))
        };
        self.lines.push(Line::from(vec![Span::raw(" ".repeat(indent)), Span::styled(text, style)]));
    }

    fn indent(&self, columns: usize) -> Span<'static> {
        Span::raw(" ".repeat(columns.min(self.width.saturating_sub(12))))
    }
}

fn status_width(term: &Term) -> usize {
    usize::from(term.size().map(|r| r.width).unwrap_or(80).max(1))
}

fn print_status(term: &mut Term, lines: Vec<Line<'static>>) -> Result<()> {
    for line in lines {
        insert_line(term, line)?;
    }
    Ok(())
}

fn sessions_status_lines(summary: &crate::session_gc::SessionSummary, rows: Vec<String>, width: usize) -> Vec<Line<'static>> {
    let mut block = StatusBlock::new("Sessions", width, 9);
    block.field("Stored", format!("{} · {}", summary.count, crate::archive::format_bytes(summary.total_bytes)));
    block.field("Protected", summary.protected.to_string());
    block.muted("Policy", &format!("keep {}, cap {}", summary.keep, summary.cap));
    if rows.is_empty() {
        block.row(2, "No sessions on this machine yet.", STATUS_DIM);
    } else {
        block.group("Session list");
        for row in rows {
            block.row(4, &row, Style::default());
        }
    }
    block.lines
}

fn memory_status_lines(status: &crate::memory::MemoryStatus, width: usize) -> Vec<Line<'static>> {
    let mut block = StatusBlock::new("Memory", width, 11);
    block.field("Entries", format!("{} active · {} archived · {} in trash", status.active, status.archived, status.trash));
    block.field("Disclosure", if status.full_disclosure { "full for this endpoint" } else { "general for this endpoint" });
    block.field("Daily notes", format!("{} waiting for /dream", status.pending_notes));
    block.muted("Store", &status.root.to_string_lossy());
    if status.recent.is_empty() {
        block.row(2, "No library entries yet — ask nanopi to remember something, or run /dream.", STATUS_DIM);
    } else {
        block.group(if status.active > status.recent.len() { "Recent entries (latest 30)" } else { "Recent entries" });
        for row in &status.recent {
            block.row(4, row, Style::default());
        }
    }
    block.lines
}

/// `/usage`'s main-model section: every account/model the main agent used
/// this run, repeated segments summed. Cache hit is hits over the input of
/// reporting calls, so it is never an average of per-segment percentages.
fn main_usage_status_lines(endpoints: &[crate::event::EndpointUsage], width: usize) -> Vec<Line<'static>> {
    let mut block = StatusBlock::new("Main model usage", width, 10);
    let used: Vec<_> = endpoints.iter()
        .filter(|e| e.usage.input_tokens > 0 || e.usage.output_tokens > 0 || e.usage.cache_sample.is_some())
        .collect();
    if used.is_empty() {
        block.row(2, "No main-model usage recorded for this run.", STATUS_DIM);
        return block.lines;
    }
    block.group("By account and model");
    for e in used {
        let u = &e.usage;
        let label = agents_strip::sanitize(&crate::worker_routing::model_label(&e.account, &e.model));
        block.row(4, &label, Style::new().add_modifier(Modifier::BOLD));
        let cache = crate::render::status_line::cache_hit_percent(u)
            .map_or_else(|| "cache hit n/a".to_string(), |pct| format!("cache hit {pct:.1}%"));
        block.row(6, &format!(
            "input {} · output {} · cache read {} · cache write {} · {cache}",
            u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_write_tokens,
        ), STATUS_DIM);
    }
    block.lines
}

fn worker_usage_status_lines(usage: Option<&crate::agent_registry::WorkerUsage>, width: usize) -> Vec<Line<'static>> {
    let mut block = StatusBlock::new("Worker usage", width, 10);
    let Some(usage) = usage else {
        block.row(2, "No worker usage recorded for this run.", STATUS_DIM);
        return block.lines;
    };
    block.field("Total", format!("{} tokens", usage.total));
    block.field("Run budget", usage.run_remaining.map_or_else(|| "unlimited".into(), |n| format!("{n} tokens remaining")));
    block.row(2, "Total counts input (including cache) and output.", STATUS_DIM);
    let describe = |row: &crate::agent_registry::WorkerTokens| format!(
        "input {} · output {} · cache read {} · cache write {}",
        row.input, row.output, row.cache_read, row.cache_write,
    );
    if usage.accounts.is_empty() {
        block.row(2, "No worker usage recorded for this run.", STATUS_DIM);
    } else {
        block.group("By account and model");
        for account in &usage.accounts {
            block.row(4, &account.account, Style::new().add_modifier(Modifier::BOLD));
            block.row(6, &describe(&account.total), STATUS_DIM);
            for (model, tokens) in &account.models {
                block.row(6, model, Style::default());
                block.row(8, &describe(tokens), STATUS_DIM);
            }
        }
    }
    if !usage.model_remaining.is_empty() {
        block.group("Model budgets");
        for (id, n) in &usage.model_remaining {
            block.row(4, id, Style::default());
            block.row(6, &format!("{n} tokens remaining"), STATUS_DIM);
        }
    }
    block.lines
}

/// The decision service as shown in status: host (and model, if set) only, so URL
/// userinfo, paths or query strings never reach the screen.
fn decision_service_label(d: &crate::config::DecisionService) -> String {
    crate::mode::agents_strip::sanitize(&format!("SystemOne {} · timeout {} ms", d.display(), d.timeout().as_millis()))
}

/// Whether the decision key is available, naming only the variable.
fn decision_key_status(d: &crate::config::DecisionService) -> String {
    match d.key_env.as_deref().map(str::trim) {
        None => "no key configured (unauthenticated)".into(),
        Some(name) if std::env::var(name).is_ok_and(|v| !v.trim().is_empty()) => crate::mode::agents_strip::sanitize(&format!("key from ${name}")),
        Some(name) => crate::mode::agents_strip::sanitize(&format!("key ${name} is not set; Auto falls back to random")),
    }
}

fn orchestrator_mode(enabled: bool) -> &'static str {
    if enabled { "on" } else { "off" }
}

fn orchestrator_status_lines(enabled: bool, width: usize) -> Vec<Line<'static>> {
    let mut block = StatusBlock::new("Orchestrator", width, 4);
    block.field("Mode", orchestrator_mode(enabled));
    block.row(2, "/orchestrator on|off toggles it · /profile use|show for profiles and routing", STATUS_DIM);
    block.lines
}

fn orchestrator_toggle_lines(enabled: bool, width: usize) -> Vec<Line<'static>> {
    let mut block = StatusBlock::new("Orchestrator", width, 4);
    block.field("Mode", orchestrator_mode(enabled));
    block.row(2, "Takes effect from the next turn.", STATUS_DIM);
    block.lines
}

/// `/agents continue`: resolve the agent among this run's, then deliver
/// the message the way the `send_message` tool does: a running agent
/// gets it in its brief, an ended one is continued with its context. The
/// lines to print say which happened (or why nothing did).
fn continue_agent(query: &str, message: Option<&str>, cwd: &std::path::Path) -> Vec<(String, Color)> {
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
        return vec![(format!("cannot continue {who}: {}", out.content), Color::Yellow)];
    }
    let delivered = serde_json::from_str::<serde_json::Value>(&out.content)
        .ok()
        .and_then(|v| v["delivered"].as_str().map(str::to_string));
    let mut lines = vec![match delivered.as_deref() {
        Some("amended") => (format!("✎ {who} is still running: your message was added to its brief"), Color::Cyan),
        _ => (format!("↻ {who} continues where it stopped, with its earlier context"), Color::Cyan),
    }];
    lines.push((format!("  {}", agents_strip::truncate_to_width(&agents_strip::sanitize(message), 200)), Color::DarkGray));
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
fn merge_or_resolve_agent(query: &str, resolve: bool) -> (String, Color) {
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
        let line = crate::tool::agent::merge_agent_now(&reg2, &id2).unwrap_or_else(|e| format!("cannot merge: {e}"));
        reg2.push_entry(format!("[agent {id2} worktree, /agents merge] {line}"));
    });
    (format!("⇢ merging {id}'s worktree (verify first, if configured); the outcome follows"), Color::Cyan)
}

/// Resolve a query over
/// every agent of the run and render its card for `width` columns. `Err`
/// is the one in-band line to print instead (unknown id, ambiguous name).
/// Read-only.
#[allow(dead_code)]
fn show_agent(
    reg: Option<&crate::agent_registry::AgentRegistry>,
    query: &str,
    width: usize,
    now: std::time::Instant,
) -> Result<(crate::agent_registry::AgentState, Vec<agent_detail::CardLine>), String> {
    let Some(reg) = reg else {
        return Err("no agent registry in this session".to_string());
    };
    let snapshot = reg.snapshot();
    let rows = agent_detail::collect_rows(&snapshot, now);
    let id = agent_detail::resolve_agent(query, &rows)?;
    let entry = snapshot
        .iter()
        .find(|e| e.id == id)
        .ok_or_else(|| format!("no agent {id} in this session"))?;
    let card = agent_detail::load_card(entry, now);
    Ok((entry.state, agent_detail::render_card(&card, width)))
}

/// How a card line is drawn.
#[allow(dead_code)]
fn card_line_style(kind: agent_detail::LineKind, state: crate::agent_registry::AgentState) -> Style {
    use agent_detail::LineKind::*;
    use crate::agent_registry::AgentState as S;
    match kind {
        Header => {
            let colour = match state {
                S::Running => Color::Cyan,
                S::Failed => Color::Red,
                S::Completed => Color::Green,
                _ => Color::DarkGray,
            };
            Style::default().fg(colour).add_modifier(Modifier::BOLD)
        }
        Section => Style::default().fg(Color::Indexed(108)),
        Body => Style::default(),
        Dim | Path => Style::default().fg(Color::DarkGray),
        Error => Style::default().fg(Color::Yellow),
    }
}

/// How many agents of this run are still going (queued or running).
fn live_agents(reg: Option<&crate::agent_registry::AgentRegistry>) -> usize {
    reg.map_or(0, |r| r.snapshot().iter().filter(|e| !e.state.is_terminal()).count())
}

/// Plural-aware "N agent(s)".
fn agents_phrase(n: usize) -> String {
    format!("{n} agent{}", if n == 1 { "" } else { "s" })
}

/// Esc / Ctrl-C during a turn: cancel the orchestrator's turn token and
/// nothing else. The registry is taken by shared reference and only read
/// (to tell the user what is still running): dispatched agents are
/// stopped by `/agents stop`, by the orchestrator's `stop_agent`, or by
/// quitting, never by interrupting the turn.
fn cancel_turn(
    app: &mut App,
    cancel: Option<&CancellationToken>,
    reg: Option<&crate::agent_registry::AgentRegistry>,
) {
    let Some(ct) = cancel else { return };
    crate::diagnostics::emit(
        crate::diagnostics::Metric::CancelRequested,
        crate::diagnostics::Label::None,
        crate::diagnostics::Numbers { items: Some(1), ..Default::default() },
    );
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

const BASE_USAGE: &str = "Usage: /base | /base migrate <directory>";

fn parse_base_args(arg: &str) -> KeyAction {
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

fn base_move_busy(app: &App, turn_active: bool) -> bool {
    turn_active || app.status == Status::Streaming || compacting(app)
        || app.summarize_task.is_some() || app.command_task.is_some()
        || app.dream_task.is_some() || app.goal_eval.is_some() || app.background_pending
        || live_agents(crate::agent_registry::global().as_deref()) > 0
}

const ORCHESTRATOR_USAGE: &str = "Usage: /orchestrator [on | off]";

const PROFILE_USAGE: &str =
    "Usage: /profile [use [name] | show | list | create <name> [--copy] | edit [name] | copy_as_new <source> <new> | rename <old> <new> | delete <name> [--yes]] (aliases: mv, rm)";

#[derive(Debug, Clone, PartialEq, Eq)]
enum ModelChoice {
    Named(crate::account::ModelRef),
    Current(String),
    Raw(String),
}

/// State of a `/profile create` wizard running inside the TUI.
struct ProfileWizard {
    name: String,
    flow: crate::wizard::Flow,
    target: crate::wizard::WizardTarget,
    account_home: Option<PathBuf>,
    /// The question currently shown in the status line.
    prompt: String,
}

struct ProfileDeleteConfirm {
    name: String,
    menu: MenuState<ProfileDeleteChoice>,
}

#[derive(Clone, Copy)]
enum ProfileDeleteChoice {
    Cancel,
    Delete,
}

/// A parsed `/profile` command.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProfileCmd {
    /// Bare `/profile` or `/profile list`.
    List,
    /// `/profile use [name]`: switch now; no name opens the picker.
    Use(Option<String>),
    /// `/profile show`: the active profile and its effective routing.
    Show,
    /// `/profile create <name>`: run the setup wizard for a new profile.
    /// With `--copy`, copy the active profile's config instead.
    Create { name: String, copy: bool },
    CopyAsNew { source: String, name: String },
    /// `/profile rename <old> <new>` (alias `mv`).
    Rename { old: String, new: String },
    Edit(Option<String>),
    Delete { name: String, confirmed: bool },
}

fn parse_profile_args(arg: &str) -> Result<ProfileCmd, String> {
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
        ["copy_as_new", source, name] => Ok(ProfileCmd::CopyAsNew { source: named(source)?, name: named(name)? }),
        ["rename" | "mv", old, new] => Ok(ProfileCmd::Rename { old: named(old)?, new: named(new)? }),
        ["use"] => Ok(ProfileCmd::Use(None)),
        ["use", name] => named(name).map(|n| ProfileCmd::Use(Some(n))),
        ["show"] => Ok(ProfileCmd::Show),
        ["edit"] => Ok(ProfileCmd::Edit(None)),
        ["edit", name] => named(name).map(|n| ProfileCmd::Edit(Some(n))),
        ["delete" | "rm", name] | ["delete" | "rm", name, "--yes"] => {
            named(name).map(|name| ProfileCmd::Delete { name, confirmed: words.len() == 3 })
        }
        _ => Err(PROFILE_USAGE.to_string()),
    }
}

/// `/orchestrator` only reports or toggles delegation: `None` = bare
/// (show the current mode), `Some(on)` = set it. Profile selection and
/// routing details live under `/profile use|show`.
fn parse_orchestrator_args(arg: &str) -> Result<Option<bool>, String> {
    match arg.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => Ok(None),
        ["on"] => Ok(Some(true)),
        ["off"] => Ok(Some(false)),
        ["use", ..] => Err("/orchestrator use was removed; switch profiles with /profile use [name].".into()),
        ["show", ..] => Err("/orchestrator show was removed; see routing with /profile show.".into()),
        _ => Err(ORCHESTRATOR_USAGE.into()),
    }
}

/// `/mcp` as styled transcript lines. The wording lives in
/// `mcp::report` (pure and tested); this only picks colours, matching
/// `/tools`: green heading, cyan names, dim detail.
fn mcp_report_lines(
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
                Style::default()
                    .fg(Color::Indexed(108))
                    .add_modifier(Modifier::BOLD),
            )]),
            R::Note(t) => Line::from(vec![Span::styled(t, dim)]),
            R::Warn(t) => Line::from(vec![Span::styled(t, Style::default().fg(Color::Yellow))]),
            R::Row { name, state, summary } => Line::from(vec![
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

fn dispatch_slash(cmd: SlashCmd, arg: String) -> KeyAction {
    match cmd {
        SlashCmd::Compact => KeyAction::Compact,
        SlashCmd::Quit => KeyAction::Exit,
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
        SlashCmd::Feedback => KeyAction::Feedback(arg),
        SlashCmd::Backup => KeyAction::Backup(arg),
        SlashCmd::NewSession => KeyAction::NewSession,
        SlashCmd::Resume => KeyAction::OpenResumePicker,
        SlashCmd::Fork => KeyAction::OpenForkPicker,
        SlashCmd::Hotkeys => KeyAction::ShowHotkeys,
        SlashCmd::ImageTest => KeyAction::ShowTestImage,
        SlashCmd::Image => KeyAction::ShowImage(arg),
        SlashCmd::ListSkills => KeyAction::ShowSkills,
        SlashCmd::ListTools => KeyAction::ShowTools,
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
        SlashCmd::Agents => match parse_agents_args(&arg) {
            Ok(AgentsCmd::Clean(mode)) => KeyAction::CleanAgents(mode),
            Ok(AgentsCmd::Stop(target)) => KeyAction::StopAgents(target),
            Ok(AgentsCmd::List) => KeyAction::ListAgents,
            Ok(AgentsCmd::Pick) => KeyAction::OpenAgentsPicker,
            Ok(AgentsCmd::Panel(id)) => KeyAction::OpenAgentPanel(id),
            Ok(AgentsCmd::Continue { query, message }) => KeyAction::ContinueAgent { query, message },
            Ok(AgentsCmd::Merge(q)) => KeyAction::MergeAgent(q),
            Ok(AgentsCmd::Resolve(q)) => KeyAction::ResolveAgent(q),
            Ok(AgentsCmd::Close) => KeyAction::CloseAgentPanel,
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
fn apply_orchestrator_mode(app: &mut App, agent: &mut Agent, on: bool) {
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
/// interactive main agent can have (someone is there to answer).
fn interactive_orchestrator_registry(app: &App) -> ToolRegistry {
    let mut r = crate::tool::ToolRegistry::orchestrator();
    r.add_ask_user(app.ask_user_tool.clone());
    r
}

/// Whether the turn about to start is driven by unattended automation:
/// a live (not paused) `/goal`, or a `/loop` iteration. A paused goal
/// waits for the user, and a plain chat turn between loop iterations
/// has the user at the keyboard, so both keep `ask_user`.
///
/// Milestone-2 hook: a preflight interview (interactive, read-only
/// preparation and goal acceptance/evidence agreement before `/goal`
/// starts; a lighter one for `/loop`) belongs BEFORE automation flips
/// this to true — i.e. in `handle_goal_cmd`/`handle_loop_cmd` before
/// the kickoff `StartTurn`, while `ask_user` is still available.
fn unattended_automation_turn(app: &App) -> bool {
    app.goal.as_ref().is_some_and(|g| g.paused.is_none()) || (app.loop_turn && app.loop_state.is_some())
}

/// Show or hide `ask_user` in the model's tool schemas for one turn.
/// The registry keeps the tool (so `/orchestrator` save/restore and
/// the system prompt stay as they are); only `context.tools`, what the
/// request declares, changes. Nothing happens without `ask_user`
/// registered, so non-orchestrator and print-mode agents are untouched.
fn set_ask_user_schema_visible(agent: &mut Agent, visible: bool) {
    const NAME: &str = "ask_user";
    let Some(tool) = agent.registry.get(NAME) else { return };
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
fn orchestrator_aware_base_prompt(agent: &Agent, orchestrator: bool) -> String {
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
        }
    }
    prompt
}

/// Outcome of attempting to flip `app.orchestrator`, pulled out as a pure
/// decision function so the CR-02 fix (refuse-when-busy) has a test seam
/// that does not require a `Term`/`agent_slot` (see the identical note on
/// `handle_reload`'s lack of one).
#[derive(Debug, PartialEq, Eq)]
enum OrchestratorToggleOutcome {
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
fn try_apply_orchestrator_toggle(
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

// ─────────────────────────────────────────────────────────────────────
// sudo confirmation (`crate::sudo`, `[sudo] mode = "ask"`)
// ─────────────────────────────────────────────────────────────────────

/// Called on every tick. Shows the next queued sudo request, or drops
/// the shown one if the tool call that asked has gone away (its turn
/// was cancelled). One request at a time; the rest wait in the queue.
fn poll_sudo_request(term: &mut Term, app: &mut App) -> Result<()> {
    if let Some(req) = &app.sudo_pending {
        if req.is_abandoned() {
            app.sudo_pending = None;
            app.status_note = None;
            insert_line(term, Line::from(Span::styled(
                "  sudo request withdrawn (the turn was cancelled)",
                Style::default().fg(Color::DarkGray),
            )))?;
        }
        return Ok(());
    }
    let Some(req) = crate::sudo::take_request() else { return Ok(()) };
    if req.is_abandoned() {
        return Ok(());
    }
    insert_line(term, Line::from(Span::styled(
        "⚠ sudo requested — this command will run as root:",
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    )))?;
    // Model-written text: strip control characters (escape sequences)
    // line by line, so a multi-line command keeps its shape.
    for line in req.command.lines() {
        insert_line(term, Line::from(Span::styled(
            format!("    {}", crate::mode::agents_strip::sanitize(line)),
            Style::default().fg(Color::Yellow),
        )))?;
    }
    insert_line(term, Line::from(Span::styled(
        "  allow?  y = run it   n / Esc / Enter = refuse",
        Style::default().fg(Color::Yellow),
    )))?;
    app.status_note = Some("sudo: allow? [y/N]".into());
    app.sudo_pending = Some(req);
    Ok(())
}

/// Key handling while a sudo request is shown. Returns `true` when the
/// key was consumed. Only `y` allows; refusing is the default. Ctrl-C
/// refuses AND falls through, so it still cancels the turn.
fn handle_sudo_key(term: &mut Term, app: &mut App, k: KeyEvent) -> Result<bool> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let Some(allow) = sudo_key_decision(k) else { return Ok(true) };
    if let Some(req) = app.sudo_pending.take() {
        req.answer(allow);
    }
    app.status_note = None;
    let (text, color) = if allow {
        ("  sudo allowed", Color::Green)
    } else {
        ("  sudo refused", Color::Red)
    };
    insert_line(term, Line::from(Span::styled(text, Style::default().fg(color))))?;
    Ok(!(ctrl && k.code == KeyCode::Char('c')))
}

/// The pure part of [`handle_sudo_key`]: `Some(true)` allow,
/// `Some(false)` refuse, `None` ignore (swallowed, nothing decided).
fn sudo_key_decision(k: KeyEvent) -> Option<bool> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    match k.code {
        KeyCode::Char('c') if ctrl => Some(false),
        KeyCode::Char('y') | KeyCode::Char('Y') if !ctrl => Some(true),
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Enter => Some(false),
        _ => None,
    }
}

// ─────────────────────────────────────────────────────────────────────
// ask_user (`crate::tool::ask_user`)
// ─────────────────────────────────────────────────────────────────────

/// An open `ask_user` overlay and the request it answers.
struct AskUserPrompt {
    view: crate::mode::ask_user::AskView,
    request: crate::tool::ask_user::AskUserRequest,
}

#[derive(Debug, PartialEq, Eq)]
enum AskUserTick {
    Nothing,
    Opened,
    Withdrawn,
}

/// The state half of [`poll_ask_user`]: close the overlay when the
/// asking tool call is gone (turn cancelled), otherwise open the next
/// request — but never over another prompt: a request waits in the
/// channel while a sudo question or another full-dock overlay is up.
fn ask_user_tick(app: &mut App) -> AskUserTick {
    if let Some(p) = &app.ask_user {
        if p.request.is_abandoned() {
            app.ask_user = None;
            return AskUserTick::Withdrawn;
        }
        return AskUserTick::Nothing;
    }
    if app.sudo_pending.is_some() || app.backup_import.is_some() || app.profile_editor.is_some() {
        return AskUserTick::Nothing;
    }
    while let Ok(request) = app.ask_user_rx.try_recv() {
        if request.is_abandoned() {
            continue;
        }
        if app.ask_user_tool.is_unattended() {
            // Defensive: the tool refuses before sending while
            // automation runs, but a request that slipped through must
            // never open a prompt nobody will answer.
            request.answer(crate::tool::ask_user::AskUserReply::Cancelled);
            continue;
        }
        let view = crate::mode::ask_user::AskView::new(request.questions.clone());
        app.ask_user = Some(AskUserPrompt { view, request });
        return AskUserTick::Opened;
    }
    AskUserTick::Nothing
}

/// Called on every tick; see [`ask_user_tick`].
fn poll_ask_user(term: &mut Term, app: &mut App) -> Result<()> {
    match ask_user_tick(app) {
        AskUserTick::Nothing => {}
        AskUserTick::Opened => redraw(term, app)?,
        AskUserTick::Withdrawn => {
            insert_line(term, Line::from(Span::styled(
                "  question withdrawn (the turn was cancelled)",
                Style::default().fg(Color::DarkGray),
            )))?;
            redraw(term, app)?;
        }
    }
    Ok(())
}

/// What a key did to the open overlay.
#[derive(Debug, PartialEq, Eq)]
enum AskUserKey {
    /// Handled; the overlay stays open.
    Consumed,
    /// The reply was sent and the overlay closed. `lines` go to
    /// scrollback; `pass_through` (Ctrl-C) lets the key also reach the
    /// normal handler so it still interrupts the turn.
    Closed { lines: Vec<String>, submitted: bool, pass_through: bool },
}

/// The state half of [`handle_ask_user_key`].
fn ask_user_key(app: &mut App, k: KeyEvent) -> AskUserKey {
    use crate::mode::ask_user::AskEvent;
    use crate::tool::ask_user::AskUserReply;
    let Some(p) = app.ask_user.as_mut() else { return AskUserKey::Consumed };
    let (reply, submitted) = match p.view.handle_key(k) {
        AskEvent::None => return AskUserKey::Consumed,
        AskEvent::Submit(answers) => (AskUserReply::Answered(answers), true),
        AskEvent::Cancel => (AskUserReply::Cancelled, false),
    };
    let Some(p) = app.ask_user.take() else { return AskUserKey::Consumed };
    let lines = p.view.transcript(submitted);
    p.request.answer(reply);
    let pass_through = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
    AskUserKey::Closed { lines, submitted, pass_through }
}

/// Key handling while the overlay is open: every key is consumed except
/// Ctrl-C, which cancels the question and falls through.
fn handle_ask_user_key(term: &mut Term, app: &mut App, k: KeyEvent) -> Result<bool> {
    match ask_user_key(app, k) {
        AskUserKey::Consumed => Ok(true),
        AskUserKey::Closed { lines, submitted, pass_through } => {
            let color = if submitted { Color::Green } else { Color::DarkGray };
            for l in lines {
                insert_line(term, Line::from(Span::styled(format!("  {l}"), Style::default().fg(color))))?;
            }
            Ok(!pass_through)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Task ratings (`crate::feedback`, `crate::mode::feedback_prompt`)
// ─────────────────────────────────────────────────────────────────────

/// The feedback switch only gates the background review pipeline
/// (`crate::review_pipeline`): wake it so a `/feedback on` resumes at once
/// (off is seen before the next item is taken). The tool set and prompt
/// never change with the switch.
fn sync_feedback_switch() {
    crate::review_pipeline::wake();
}

/// `/feedback` status lines.
fn feedback_status_lines() -> Vec<String> {
    let (on, source) = crate::feedback::switch_state();
    let count = match crate::feedback::ratings_count() {
        Ok(n) => n.to_string(),
        Err(e) => format!("? ({e})"),
    };
    let queue = match crate::feedback::queue_counts() {
        Ok(c) => c.summary(),
        Err(e) => format!("reviews: ? ({e})"),
    };
    vec![
        format!("feedback: {} ({})", if on { "on" } else { "off" }, source.as_str()),
        format!(
            "ratings: {count} · {queue} · store: {}",
            crate::feedback::db_path().map(|p| p.display().to_string()).unwrap_or_else(|| "(unavailable)".into())
        ),
        if on {
            "finished agents are reviewed in the background, one at a time; decision history is recorded".to_string()
        } else {
            "reviews paused (queued ones wait), decision history paused; existing data kept".to_string()
        },
        crate::mode::feedback_prompt::USAGE.to_string(),
    ]
}

/// `/feedback …`. Returns true when the on/off switch was changed, so the
/// caller rebuilds the live tool set and prompt.
fn handle_feedback_command(term: &mut Term, arg: &str) -> Result<bool> {
    use crate::mode::feedback_prompt::{self as fp, FeedbackCmd, ModelsScope};
    let mut toggled = false;
    let lines = match fp::parse_args(arg) {
        FeedbackCmd::Status => feedback_status_lines(),
        FeedbackCmd::Switch(on) => match crate::feedback::set_enabled(on) {
            Ok(()) => {
                toggled = true;
                let mut lines = vec![if on {
                    "feedback recording is now ON: background reviews and decision history resumed".to_string()
                } else {
                    "feedback recording is now OFF: background reviews and decision history paused; existing data kept".to_string()
                }];
                let (eff, source) = crate::feedback::switch_state();
                if eff != on && source == crate::feedback::SwitchSource::Env {
                    lines.push(format!(
                        "note: NANOPI_FEEDBACK overrides settings.toml; feedback stays {} in this session",
                        if eff { "on" } else { "off" }
                    ));
                }
                lines
            }
            Err(e) => vec![format!("feedback: cannot save settings.toml: {e}")],
        },
        FeedbackCmd::Recent(n) => match crate::feedback::Store::open_default().and_then(|s| s.recent(n)) {
            Ok(rows) => crate::feedback::format_recent(&rows),
            Err(e) => vec![format!("feedback: {e}")],
        },
        FeedbackCmd::Models(scope) => match crate::feedback::Store::open_default().and_then(|s| match &scope {
            ModelsScope::All => s.all(),
            ModelsScope::Last(n) => s.recent(*n),
            ModelsScope::Since(d) => s.all().map(|rows| crate::feedback::filter_since(rows, d)),
        }) {
            Ok(rows) => crate::feedback::format_model_summary(&crate::feedback::model_summary(&rows)),
            Err(e) => vec![format!("feedback: {e}")],
        },
        FeedbackCmd::Show(reference) => match crate::feedback::Store::open_default().and_then(|s| s.resolve(&reference)) {
            Ok(Some(r)) => {
                let met = crate::feedback::checklist_counts(r.checklist.as_deref())
                    .map(|(m, t)| format!(", {m}/{t} items met"))
                    .unwrap_or_default();
                vec![
                    format!(
                        "rating #{} ({}, \"{}\") is {} by {}{met}",
                        r.id,
                        r.model_label().unwrap_or_else(|| r.agent_id.clone()),
                        r.task_description,
                        r.verdict,
                        r.rater
                    ),
                    format!("to correct it: /feedback revise {} <solved|solved_with_regressions|not_solved|unsure> [rationale]", r.id),
                ]
            }
            Ok(None) => vec![format!("feedback: no rating matches `{reference}`")],
            Err(e) => vec![format!("feedback: {e}")],
        },
        FeedbackCmd::Revise { reference, verdict, rationale } => {
            let res = crate::feedback::Store::open_default().and_then(|mut s| {
                s.revise(&reference, verdict, rationale.as_deref(), crate::feedback::RATER_USER)
            });
            match res {
                Ok(r) => vec![format!(
                    "rating #{} ({}) revised → {} by user",
                    r.id,
                    r.model_label().unwrap_or_else(|| r.agent_id.clone()),
                    r.verdict
                )],
                Err(e) => vec![format!("feedback: {e}")],
            }
        }
        FeedbackCmd::Usage(msg) => vec![msg],
    };
    command_lines(term, lines)?;
    Ok(toggled)
}

// ─────────────────────────────────────────────────────────────────────
// Main event loop
// ─────────────────────────────────────────────────────────────────────

async fn run_app(
    term: &mut Term,
    app: &mut App,
    agent_slot: Arc<Mutex<Option<Agent>>>,
    exit_signals: &mut ExitSignals,
    discovery_refresh: &mut Option<tokio::task::JoinHandle<()>>,
) -> Result<i32> {
    let mut key_events = EventStream::new();
    // Diagnostics (no-ops unless enabled): stall watchdog heartbeats,
    // tick gaps and a once-a-second sample of the queue depths.
    let _diagnostics_tui = crate::diagnostics::tui_start();
    let mut diagnostics_tick = std::time::Instant::now();
    let mut diagnostics_sample = std::time::Instant::now();
    let mut ag_rx: Option<mpsc::Receiver<AgentEvent>> = None;
    let mut steer_tx_slot: Option<mpsc::Sender<SteerMessage>> = None;
    // A queue, not a slot: two messages can land in the dead window
    // between a turn ending and the completion handler running, and a
    // single slot silently kept only the second — after echoing both.
    let mut follow_up_slot: std::collections::VecDeque<String> =
        std::collections::VecDeque::new();
    // Background-agent reports (D-06) that could not be steered into a
    // live turn — kept here rather than dropped so the next idle pick
    // still finds them. Checked before a fresh `take_reports()` so an
    // earlier failed send is not overtaken by a later one.
    let mut agent_report_slot: std::collections::VecDeque<String> =
        std::collections::VecDeque::new();
    let mut turn_task: Option<tokio::task::JoinHandle<Result<String, String>>> = None;
    let mut cancel: Option<CancellationToken> = None;
    // 120ms ticker keeps the "Elapsed X.Xs" / spinner glyph moving
    // while nothing else is happening. First tick fires immediately;
    // set reset_missed so if the runtime is busy we don't queue up
    // stale ticks.
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(120));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut route_notices = crate::agent_registry::global().map(|reg| reg.subscribe_route_notices());

    // Initial dock draw.
    refresh_git_branch(app, std::time::Instant::now());
    redraw(term, app)?;

    loop {
        if app.should_exit {
            return Ok(0);
        }
        // Keep the real terminal row count current for the agents
        // strip's short-terminal check (D-08) — NOT the fixed
        // `DOCK_HEIGHT` inline viewport, which `term.size()` does not
        // report; this is the actual window size.
        if let Ok(sz) = term.size() {
            app.term_rows = sz.height;
        }

        crate::diagnostics::heartbeat();
        tokio::select! {
            // SIGTERM / SIGHUP: leave exactly as `/quit` does. Returning
            // here lands in the shutdown sequence in `run_tui_mode`; the
            // code becomes the process exit code (143 / 129).
            code = exit_signals.recv() => return Ok(code),
            _ = tick.tick() => {
                crate::diagnostics::ui_phase(crate::diagnostics::UiPhase::Tick);
                if crate::diagnostics::enabled() {
                    let now = std::time::Instant::now();
                    // The gap between ticks, not the cost of this block.
                    crate::diagnostics::observe_duration(
                        crate::diagnostics::Metric::TickGap,
                        now.duration_since(diagnostics_tick),
                    );
                    diagnostics_tick = now;
                    if now.duration_since(diagnostics_sample) >= std::time::Duration::from_secs(1) {
                        crate::diagnostics::emit(
                            crate::diagnostics::Metric::Queues,
                            crate::diagnostics::Label::None,
                            crate::diagnostics::Numbers {
                                event_depth: Some(ag_rx.as_ref().map_or(0, |r| r.len()) as u64),
                                steer_depth: Some(steer_tx_slot.as_ref().map_or(0, |t| t.max_capacity() - t.capacity()) as u64),
                                follow_up_depth: Some(follow_up_slot.len() as u64),
                                ..Default::default()
                            },
                        );
                        diagnostics_sample = now;
                    }
                }
                // Avoid splitting an in-progress assistant/thinking line.
                // During dispatch, ToolCall has already flushed both buffers.
                if app.stream_buf.is_empty() && app.thinking_buf.is_empty() {
                    drain_worker_routes(term, &mut route_notices)?;
                }
                if discovery_refresh.as_ref().is_some_and(|task| task.is_finished()) {
                    let mut g = agent_slot.lock().await;
                    if g.is_some() {
                        let _ = discovery_refresh.take();
                        refresh_account_routing(app, g.as_mut());
                    }
                }
                // Pick up a completed summarize task. The tick is
                // 120ms, which matches PI's UX for "quick actions"
                // completing without needing a fancy select! arm.
                if let Some(task) = app.summarize_task.take() {
                    if task.is_finished() {
                        match task.await {
                            Ok(outcome) => {
                                handle_action(
                                    KeyAction::SummaryFinished(outcome),
                                    app, term, &agent_slot,
                                    &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                                ).await?;
                            }
                            Err(_join_err) => {
                                app.status_note = None;
                                app.pending_fork = None;
                                insert_line(term, Line::from(vec![
                                    Span::styled(
                                        "[summarize task panicked — fork aborted]",
                                        Style::default().fg(Color::Red),
                                    ),
                                ]))?;
                            }
                        }
                    } else {
                        app.summarize_task = Some(task);
                    }
                }
                // Same shape for a finished plugin command. It runs on
                // the blocking pool precisely so this arm keeps running
                // — awaiting the guest call inline would freeze the
                // ticker, the stream, and key handling at once.
                if let Some(task) = app.command_task.take() {
                    if task.is_finished() {
                        match task.await {
                            Ok((name, outcome)) => {
                                handle_action(
                                    KeyAction::PluginCommandFinished { name, outcome },
                                    app, term, &agent_slot,
                                    &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                                ).await?;
                            }
                            Err(_join_err) => {
                                app.status_note = None;
                                insert_line(term, Line::from(vec![
                                    Span::styled(
                                        "[plugin command panicked]",
                                        Style::default().fg(Color::Red),
                                    ),
                                ]))?;
                            }
                        }
                    } else {
                        app.command_task = Some(task);
                    }
                }
                if app.compact_task.as_ref().is_some_and(|t| t.is_finished()) {
                    let task = app.compact_task.take().expect("checked");
                    match task.await {
                        Ok(out) => {
                            handle_action(
                                KeyAction::CompactFinished(out),
                                app, term, &agent_slot,
                                &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                            ).await?;
                        }
                        Err(e) => {
                            crate::agent::compact_progress::abandon();
                            insert_line(term, Line::from(Span::styled(
                                format!("[compaction failed: {e}]"),
                                Style::default().fg(Color::Red),
                            )))?;
                        }
                    }
                }
                // Release buffered prompts as ordinary follow-ups. Do not
                // fill the steer channel while the event loop must drain events.
                if !compacting(app) {
                    follow_up_slot.append(&mut app.compact_queue);
                }
                if app.dream_task.as_ref().is_some_and(|t| t.is_finished()) {
                    let task = app.dream_task.take().expect("checked");
                    let outcome = task.await.unwrap_or_else(|e| Err(format!("Dream panicked: {e}")));
                    handle_action(
                        KeyAction::DreamFinished(outcome),
                        app, term, &agent_slot,
                        &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                    ).await?;
                }
                // `note!` lines — plugin `host-log`, provider retry
                // notices, hook diagnostics, `/new`'s config warnings.
                // While the TUI is up `note!` queues instead of writing
                // to stderr, because stderr lands in the region ratatui
                // manages and the next redraw wipes it (T4.7). This is
                // the drain that puts them in scrollback for good.
                //
                // Dim: these are diagnostics, and they must not read as
                // the model's words or as a plugin addressing the user
                // (`host-notify`, cyan, below).
                for line in crate::render::raw_tty::drain() {
                    insert_line(term, Line::from(vec![Span::styled(
                        line,
                        Style::default().fg(Color::DarkGray),
                    )]))?;
                }
                // Plugin `host-notify` lines. Drained here rather than
                // pushed from the host function because that function
                // is a synchronous wasmtime closure with no `Term` and
                // no channel to this loop (see `wasm::notify`).
                //
                // `insert_line` — NOT `note!`. Both now reach
                // scrollback (T4.7), but they arrive differently
                // styled and `host-notify` carries the plugin's
                // attribution, which is the distinction between a
                // plugin addressing the user and one logging.
                #[cfg(feature = "wasm")]
                for line in crate::wasm::notify::drain() {
                    // Cyan, distinct from assistant text (green) and
                    // from tool cards, so an attributed plugin line is
                    // not mistaken for the model's own words.
                    insert_line(term, Line::from(vec![Span::styled(
                        line,
                        Style::default().fg(Color::Cyan),
                    )]))?;
                }
                // Verbatim echoes owed for plugin messages that reached
                // a running turn (`host-send-user-message`). Drained
                // here for the same reason `host-notify` is: the host
                // function is a synchronous wasmtime closure with no
                // `Term`. No `cfg` — `plugin_send` is non-gated, and
                // without the feature this is always empty.
                //
                // `render_user_echo`, not `insert_line`: this text IS a
                // user message as far as the model is concerned, so it
                // must look like one. The attribution says whose.
                for p in crate::plugin_send::take_echoes() {
                    render_user_echo(term, &format!("[steer from {}] {}", p.plugin, p.text))?;
                }
                if turn_task.is_none() {
                    finish_model_probe(term, app, &agent_slot).await?;
                }
                // A plugin message that arrived with no turn running
                // starts one. Without this the overflow queue would
                // only ever drain at the END of a turn, so a plugin
                // that spoke at `session_start` — before any turn had
                // ever run — would sit unheard until the user typed
                // something, which is the silent-drop shape all over
                // again.
                if compacting(app) || app.base_confirm.is_some() || app.profile_delete.is_some() || app.profile_editor.is_some() || app.profile_picker.is_some() || app.profile_wizard.is_some() || app.account_editor.is_some() || app.backup_prompt.is_some() || app.backup_import.is_some() {
                    // Nothing new starts while a modal setup or compaction is active.
                } else if app.status != Status::Streaming && turn_task.is_none() {
                    if let Some(text) = pick_follow_up(None, &mut follow_up_slot, &mut agent_report_slot) {
                        handle_action(
                            KeyAction::StartTurn(text),
                            app, term, &agent_slot,
                            &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                        ).await?;
                    }
                } else if app.status == Status::Streaming {
                    // D-06: a background agent finished while the main
                    // agent is mid-turn. Deliver it as a
                    // `SteerMessage::FollowUp` at the next iteration
                    // boundary rather than between a tool call and its
                    // result; on a failed send (turn ending right now)
                    // the text is kept for the next idle pick, never
                    // lost, never duplicated.
                    send_agent_reports_to_turn(steer_tx_slot.as_ref(), &mut agent_report_slot);
                }
                // A bash call asking to run sudo (`crate::sudo`, mode
                // "ask"): show it and hold keys for the answer.
                if app.profile_delete.is_none() {
                    poll_sudo_request(term, app)?;
                }
                // The orchestrator's `ask_user`: open the overlay, or
                // close it when the asking turn went away.
                poll_ask_user(term, app)?;
                // /goal verdicts and retries, /loop iterations.
                let idle = app.status != Status::Streaming && turn_task.is_none() && !compacting(app) && app.base_confirm.is_none() && app.profile_delete.is_none() && app.profile_editor.is_none() && app.profile_picker.is_none() && app.profile_wizard.is_none() && app.account_editor.is_none() && app.backup_prompt.is_none() && app.backup_import.is_none();
                // A hand-off that waited for agents: go once everything
                // has settled (their reports normally arrive as a turn,
                // and that turn's end hands off; this covers the rest).
                if app.background_pending
                    && idle
                    && app.goal_eval.is_none()
                    && follow_up_slot.is_empty()
                    && agent_report_slot.is_empty()
                    && crate::agent_registry::global().is_none_or(|r| !r.has_pending_reports())
                    && live_agents(crate::agent_registry::global().as_deref()) == 0
                {
                    hand_off_to_background(term, app, &agent_slot, false, None).await?;
                }
                if let Some(r) = app.turn_retry.as_ref() {
                    let now = std::time::Instant::now();
                    if idle && now >= r.at && app.compact_queue.is_empty() && follow_up_slot.is_empty() {
                        let r = app.turn_retry.take().expect("checked");
                        clear_turn_retry_note(app);
                        app.turn_retries = r.attempt;
                        app.retry_turn_starting = true;
                        dim_line(term, &format!("↻ retrying the turn ({}/{MAX_TURN_RETRIES})", r.attempt))?;
                        handle_action(
                            KeyAction::StartTurn(TURN_RETRY_NUDGE.into()),
                            app, term, &agent_slot,
                            &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                        ).await?;
                    } else if app.status_note.as_deref().is_none_or(is_turn_retry_note) {
                        app.status_note = Some(turn_retry_note(r, now));
                    }
                }
                if let Some(text) = poll_goal_and_loop(term, app, &agent_slot, idle).await? {
                    handle_action(
                        KeyAction::StartTurn(text),
                        app, term, &agent_slot,
                        &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                    ).await?;
                }
                // Agents strip (D-07/UI-04): refresh the cached snapshot
                // ONLY here, on the tick — never from agent events or key
                // handling, so the strip can never race ahead of or
                // stall independent of the registry's own pace.
                let was_empty = app.agents_view.is_empty();
                refresh_git_branch(app, std::time::Instant::now());
                let registry_snapshot = crate::agent_registry::global().map(|reg| reg.snapshot()).unwrap_or_default();
                app.agents_view.refresh(&registry_snapshot, std::time::Instant::now());
                let became_empty = !was_empty && app.agents_view.is_empty();
                reset_strip_expanded_on_became_empty(app, became_empty);
                // One shared status check for every live agent.
                let watch_wrote_scrollback = poll_agent_watch(term, app, &agent_slot, idle)?;
                poll_agent_timelines(app, &registry_snapshot);
                // The live agent panel follows its agent's transcript.
                if let Some(p) = app.agent_panel.as_mut() {
                    let snap = crate::agent_registry::global().map(|r| r.snapshot()).unwrap_or_default();
                    let entry = snap.iter().find(|e| e.id == p.view.id);
                    p.view.refresh(entry);
                }
                let compact_visible = crate::agent::compact_progress::snapshot(std::time::Instant::now()).is_some()
                    || crate::memory::dream_progress::snapshot().is_some();
                let compact_was_visible = std::mem::replace(&mut app.compact_shown, compact_visible);
                // Redraw when there's a live counter to update, the strip
                // has agents to show, or the strip just emptied out (so
                // it disappears instead of leaving a stale last frame).
                if app.turn_started_at.is_some()
                    || app.tool_started_at.is_some()
                    || app.status_note.is_some()
                    || app.goal.is_some()
                    || app.loop_state.is_some()
                    || !app.agents_view.is_empty()
                    || became_empty
                    || app.agent_panel.is_some()
                    || app.agent_watch.active()
                    || watch_wrote_scrollback
                    || compact_visible
                    || compact_was_visible
                {
                    redraw(term, app)?;
                }
            }
            key = key_events.next() => {
                crate::diagnostics::ui_phase(crate::diagnostics::UiPhase::Keyboard);
                match key {
                    Some(Ok(Event::Key(k))) if k.kind == KeyEventKind::Press => {
                        let consumed = (app.ask_user.is_some() && handle_ask_user_key(term, app, k)?)
                            || (app.sudo_pending.is_some() && handle_sudo_key(term, app, k)?);
                        if !consumed {
                            let action = interpret_key(app, k);
                            // The user's own prompt resumes a paused goal.
                            if matches!(action, KeyAction::StartTurn(_)) {
                                if let Some(g) = app.goal.as_mut() {
                                    g.resume_on_user_prompt();
                                }
                                // Typed by the user: they are here to answer.
                                app.user_typed_turn = true;
                            }
                            handle_action(action, app, term, &agent_slot,
                                          &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot,
                                          &mut cancel, &mut turn_task).await?;
                        }
                    }
                    Some(Ok(Event::Paste(s))) if app.ask_user.is_some() => {
                        if let Some(a) = app.ask_user.as_mut() { a.view.paste(&s); }
                    }
                    Some(Ok(Event::Paste(s))) if app.account_editor.is_some() => {
                        if app.account_editor.as_ref().is_some_and(|f| f.editing && !f.confirm) { app.input.insert_str(&s); }
                    }
                    Some(Ok(Event::Paste(s))) if app.profile_editor.is_some() => {
                        if let Some(e) = app.profile_editor.as_mut() { e.paste(&s); }
                    }
                    Some(Ok(Event::Paste(s))) if app.base_confirm.is_none() && app.profile_delete.is_none() && app.backup_import.is_none() => {
                        app.input.insert_str(&s);
                        sync_palette(app);
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) => {}
                    None => return Ok(0),
                }
                redraw(term, app)?;
            }
            maybe_ev = recv_optional(&mut ag_rx) => {
                crate::diagnostics::ui_phase(crate::diagnostics::UiPhase::AgentEvent);
                match maybe_ev {
                    Some(ev) => {
                        // Fast workers may return before the next tick. Keep
                        // their routing notice ahead of the completed tool card.
                        if matches!(ev, AgentEvent::ToolResult { .. }) {
                            flush_stream_buf(term, app)?;
                            flush_thinking_buf(term, app)?;
                            drain_worker_routes(term, &mut route_notices)?;
                        }
                        on_agent_event(term, app, ev)?;
                        redraw(term, app)?;
                    }
                    None => {
                        // Turn done. Flush buffers + any orphan pending bar
                        // (tool that didn't get to emit its result marker,
                        // e.g. turn was cancelled).
                        flush_stream_buf(term, app)?;
                        flush_thinking_buf(term, app)?;
                        drain_worker_routes(term, &mut route_notices)?;
                        // Every call still in flight is orphaned, not
                        // just the newest one — a cancelled parallel
                        // batch leaves several.
                        for (_, pending) in std::mem::take(&mut app.pending_tool_calls) {
                            // Muted amber (Indexed 137 #af875f) for
                            // interrupted state — Morandi warm tone.
                            let bg = Color::Indexed(137);
                            let bold = Style::default()
                                .bg(bg)
                                .fg(Color::Indexed(232))
                                .add_modifier(Modifier::BOLD);
                            let dim = Style::default()
                                .bg(bg)
                                .fg(Color::Indexed(235))
                                .add_modifier(Modifier::ITALIC);
                            insert_line_bg(term, Line::from(vec![
                                Span::styled(pending.leading, bold),
                                Span::styled(pending.body, bold),
                                Span::styled("  (interrupted)", dim),
                            ]), Some(bold))?;
                        }
                        ag_rx = None;
                        cancel = None;
                        app.status = Status::Idle;
                        app.turn_started_at = None;
                        app.tool_started_at = None;
                        app.status_note = None;
                        // Esc / Ctrl+C during streaming → mark the turn
                        // as aborted in the transcript, PI-style. See
                        // interactive-mode.ts:3040-3045 where PI emits
                        // "Operation aborted" for stopReason=="aborted".
                        let was_cancelled = app.turn_was_cancelled;
                        let mut turn_error: Option<String> = None;
                        if app.turn_was_cancelled {
                            app.turn_was_cancelled = false;
                            let mut aborted = vec![
                                Span::styled(
                                    "Operation aborted",
                                    Style::default()
                                        .fg(Color::Indexed(131))
                                        .add_modifier(Modifier::ITALIC),
                                ),
                            ];
                            // The turn is over, the agents are not: say so
                            // where it stays on screen.
                            let live = live_agents(crate::agent_registry::global().as_deref());
                            if live > 0 {
                                aborted.push(Span::styled(
                                    format!(
                                        "  ({} still running — /agents stop to stop them)",
                                        agents_phrase(live)
                                    ),
                                    Style::default().fg(Color::DarkGray),
                                ));
                            }
                            insert_line(term, Line::from(aborted))?;
                        }
                        refresh_status(app, &agent_slot).await;
                        if let Some(t) = turn_task.take() {
                            match t.await {
                                Ok(Ok(_)) => {
                                    // v0.12: pull the post-turn snapshot
                                    // (usage_total, context_chars, turn
                                    // count) into `app` so the footbar
                                    // reflects what just happened. Without
                                    // this the status line kept showing
                                    // pre-turn values -- `0` tokens,
                                    // stale context size -- until the
                                    // next /new, /resume, /model, or
                                    // explicit compaction fires. Status
                                    // data lives in agent.usage_total and
                                    // agent.context.estimate_chars();
                                    // `refresh_status` is the one place
                                    // that copies both.
                                    refresh_status(app, &agent_slot).await;
                                    // A turn cut short by a loop limit ends
                                    // like a finished one; say which it was
                                    // (print mode reports it as
                                    // `limit_reached`, the TUI said nothing).
                                    let notice = {
                                        let g = agent_slot.lock().await;
                                        g.as_ref().and_then(|a| {
                                            turn_limit_notice(a.last_limit_hit(), a.limits.max_turns)
                                        })
                                    };
                                    if let Some(n) = notice {
                                        insert_line(term, Line::from(vec![Span::styled(
                                            n,
                                            Style::default().fg(Color::Yellow),
                                        )]))?;
                                    }
                                }
                                Ok(Err(e)) => {
                                    // Refresh before showing the error so
                                    // any partial usage accumulated before
                                    // the failure is visible.
                                    refresh_status(app, &agent_slot).await;
                                    insert_line(term, Line::from(vec![
                                        Span::styled(format!("[error: {e}]"),
                                            Style::default().fg(Color::Red)),
                                    ]))?;
                                    turn_error = Some(e);
                                }
                                Err(join_err) => {
                                    refresh_status(app, &agent_slot).await;
                                    insert_line(term, Line::from(vec![
                                        Span::styled(format!("[turn panic: {join_err}]"),
                                            Style::default().fg(Color::Red)),
                                    ]))?;
                                    turn_error = Some(format!("turn panic: {join_err}"));
                                }
                            }
                        }
                        finish_model_probe(term, app, &agent_slot).await?;
                        // Blank separator between turns.
                        insert_line(term, Line::from(""))?;
                        redraw(term, app)?;

                        // v0.11.0: auto-start the next turn instead of
                        // idling back to the prompt (Pi's
                        // getFollowUpMessages semantic). Two sources
                        // feed this, and they cannot both be one field:
                        // a `SteerMessage::FollowUp` handled inside the
                        // turn lands on `agent.pending_follow_ups`, but a
                        // steer that missed its turn is noticed out here,
                        // in a window where the agent has been taken out
                        // of the slot and cannot be written to.
                        //
                        // v0.12 adds a THIRD source, last of the three:
                        // see `pick_follow_up`.
                        let from_agent = {
                            let mut g = agent_slot.lock().await;
                            g.as_mut().and_then(|a| a.pending_follow_ups.pop_front())
                        };
                        follow_up_slot.append(&mut app.compact_queue);
                        let follow_up = pick_follow_up(from_agent, &mut follow_up_slot, &mut agent_report_slot);
                        // /loop: a finished iteration schedules the next.
                        after_loop_iteration(term, app, was_cancelled, turn_error.as_deref())?;
                        if app.background_pending && was_cancelled {
                            app.background_pending = false;
                            app.background_note = None;
                            dim_line(term, "◐ background hand-off cancelled")?;
                        }
                        if let Some(text) = follow_up {
                            handle_action(
                                KeyAction::StartTurn(text),
                                app, term, &agent_slot,
                                &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                            ).await?;
                        } else if app.background_pending
                            && live_agents(crate::agent_registry::global().as_deref()) == 0
                        {
                            // /background asked mid-turn: the worker
                            // judges this turn (or retries it).
                            let live = app.goal.as_ref().is_some_and(|g| g.paused.is_none());
                            let needs_eval = live && turn_error.is_none();
                            let retry = turn_error.as_deref().filter(|_| live).and_then(|e| {
                                app.goal.as_ref().map(|g| crate::goal::retry_prompt(&g.condition, e))
                            });
                            hand_off_to_background(term, app, &agent_slot, needs_eval, retry).await?;
                        } else if let Some(r) = turn_error.as_deref()
                            .filter(|_| !was_cancelled && app.goal.is_none() && app.loop_state.is_none())
                            .and_then(|e| plan_turn_retry(e, app.turn_retries, std::time::Instant::now()))
                        {
                            // A plain interactive turn hit a transient
                            // provider error: retry it after a wait.
                            // Goal and loop turns keep their own retry.
                            app.status_note = Some(turn_retry_note(&r, std::time::Instant::now()));
                            app.turn_retry = Some(r);
                        } else {
                            // /goal: judge the turn (or retry / pause).
                            // Skipped when a follow-up just started:
                            // that turn's end is judged instead.
                            after_goal_turn(term, app, &agent_slot, was_cancelled, turn_error).await?;
                        }
                        redraw(term, app)?;
                    }
                }
            }
        }
    }
}

async fn handle_action(
    action: KeyAction,
    app: &mut App,
    term: &mut Term,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    ag_rx: &mut Option<mpsc::Receiver<AgentEvent>>,
    steer_tx: &mut Option<mpsc::Sender<SteerMessage>>,
    // Text the user typed mid-stream that arrived too late to steer.
    // Drained by the turn-completion handler, which starts it as the
    // next turn instead of letting it vanish.
    follow_up: &mut std::collections::VecDeque<String>,
    cancel: &mut Option<CancellationToken>,
    turn_task: &mut Option<tokio::task::JoinHandle<Result<String, String>>>,
) -> Result<()> {
    // A pending turn retry belongs to the session it failed in.
    if matches!(action, KeyAction::NewSession | KeyAction::ResumeSession(_) | KeyAction::ApplyImport(_) | KeyAction::ForkChosen(..)) {
        cancel_turn_retry(app);
    }
    match action {
        // The agent is out of its slot while `/compact` runs.
        KeyAction::NewSession | KeyAction::ResumeSession(_) | KeyAction::ApplyImport(_) | KeyAction::ForkChosen(..)
            if compacting(app) || !app.compact_queue.is_empty() => {
            dim_line(term, "  (compaction is running — try again when it finishes)")?;
        }
        KeyAction::Nothing => {}
        KeyAction::Exit => {
            app.model_probe = None;
            close_agent_panel(term, app)?;
            app.should_exit = true;
        }
        KeyAction::ShowBase => {
            let text = match crate::paths::nanopi_home() {
                Some(root) => {
                    let root = std::path::absolute(&root).unwrap_or(root);
                    let source = crate::paths::base_override().map_or("", |(name, _)| name);
                    let suffix = if source.is_empty() { String::new() } else { format!(" (from {source})") };
                    format!("Global data directory: {}{suffix}", agents_strip::sanitize(&root.display().to_string()))
                }
                None => "Cannot resolve the global data directory".to_owned(),
            };
            dim_line(term, &text)?;
        }
        KeyAction::BaseUsage => dim_line(term, BASE_USAGE)?,
        KeyAction::RequestBaseMove(path) => {
            if base_move_busy(app, turn_task.is_some()) {
                return goal_line(term, "base migration requires an idle session with no running agents or jobs", Color::Yellow);
            }
            match crate::base::Move::prepare(&path, &app.cwd) {
                Ok(plan) => {
                    let from = agents_strip::sanitize(&plan.source().display().to_string());
                    let to = agents_strip::sanitize(&plan.destination().display().to_string());
                    goal_line(term, &format!("Move all global NanoPi data from {from} to {to}?"), Color::Yellow)?;
                    dim_line(term, "The original directory will be gone. Stop other NanoPi clients, background workers and scheduled Dream jobs first.")?;
                    dim_line(term, "Confirm with y: NanoPi will exit after the move. Restart to apply. Enter / Esc / n cancels.")?;
                    app.status_note = Some("migrate global base? [y/N]".into());
                    app.base_confirm = Some(plan);
                }
                Err(e) => goal_line(term, &format!("base migration: {}", agents_strip::sanitize(&format!("{e:#}"))), Color::Yellow)?,
            }
        }
        KeyAction::ConfirmBaseMove(plan) => {
            app.status_note = None;
            if base_move_busy(app, turn_task.is_some()) {
                return goal_line(term, "base migration cancelled: the session is no longer idle", Color::Yellow);
            }
            app.base_move = Some(plan);
            app.should_exit = true;
        }
        KeyAction::CancelBaseMove => {
            app.status_note = None;
            dim_line(term, "Base migration cancelled.")?;
        }
        KeyAction::CancelTurn => {
            cancel_turn(app, cancel.as_ref(), crate::agent_registry::global().as_deref());
        }
        KeyAction::GoalLoopUsage(msg) => {
            for l in msg.lines() {
                insert_line(term, Line::from(vec![Span::styled(l.to_string(), Style::default().fg(Color::Yellow))]))?;
            }
        }
        KeyAction::Goal(cmd) => {
            if let Some(text) = handle_goal_cmd(term, app, agent_slot, cmd)? {
                if app.status != Status::Streaming && turn_task.is_none() {
                    Box::pin(handle_action(
                        KeyAction::StartTurn(text),
                        app, term, agent_slot, ag_rx, steer_tx, follow_up, cancel, turn_task,
                    ))
                    .await?;
                } else {
                    dim_line(term, "  (a turn is running — the goal is checked when it ends)")?;
                }
            }
        }
        KeyAction::Loop(cmd) => handle_loop_cmd(term, app, cmd)?,
        KeyAction::GoalInline { preamble, condition } => {
            // The same alignment interview as `/goal`, with the text the
            // user wrote before the `/goal` line sent only once the
            // goal is confirmed — nothing runs before that.
            let lines = begin_goal_prep(app, condition, preamble, goal_scout(agent_slot));
            print_prep_lines(term, lines)?;
            spawn_goal_interview(app);
        }
        KeyAction::CancelGoalPrep => {
            if let Some(p) = app.goal_prep.take() {
                close_open_ask_user(app);
                app.goal_kickoff = None;
                goal_line(term, &format!("◎ goal not started — alignment cancelled: {}", p.condition), Color::Yellow)?;
                let lines = restore_previous_goal(app, p.previous, &p.condition);
                print_prep_lines(term, lines)?;
            }
        }
        KeyAction::OpenAgentPanel(id) => open_agent_panel(term, app, &id)?,
        KeyAction::CloseAgentPanel => close_agent_panel(term, app)?,
        KeyAction::ScrollAgentPanel(pages) => {
            if let Some(p) = app.agent_panel.as_mut() {
                p.view.scroll(pages);
            }
        }
        KeyAction::ScrollAgentPanelTop => {
            if let Some(p) = app.agent_panel.as_mut() {
                p.view.scroll_to_top();
            }
        }
        KeyAction::ScrollAgentPanelBottom => {
            if let Some(p) = app.agent_panel.as_mut() {
                p.view.scroll_to_bottom();
            }
        }
        KeyAction::SwitchAgentPanelTab => {
            if let Some(p) = app.agent_panel.as_mut() {
                p.view.switch_tab();
            }
        }
        KeyAction::Effort(EffortCmd::Set(level)) => apply_effort(term, app, agent_slot, level).await?,
        KeyAction::Effort(EffortCmd::Show) => {
            let level = app.thinking;
            let model = app.model.clone();
            goal_line(term, &format!("effort: {}", effort_label(level)), Color::Indexed(108))?;
            dim_line(term, &format!("  {model} receives: {}", crate::agent::thinking::describe(&model, level)))?;
            dim_line(term, &format!("  {EFFORT_USAGE} · Shift+Tab cycles · /settings sets the default"))?;
        }
        KeyAction::Memory(arg) => {
            let endpoint = agent_slot.lock().await.as_ref().map(|a| a.base_url.clone()).unwrap_or_default();
            use crate::memory::MemoryCommandOutput;
            match crate::memory::command(&arg, &endpoint) {
                Ok(MemoryCommandOutput::Status(status)) => print_status(term, memory_status_lines(&status, status_width(term)))?,
                Ok(MemoryCommandOutput::Text(text)) => text.lines().try_for_each(|l| dim_line(term, l))?,
                Err(e) => goal_line(term, &format!("memory: {e:#}"), Color::Yellow)?,
            }
        }
        KeyAction::Dream(arg) => {
            let local = matches!(arg.split_whitespace().next(), Some("status" | "log" | "schedule"));
            if local {
                let endpoint = agent_slot.lock().await.as_ref().map(|a| a.base_url.clone()).unwrap_or_default();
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
            // the status checks cached serves just as well, so Dream can
            // start mid-turn.
            let conn = agent_slot
                .lock()
                .await
                .as_ref()
                .map(|a| (a.model.clone(), a.base_url.clone(), a.api_key.clone()))
                .or_else(|| app.agent_watch_conn.clone());
            let Some((model, base_url, api_key)) = conn else {
                return goal_line(term, "dream: a turn is in flight — try again once it finishes", Color::Yellow);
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
                for l in crate::background::list_lines(&states, crate::background::unix_now(), crate::background::is_running) {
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
                    let stopped = reg.as_ref().map(|r| stop_agents_for_handoff(r)).unwrap_or_default();
                    goal_line(term, &format!("◐ stopped {} for the hand-off", agents_phrase(live)), Color::Magenta)?;
                    app.background_note = Some(stopped);
                }
                let live = live_agents(reg.as_deref());
                let busy = app.status == Status::Streaming || turn_task.is_some() || compacting(app);
                if busy || live > 0 {
                    app.background_pending = true;
                    let when = match (busy, live > 0) {
                        (_, true) => format!("once {} report{} and the turn ends", agents_phrase(live), if live == 1 { "s" } else { "" }),
                        _ => "when this turn ends".to_string(),
                    };
                    goal_line(term, &format!("◐ going to the background {when} — the TUI then quits by itself"), Color::Magenta)?;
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
                render_user_echo(term, &expand_agent_report(&report))?;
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
                    insert_line(term, Line::from(vec![Span::styled(
                        "── agents ──",
                        Style::default().fg(Color::DarkGray),
                    )]))?;
                    for text in agents_detail_block(app, width) {
                        insert_line(term, Line::from(vec![Span::raw(text)]))?;
                    }
                }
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
                let Some(a) = g.as_ref().filter(|_| app.status != Status::Streaming && !compacting(app)) else {
                    return command_lines(term, ["model: wait for the current turn to finish".into()]);
                };
                match picked_endpoint(choice, app, a) {
                    Ok(ep) if a.model == ep.model && app.account_id == ep.account_id => {
                        return command_lines(term, ["model: already selected".into()]);
                    }
                    Ok(ep) => ep,
                    Err(e) => return command_lines(term, [format!("model: {e}")]),
                }
            };
            command_lines(term, [format!("[probing {}…]", model_probe_label(&endpoint))])?;
            app.model_probe = Some(ModelProbe::start(endpoint));
        }
        KeyAction::BackupImport(ev) => backup_import_event(term, app, ev).await?,
        KeyAction::ProfileEditor(ev) => profile_editor_event(term, app, agent_slot, ev).await?,
        KeyAction::Backup(arg) => {
            if app.status == Status::Streaming || compacting(app) {
                command_lines(term, ["backup: wait for the current turn to finish".into()])?;
            } else {
                start_backup(term, app, &arg)?;
            }
        }
        KeyAction::Feedback(arg) => {
            if handle_feedback_command(term, &arg)? {
                sync_feedback_switch();
            }
        }
        KeyAction::Account(arg) => {
            let mut slot = agent_slot.lock().await;
            let mutating = matches!(arg.split_whitespace().next(), Some("add" | "edit" | "remove" | "import"));
            if mutating && (slot.is_none() || app.status == Status::Streaming || compacting(app)) {
                command_lines(term, ["account: wait for the current turn to finish".into()])?;
            } else {
                let changed = handle_account_command(term, app, &arg).await?;
                if changed {
                    app.model_probe = None;
                    refresh_account_routing(app, slot.as_mut());
                }
            }
        }
        KeyAction::NewSession => {
            close_agent_panel(term, app)?;
            end_goal_and_loop(term, app, "new session")?;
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
            let (mut new_agent, diags) = Agent::build_fresh(crate::agent::build::AgentBuildInputs {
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
            let (cwd, current_path) = {
                let g = agent_slot.lock().await;
                match g.as_ref() {
                    Some(a) => (a.cwd.clone(), a.session_path.clone()),
                    None => return Ok(()),
                }
            };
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
                match tokio::task::spawn_blocking(move || session::list_sessions_for_cwd(&cwd, Some(&current_path)))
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
            close_agent_panel(term, app)?;
            end_goal_and_loop(term, app, "session switched")?;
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
        }
        KeyAction::ShowCurrentName => {
            let current_name = {
                let g = agent_slot.lock().await;
                g.as_ref().and_then(|a| {
                    session::read_session(&a.session_path)
                        .ok()
                        .and_then(|(h, _)| h.name)
                })
            };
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
            let result = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<Line<'static>>> {
                use crate::session_gc as gc;
                let now = std::time::SystemTime::now();
                match clean {
                    None => {
                        let files = gc::list_at(&dir, current.as_deref(), now)?;
                        let rows = gc::format_list_rows(&files, now, home.as_deref());
                        Ok(sessions_status_lines(&gc::SessionSummary::new(&files, cfg), rows, width))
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
                        Ok(lines.into_iter().enumerate().map(|(i, line)| {
                            let color = if i + 1 == n { Color::Indexed(108) } else { Color::DarkGray };
                            Line::from(Span::styled(line, Style::default().fg(color)))
                        }).collect())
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
            .unwrap_or_else(|e| {
                Err(std::io::Error::other(format!("clean task panicked: {e}")))
            });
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
                            Style::default().fg(Color::Indexed(108)),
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
            let snapshot = crate::agent_registry::global().map(|reg| reg.snapshot()).unwrap_or_default();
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
                    insert_line(term, Line::from(vec![Span::styled(
                        msg,
                        Style::default().fg(Color::DarkGray),
                    )]))?;
                }
            }
        }
        KeyAction::ContinueAgent { query, message } => {
            for (text, colour) in continue_agent(&query, message.as_deref(), &app.cwd) {
                insert_line(term, Line::from(Span::styled(text, Style::default().fg(colour))))?;
            }
        }
        KeyAction::MergeAgent(query) => {
            let (text, colour) = merge_or_resolve_agent(&query, false);
            insert_line(term, Line::from(Span::styled(text, Style::default().fg(colour))))?;
        }
        KeyAction::ResolveAgent(query) => {
            let (text, colour) = merge_or_resolve_agent(&query, true);
            insert_line(term, Line::from(Span::styled(text, Style::default().fg(colour))))?;
        }
        KeyAction::StopAgents(target) => {
            let lines = match crate::agent_registry::global() {
                Some(reg) => {
                    app.agents_view.refresh(&reg.snapshot(), std::time::Instant::now());
                    stop_agents(&reg, app.agents_view.agents(), &target)
                }
                None => vec![AgentsOut { text: "no agent registry in this session".into(), is_error: true }],
            };
            for l in lines {
                let colour = if l.is_error { Color::Yellow } else { Color::Indexed(108) };
                insert_line(term, Line::from(vec![Span::styled(
                    l.text,
                    Style::default().fg(colour),
                )]))?;
            }
        }
        KeyAction::ShowWorkerUsage => {
            let main = agent_slot.lock().await.as_ref().map(|a| a.main_usage.by_endpoint()).unwrap_or_default();
            let usage = crate::tool::agent::worker_usage();
            let width = status_width(term);
            let mut lines = main_usage_status_lines(&main, width);
            lines.extend(worker_usage_status_lines(usage.as_ref(), width));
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
            print_status(term, orchestrator_status_lines(app.orchestrator, status_width(term)))?;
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
        KeyAction::CopyLastReply => {
            // Find the last Assistant text block in context.
            let last_reply = {
                let g = agent_slot.lock().await;
                g.as_ref().and_then(|a| {
                    a.context.messages.iter().rev().find_map(|m| match m {
                        crate::agent::context::ContextMessage::Assistant { content } => {
                            let text: String = content
                                .iter()
                                .filter_map(|b| match b {
                                    crate::agent::context::AssistantBlock::Text { text } => {
                                        Some(text.clone())
                                    }
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("");
                            if text.trim().is_empty() {
                                None
                            } else {
                                Some(text)
                            }
                        }
                        _ => None,
                    })
                })
            };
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
                            Style::default()
                                .fg(Color::Indexed(108))
                                .add_modifier(Modifier::ITALIC),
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
                            Style::default().fg(Color::Indexed(108)),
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
            let new_session_id = new_agent.session_id.clone();
            let _ = session::set_active_session(&cwd, &dest);
            swap_agent_with_reason(agent_slot, new_agent, "import").await;
            app.model_probe = None;
            app.session_id = new_session_id.clone();
            app.usage = crate::event::Usage::default();
            app.endpoint_usage = crate::event::Usage::default();
            app.context_chars = 0;
            app.turn_count = 0;
            app.input.clear();
            app.thinking = None;
            refresh_status(app, agent_slot).await;
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    format!(
                        "[imported → new session {} (from {})]",
                        crate::render::status_line::short_session_id(&new_session_id),
                        source.display(),
                    ),
                    Style::default()
                        .fg(Color::Indexed(108))
                        .add_modifier(Modifier::ITALIC),
                )]),
            )?;
        }
        KeyAction::ShowHotkeys => {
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
            ];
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
                    let hidden = if s.disable_model_invocation {
                        " (hidden)"
                    } else {
                        ""
                    };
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
                        Span::styled(
                            format!("{tag} "),
                            Style::default().fg(Color::DarkGray),
                        ),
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
        KeyAction::OpenForkPicker => {
            // Tree-aware picker: walk the parent_id chain upward from
            // the current session, then render as a depth-first tree
            // (matches PI's Session Tree — see img/pi_fork_tree.jpg).
            //
            // Example: root [A, B, C, D] with a child fork [A, B, B1, B2]
            // renders as
            //     A, B, B1, B2, C, D
            // — at the divergence point (index 2 in root, since A+B
            // are the shared prefix), we descend into the child's
            // "new tail" first (B1, B2), then pop back to the parent
            // and continue with C, D. This is DFS on a nested-branch
            // tree; each session's items are indented by depth so
            // users see which branch a message is on.
            let session_path = {
                let g = agent_slot.lock().await;
                g.as_ref().map(|a| a.session_path.clone())
            };
            let Some(session_path) = session_path else {
                return Ok(());
            };

            // PI-parity: the picker lists user messages from THIS session
            // only. To fork off an ancestor, `/resume` it first, then
            // `/fork`. See `packages/coding-agent/src/modes/interactive/
            // components/user-message-selector.ts` — PI has no cross-
            // session tree either.
            let entries = match session::read_session(&session_path) {
                Ok((_, e)) => e,
                Err(_) => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            "[fork: could not read current session]",
                            Style::default().fg(Color::Red),
                        )]),
                    )?;
                    return Ok(());
                }
            };
            let rows = session::tree_items(&entries);
            let user_rows: Vec<&session::TreeRow> =
                rows.iter().filter(|r| r.role == "user").collect();
            if user_rows.is_empty() {
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        "[fork: no user messages in this session yet]",
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    )]),
                )?;
                return Ok(());
            }
            let total = user_rows.len();
            let items: Vec<MenuItem<(PathBuf, usize)>> = user_rows
                .iter()
                .enumerate()
                .map(|(i, row)| {
                    MenuItem::new(
                        row.preview.clone(),
                        format!("Message {} of {}", i + 1, total),
                        (session_path.clone(), row.entry_index),
                    )
                })
                .collect();
            app.fork_picker = Some(MenuState::new(items));
        }
        KeyAction::ForkChosen(source_path, target_idx) => {
            // Since the picker only surfaces the current session,
            // `source_path` is always the active session and the cut-off
            // is the tail from target_idx onward. prefill = the target
            // user message's text (all picker items are user rows now).
            let src_entries = match session::read_session(&source_path) {
                Ok((_, e)) => e,
                Err(e) => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("[fork read failed: {e}]"),
                            Style::default().fg(Color::Red),
                        )]),
                    )?;
                    return Ok(());
                }
            };
            let prefill = src_entries.get(target_idx).and_then(|e| match e {
                session::SessionEntry::Message { role, content, .. } if role == "user" => {
                    Some(content.clone())
                }
                _ => None,
            });
            let cut_off = if target_idx < src_entries.len() {
                src_entries[target_idx..].to_vec()
            } else {
                Vec::new()
            };
            let pending = PendingFork {
                source_path,
                target_entry_idx: target_idx,
                prefill,
                cut_off,
            };
            if !pending.cut_off.is_empty() {
                app.pending_fork = Some(pending);
                app.summary_prompt = Some(MenuState::new(vec![
                    MenuItem::new(
                        "No summary".to_string(),
                        "Fork without summarizing the abandoned tail".to_string(),
                        SummaryChoice::NoSummary,
                    ),
                    MenuItem::new(
                        "Summarize".to_string(),
                        "Have the model summarize the cut-off tail (default prompt)".to_string(),
                        SummaryChoice::DefaultSummary,
                    ),
                    MenuItem::new(
                        "Summarize with custom prompt".to_string(),
                        "Type your own instructions, then Enter".to_string(),
                        SummaryChoice::CustomSummary,
                    ),
                ]));
            } else {
                execute_fork(pending, None, app, term, agent_slot).await?;
            }
        }
        KeyAction::SummaryChosen(choice) => {
            let Some(pending) = app.pending_fork.take() else {
                return Ok(());
            };
            match choice {
                SummaryChoice::NoSummary => {
                    execute_fork(pending, None, app, term, agent_slot).await?;
                }
                SummaryChoice::DefaultSummary => {
                    spawn_summarize_task(app, agent_slot, pending, None).await;
                }
                SummaryChoice::CustomSummary => {
                    // Stash again; wait for the next TextBuffer Submit
                    // to arrive as RunCustomSummary(text).
                    app.pending_fork = Some(pending);
                    app.capture = CaptureMode::CustomSummary;
                    app.status_note = Some("custom summarize prompt — Enter to submit".into());
                }
            }
        }
        KeyAction::RunCustomSummary(text) => {
            let Some(pending) = app.pending_fork.take() else {
                app.status_note = None;
                return Ok(());
            };
            app.status_note = None;
            spawn_summarize_task(app, agent_slot, pending, Some(text)).await;
        }
        KeyAction::SummaryFinished(outcome) => {
            app.status_note = None;
            match outcome {
                SummarizeOutcome::Ok { summary, fork } => {
                    execute_fork(fork, summary, app, term, agent_slot).await?;
                }
                SummarizeOutcome::Err { error, fork } => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("[summarize error: {error} — forking without summary]"),
                            Style::default().fg(Color::Yellow),
                        )]),
                    )?;
                    execute_fork(fork, None, app, term, agent_slot).await?;
                }
            }
        }
        KeyAction::CancelPendingFork => {
            app.pending_fork = None;
            app.capture = CaptureMode::None;
            app.status_note = None;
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
                        Some(home) => handle_profile_use(term, app, agent_slot, &home, &name, true).await?,
                        None => command_lines(term, ["Cannot locate nanopi home".into()])?,
                    }
                } else {
                    command_lines(term, ["Choose a listed profile number or name (Esc cancels).".into()])?;
                }
            } else {
                let account_wizard = app.profile_wizard.as_ref().is_some_and(|w| w.account_home.is_some());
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
                command_lines(term, ["Profile selection/edit cancelled; nothing saved.".into()])?;
            }
            if let Some(w) = app.profile_wizard.take() {
                app.status_note = None;
                // An untouched folder goes away; one holding a draft stays
                // so the next `/profile create` resumes with those answers.
                if w.account_home.is_none() {
                    if let Some(dir) = w.target.cfg_path.parent() { let _ = std::fs::remove_dir(dir); }
                }
                let kind = if w.account_home.is_some() { "account" } else { "profile" };
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        format!("{kind} `{}` not created (wizard cancelled)", w.name),
                        Style::default().fg(Color::Yellow).add_modifier(Modifier::ITALIC),
                    )]),
                )?;
            }
        }
        KeyAction::ProfileUsage(msg) => {
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    msg,
                    Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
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
                        return CompactOutcome { ran: false, before: 0, after: 0, usage: Default::default(), endpoint_usage: Default::default(), turn_count: 0 };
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
                let saved = if out.before > 0 { out.before.saturating_sub(out.after) * 100 / out.before } else { 0 };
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
                    Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
                )]),
            )?;
            if out.ran || out.before > 0 {
                app.context_chars = out.after;
                app.usage = out.usage;
                app.endpoint_usage = out.endpoint_usage;
                app.turn_count = out.turn_count;
            }
        }
        KeyAction::StartTurn(msg) if compacting(app) || !app.compact_queue.is_empty() => app.compact_queue.push_back(msg),
        KeyAction::SteerTurn(msg) if compacting(app) || !app.compact_queue.is_empty() => app.compact_queue.push_back(msg),
        KeyAction::StartTurn(msg) => {
            if app.status == Status::Streaming {
                app.user_typed_turn = false;
                return Ok(());
            }
            if std::mem::take(&mut app.retry_turn_starting) {
                // An automatic retry: the user's message is already in
                // context and on screen.
            } else {
                // A new prompt gets a fresh retry allowance.
                cancel_turn_retry(app);
                app.turn_retries = 0;
                render_prompt_echo(term, app, &msg)?;
            }
            app.turn_tool_calls = 0;
            // Unattended /goal or /loop turn: nobody can answer
            // ask_user, so hide it and make stale calls fail fast.
            // Recomputed every turn, so it comes back by itself once
            // automation ends or pauses for the user.
            let unattended = !std::mem::take(&mut app.user_typed_turn) && unattended_automation_turn(app);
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
                let result = a.run_turn(&msg, &tx, Some(ct_task), Some(steer_rx)).await;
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
        KeyAction::SteerTurn(msg) => {
            steer_or_queue(term, steer_tx.as_ref(), follow_up, msg).await?;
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
                        steer_or_queue(term, steer_tx.as_ref(), follow_up, text).await?;
                    } else {
                        // Echo first, always. The user must see verbatim
                        // what a plugin said on their behalf — dropping
                        // this is what would make the feature a
                        // security problem rather than a convenience.
                        Box::pin(handle_action(
                            KeyAction::StartTurn(text),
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

/// Choose the next turn's text from the three follow-up sources, in
/// order.
///
/// 1. `Agent::pending_follow_ups` — a `SteerMessage::FollowUp` handled
///    inside the turn, or a steer `drain_steer_to_follow_ups` demoted.
/// 2. `follow_up_slot` — a human's line that missed its turn, noticed
///    out here in the window where the agent is out of the slot.
/// 3. `plugin_send`'s overflow — a plugin message with no live channel.
///
/// **The plugin goes LAST, and that is a decision rather than an
/// accident of writing order.** A human's queued line is something the
/// user typed and watched land; a plugin's is something software
/// decided to spend their money on. Putting the plugin first would let
/// a plugin cut in front of the person at the keyboard.
///
/// Extracted purely so the ORDER is reachable from a test — the loop
/// body it came from needs a live `Term` and agent slot.
///
/// **Caller obligation, and it is load-bearing.** This CONSUMES from
/// all three sources: source 3 additionally clears §2.4's rule 1 and
/// stages the turn origin. So whatever it returns must actually reach
/// `KeyAction::StartTurn`, which early-returns when
/// `app.status == Status::Streaming` — and a plugin message dropped in
/// that early return would be one the guard had already counted as
/// delivered, wedging the plugin and losing the text: `b90b27f`'s shape
/// with a stuck flag on top. Both call sites establish the
/// precondition — the ticker checks `status != Streaming && turn_task
/// .is_none()` before calling, and the turn-completion site sets
/// `status = Idle` well above. Do not add a third call site without it.
///
/// v0.13 adds a FOURTH source, between the human's queued line and the
/// plugin overflow: finished background-agent reports (D-06). It reads
/// `agent_reports` (a send that `send_agent_reports_to_turn` could not
/// steer into a live turn) before a fresh `take_reports()`, so an
/// earlier failed send is delivered before a later report leapfrogs it.
/// Placed after the human source (typed and watched land) but before
/// the plugin's, matching the plugin's existing "goes LAST" rationale.
fn pick_follow_up(
    from_agent: Option<String>,
    slot: &mut std::collections::VecDeque<String>,
    agent_reports: &mut std::collections::VecDeque<String>,
) -> Option<String> {
    pick_follow_up_with_registry(from_agent, slot, agent_reports, crate::agent_registry::global().as_deref())
}

/// Same as [`pick_follow_up`], but takes the registry explicitly so
/// tests are not at the mercy of the process-wide `OnceLock` (which
/// only ever accepts its FIRST caller and is shared with every other
/// test in this binary).
fn pick_follow_up_with_registry(
    from_agent: Option<String>,
    slot: &mut std::collections::VecDeque<String>,
    agent_reports: &mut std::collections::VecDeque<String>,
    reg: Option<&crate::agent_registry::AgentRegistry>,
) -> Option<String> {
    from_agent
        .or_else(|| slot.pop_front())
        .or_else(|| agent_reports.pop_front())
        .or_else(|| reg.and_then(|r| r.take_reports()))
        // `take_pending` also stages the turn origin, which is what
        // makes §2.4's rule 2 true for a turn a plugin STARTED (as
        // opposed to one it steered). `KeyAction::StartTurn`'s
        // `plugin_send::reset_turn()` promotes it a moment later.
        .or_else(|| crate::plugin_send::take_pending().map(|p| p.text))
}

/// D-06's streaming half: hand a finished background agent's batched
/// report to the running turn via `steer_tx`. `take_reports()` already
/// batches everything waiting into one string (`AgentRegistry`,
/// 04-01), so this never needs to merge multiple calls itself. On a
/// failed send — no turn ever ran, or the turn just ended — the text
/// is pushed back onto `agent_report_slot` rather than dropped; the
/// next idle `pick_follow_up` call finds it there first.
fn send_agent_reports_to_turn(
    steer_tx: Option<&mpsc::Sender<SteerMessage>>,
    agent_report_slot: &mut std::collections::VecDeque<String>,
) {
    let reg = crate::agent_registry::global();
    send_agent_reports_to_turn_with_registry(steer_tx, agent_report_slot, reg.as_deref());
}

/// Same as [`send_agent_reports_to_turn`], but with an explicit
/// registry for tests (see [`pick_follow_up_with_registry`]).
fn send_agent_reports_to_turn_with_registry(
    steer_tx: Option<&mpsc::Sender<SteerMessage>>,
    agent_report_slot: &mut std::collections::VecDeque<String>,
    reg: Option<&crate::agent_registry::AgentRegistry>,
) {
    let Some(reg) = reg else {
        return;
    };
    let Some(text) = reg.take_reports() else {
        return;
    };
    let sent = steer_tx
        .map(|tx| tx.try_send(SteerMessage::FollowUp { text: text.clone() }).is_ok())
        .unwrap_or(false);
    if !sent {
        agent_report_slot.push_front(text);
    }
}

/// Route a mid-stream message into the running turn, or queue it as the
/// next turn if the turn ended first.
///
/// Extracted so the plugin-command path can reach it: `handle_action`
/// is `async`, so recursing into it would need boxing, and routing a
/// plugin's `send_user_message` through `KeyAction::StartTurn` instead
/// would hit its already-streaming early return and silently drop the
/// text — the bug `SlashCmd::Skill` still has.
///
/// The send is attempted BEFORE the echo. It used to be the other way
/// around, which meant the one case that can fail — the turn ending
/// between the keypress and this dispatch, dropping the receiver —
/// printed "[steer] ..." and then discarded the text. The user saw
/// their message land and it was gone.
async fn steer_or_queue(
    term: &mut Term,
    steer_tx: Option<&mpsc::Sender<SteerMessage>>,
    follow_up: &mut std::collections::VecDeque<String>,
    msg: String,
) -> Result<()> {
    // Once an older message is queued, keep later messages behind it even
    // if the agent has since freed space in the steer channel.
    let delivered = if follow_up.is_empty() {
        try_steer(steer_tx, msg).await
    } else {
        Err(msg)
    };
    match delivered {
        // Marked so it reads differently from a normal turn.
        Ok(landed) => render_user_echo(term, &format!("[steer] {landed}"))?,
        Err(missed) => {
            crate::diagnostics::emit(
                crate::diagnostics::Metric::SteerQueued,
                crate::diagnostics::Label::None,
                crate::diagnostics::Numbers {
                    items: Some(1),
                    follow_up_depth: Some(follow_up.len() as u64 + 1),
                    ..Default::default()
                },
            );
            // Full queue or nothing left to steer. Keep it for the next turn rather
            // than throwing away something the user typed — the
            // turn-completion handler starts it. Echoed as queued, not
            // as a steer, so the distinction is visible.
            render_user_echo(term, &format!("[queued] {missed}"))?;
            follow_up.push_back(missed);
        }
    }
    Ok(())
}

async fn recv_optional(rx: &mut Option<mpsc::Receiver<AgentEvent>>) -> Option<AgentEvent> {
    match rx.as_mut() {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

/// Swap the live Agent for `new_agent`, firing the session-lifecycle
/// hooks in between (spec §2.2c). Used at all four agent-swap sites
/// (`/new`, `/resume`, `/import`, fork).
///
/// Order is load-bearing: `session_shutdown` MUST fire on the OUTGOING
/// agent, still installed in the slot, before the slot is swapped —
/// one line late (swap first, fire second) and the shutdown payload
/// would carry the incoming session's id instead of the outgoing one,
/// silently misattributing the teardown to the wrong session for any
/// audit or cleanup hook. `session_start` then fires on the
/// newly-installed incoming agent. Holding the mutex guard across both
/// `await`s is correct here: this all runs on one task, and the hook
/// subprocess has no path back into `agent_slot`.
async fn swap_agent_with_reason(
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    incoming_agent: Agent,
    reason: &str,
) {
    let mut g = agent_slot.lock().await;
    if let Some(outgoing) = g.as_ref() {
        outgoing.fire_session_shutdown(reason).await;
    }
    g.replace(incoming_agent);
    if let Some(incoming) = g.as_ref() {
        incoming.fire_session_start(reason).await;
    }
}

/// Finalize a fork: create the new session file, optionally append a
/// BranchSummary entry with the LLM-generated text, load it as the
/// active Agent (transplanting provider / permission / hooks from the
/// old Agent), then update the App's session id + prefill.
async fn execute_fork(
    fork: PendingFork,
    summary: Option<String>,
    app: &mut App,
    term: &mut Term,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) -> Result<()> {
    end_goal_and_loop(term, app, "forked")?;
    let (cwd, model, base_url, api_key, permission, hooks) = {
        let g = agent_slot.lock().await;
        let a = match g.as_ref() {
            Some(a) => a,
            None => return Ok(()),
        };
        (
            a.cwd.clone(),
            a.model.clone(),
            a.base_url.clone(),
            a.api_key.clone(),
            a.permission.clone(),
            a.hooks.clone(),
        )
    };

    let (new_path, new_header, _fresh_prefill) =
        match session::fork_session_at(&cwd, &fork.source_path, fork.target_entry_idx) {
            Ok(t) => t,
            Err(e) => {
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        format!("[fork failed: {e}]"),
                        Style::default().fg(Color::Red),
                    )]),
                )?;
                return Ok(());
            }
        };

    // Persist the summary as a BranchSummary session entry BEFORE
    // loading — that way load_session replays it as part of context.
    if let Some(text) = summary.as_ref().filter(|s| !s.is_empty()) {
        let _ = session::append_entry(
            &new_path,
            &session::SessionEntry::BranchSummary {
                timestamp: crate::util::time::now_iso8601(),
                summary: text.clone(),
            },
        );
    }

    let _ = session::set_active_session(&cwd, &new_path);

    let mut new_agent = match Agent::load_session(&new_path, &cwd) {
        Ok(a) => a,
        Err(e) => {
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    format!("[fork load failed: {e}]"),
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
    let new_session_id = new_header.id;

    swap_agent_with_reason(agent_slot, new_agent, "fork").await;

    app.model_probe = None;
    app.session_id = new_session_id.to_string();
    refresh_status(app, agent_slot).await;
    app.input.clear();
    if let Some(text) = fork.prefill.as_ref().filter(|s| !s.is_empty()) {
        app.input.insert_str(text);
    }

    let short = &new_session_id.to_string()[..8];
    let summary_note = if summary.is_some() {
        " · with summary"
    } else {
        ""
    };
    insert_line(
        term,
        Line::from(vec![Span::styled(
            format!(
                "[forked at entry {} → new session {}{}]",
                fork.target_entry_idx, short, summary_note
            ),
            Style::default()
                .fg(Color::Indexed(108))
                .add_modifier(Modifier::ITALIC),
        )]),
    )?;
    Ok(())
}

/// Spawn the async summarization task and stash its handle on `app`.
/// The main loop's tick polls `summarize_task.is_finished()` to pick
/// up the result and dispatch `SummaryFinished`. A fresh
/// OpenAiProvider is built for the task (the Agent's provider is
/// `Box<dyn Provider>` which isn't Send-safe to share out).
async fn spawn_summarize_task(
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    pending: PendingFork,
    custom: Option<String>,
) {
    let (model, base_url, api_key) = {
        let g = agent_slot.lock().await;
        match g.as_ref() {
            Some(a) => (a.model.clone(), a.base_url.clone(), a.api_key.clone()),
            None => return,
        }
    };
    let provider = session_provider(app, &base_url, &api_key, &model);
    let cut_off = pending.cut_off.clone();
    let task = tokio::spawn(async move {
        match crate::agent::branch_summary::summarize_branch(
            &cut_off,
            custom.as_deref(),
            provider.as_ref(),
        )
        .await
        {
            Ok(summary) => SummarizeOutcome::Ok {
                summary,
                fork: pending,
            },
            Err(error) => SummarizeOutcome::Err {
                error,
                fork: pending,
            },
        }
    });
    app.status_note = Some("summarizing branch…".into());
    app.summarize_task = Some(task);
}

async fn refresh_status(app: &mut App, agent: &Arc<Mutex<Option<Agent>>>) {
    let mut g = agent.lock().await;
    if let Some(a) = g.as_mut() {
        app.usage = a.usage_total.clone();
        // Labels a freshly built agent's ledger; a no-op otherwise, as
        // every in-place endpoint change goes through `swap_endpoint`.
        a.main_usage.select(&app.account_id, &a.model);
        app.endpoint_usage = a.main_usage.current().clone();
        app.context_chars = a.context.estimate_chars();
        app.turn_count = a.turn_count;
        app.cwd = a.cwd.clone();
        app.thinking = a.context.thinking;
        app.skills_cache = a.skills.clone();
        app.commands_cache = a.plugin_commands.clone();
        app.subscriptions_cache = a.event_subscribers.subscriptions();
        app.plugin_grants_cache = a.plugin_grants.clone();
    }
}

/// `/reload` handler: re-reads `config.toml`, `settings.toml`,
/// re-discovers skills, and — since v0.12 — stands `[[extensions]]`
/// back up from disk, then updates the live Agent in place. Mirrors
/// PI's `session.reload()` (`agent-session.ts:2602`) minus the provider
/// swap — mid-session provider swaps stay behind `/model` to avoid
/// accidentally dropping an in-flight streaming connection.
///
/// What it touches: `agent.skills`, `agent.hooks`, `agent.
/// system_base` (rebuilt via `compose_system_prompt` so newly
/// installed skills appear in `<available_skills>`, then re-derived
/// into `context.system`), and everything
/// `Agent::reload_extensions` owns — the plugin half of the registry,
/// the plugin command palette, the event subscriber table, and the
/// grant rows. It rebuilds the system BASE only: an active plugin
/// context contribution SURVIVES a reload for a plugin that is still
/// loaded and still holds `allow_context`. A contribution is not a
/// skill, and dropping one from under a working plugin would silently
/// disable its capability with no way back short of a restart.
/// `reload_extensions` DOES drop the contribution of a plugin that
/// vanished from the config or that came back without the grant, and
/// names it in the report line — see the decision list on that method.
///
/// What it does NOT touch: `agent.provider`, `agent.model`,
/// `agent.base_url`, `agent.api_key`, session state, or messages. Nor
/// any host-side plugin state: a plugin's `host-store` file, its
/// `plugin_send` loop guard, and its spent session budget all survive,
/// deliberately — see `Agent::reload_extensions`.
///
/// The three prerequisites the previous version of this comment named
/// as missing are in place, which is what made the extension half
/// possible: `ToolRegistry::unregister_plugin` (so a reload can remove
/// as well as add, and re-registering the same names does not hit
/// `register_external`'s collision refusal), `crate::wasm::generation`
/// (so an `Arc<dyn Tool>` clone already handed out cannot keep calling
/// the instance that was replaced — it refuses in-band instead), and
/// load-before-unregister ordering (so nothing waits on the bridge
/// mutex a turn may be holding: the reload never takes it). The
/// wasmtime `Store` and its epoch ticker are not leaked per reload
/// either — the ticker holds a `Weak<Engine>` and exits when the last
/// bridge `Arc` drops.
/// The `/reload` report line's extensions clause.
///
/// Pulled out as a pure function because it is where the only bug this
/// line has had actually lived, and `handle_reload` itself has no test
/// seam — `Term` is `Terminal<CrosstermBackend<Stdout>>`, not a
/// `TestBackend`.
///
/// There are two distinct reasons `ext_report` can be `None`, and they
/// need different words:
///
/// - **The agent is mid-turn.** It is MOVED OUT of the slot for the
///   duration of a turn, so a `/reload` typed while the model is
///   streaming finds it empty and reloads nothing at all — not skills,
///   not hooks, not extensions. This used to fall through to the
///   config-parse message below and report
///   "extensions unchanged (config.toml did not parse)" against a
///   perfectly valid config, sending the user to debug TOML when the
///   real answer was "wait for the turn".
/// - **`config.toml` genuinely failed to parse**, which the note
///   underneath the line spells out.
///
/// Saying "unchanged" rather than nothing keeps the habit that made the
/// extension reload possible in the first place: the line always states
/// what it did NOT do. It just has to state it truthfully.
fn reload_extensions_clause(
    ext_report: Option<&crate::agent::build::ExtensionReloadReport>,
    agent_busy: bool,
) -> String {
    match ext_report {
        Some(r) => r.line(),
        None if agent_busy => {
            "nothing reloaded (a turn is in flight — run /reload again once it finishes)"
                .to_string()
        }
        None => "extensions unchanged (config.toml did not parse)".to_string(),
    }
}

/// Pulled out of `handle_reload` for testability (ORC-02 / WR-01):
/// `ToolRegistry::orchestrator()` is deliberately a closed list so
/// `write`/`edit` and plugin tools can never leak in. A plugin tool registered
/// straight into the LIVE registry by a `/reload` while orchestrator mode
/// is active would be callable from orchestrator mode, defeating that
/// guarantee. Apply the reload to the SAVED pre-orchestrator registry
/// instead, leaving the live restricted registry untouched, so the
/// reloaded plugin tools reappear when the user toggles orchestrator mode
/// back off.
fn reload_extensions_guarded(
    app: &mut App,
    a: &mut Agent,
    exts: &[crate::config::ExtensionConfig],
) -> crate::agent::build::ExtensionReloadReport {
    if app.orchestrator {
        let mut saved = app
            .saved_registry
            .take()
            .unwrap_or_else(|| a.registry.clone());
        std::mem::swap(&mut a.registry, &mut saved);
        let report = a.reload_extensions(exts);
        std::mem::swap(&mut a.registry, &mut saved);
        app.saved_registry = Some(saved);
        // `reload_extensions` set `context.tools` and the plugin dispatch
        // from the registry that was swapped in (the saved one) — reset
        // both to the restricted registry that is actually live.
        a.context.tools = a.registry.all_specs();
        a.install_plugin_dispatch();
        report
    } else {
        a.reload_extensions(exts)
    }
}

// ── /goal and /loop ───────────────────────────────────────────────────
//
// The logic (parsing, prompts, verdicts, scheduling) lives in
// `crate::goal` and `crate::loops`; these functions only connect it to
// the TUI's turn lifecycle: judge a turn when it ends, start the next
// one from the tick when the session is idle.

/// What a goal evaluation sends back: the goal generation it was made
/// for, the tool calls of the judged turn, the blocker the turn asked
/// about if any (a decision only the user can make), and the verdict.
type GoalEvalResult = (
    u64,
    usize,
    Option<String>,
    Result<(crate::goal::Evaluation, crate::event::Usage), String>,
);

fn usage_tokens(u: &crate::event::Usage) -> u64 {
    u64::from(u.input_tokens) + u64::from(u.output_tokens)
}

fn dim_line(term: &mut Term, text: &str) -> Result<()> {
    insert_line(term, Line::from(vec![Span::styled(text.to_string(), Style::default().fg(Color::DarkGray))]))
}

fn goal_line(term: &mut Term, text: &str, color: Color) -> Result<()> {
    insert_line(term, Line::from(vec![Span::styled(text.to_string(), Style::default().fg(color))]))
}

/// `/goal` status, as lines. Pure so it can be tested.
fn goal_status_lines(app: &App, now: std::time::Instant) -> Vec<String> {
    use crate::goal::format_duration as fd;
    let mut out = Vec::new();
    if let Some(p) = &app.goal_prep {
        out.push(format!("◎ aligning goal (not started): {}", p.condition));
        out.push("  the alignment interview is asking; nothing runs until you confirm".into());
        if let Some(g) = &p.previous {
            out.push(format!("  replaces the goal: {} (resumes if you cancel)", g.condition));
        }
        return out;
    }
    if let Some(g) = &app.goal {
        out.push(format!("◎ goal: {}", g.condition));
        if let Some(a) = &g.agreement {
            for l in a.lines().into_iter().skip(1) {
                out.push(format!("  {l}"));
            }
        }
        let mut l = format!(
            "  running {} · {} turn(s) evaluated · {} tokens",
            fd(now.duration_since(g.started)),
            g.turns_evaluated,
            g.spent(usage_tokens(&app.usage))
        );
        if app.goal_eval.is_some() {
            l.push_str(" · checking now");
        }
        out.push(l);
        if let Some(r) = &g.last_reason {
            out.push(format!("  last check: {r}"));
        }
        if let Some(p) = &g.paused {
            out.push(format!("  paused: {p} — send a message to resume, or /goal clear"));
        }
        if let Some(t) = g.retry_at {
            out.push(format!("  retrying in {}", fd(t.saturating_duration_since(now))));
        }
    } else if let Some(d) = &app.goal_done {
        out.push(format!(
            "no active goal · last goal {}: {}",
            if d.achieved { "achieved" } else { "failed" },
            d.condition
        ));
        out.push(format!(
            "  {} · {} turn(s) · {} tokens — {}",
            fd(d.elapsed),
            d.turns,
            d.tokens,
            d.reason
        ));
    } else {
        out.push("No goal set.".into());
        out.push(crate::goal::USAGE.into());
    }
    out
}

fn loop_status_lines(app: &App, now: std::time::Instant) -> Vec<String> {
    let Some(l) = &app.loop_state else {
        return vec!["No loop running.".into(), crate::loops::USAGE.into()];
    };
    let prompt = l.prompt.clone().unwrap_or_else(|| {
        let (_, src) = crate::loops::default_prompt(&app.cwd);
        format!("({src})")
    });
    let mut out = vec![format!("⟳ loop {} · {} iteration(s) · {}", l.describe_pace(), l.iterations, prompt)];
    match l.next_fire {
        Some(t) => out.push(format!(
            "  next in {}",
            crate::loops::human(std::time::Duration::from_secs(t.saturating_duration_since(now).as_secs()))
        )),
        None => out.push("  iteration running".into()),
    }
    if let Some(r) = &l.last_reason {
        out.push(format!("  last: {r}"));
    }
    out.push("  /loop stop, or Esc on an empty prompt, ends it".into());
    out
}

/// The shared agent status check, for the agents strip's header.
fn agent_watch_text(app: &App, now: std::time::Instant) -> Option<String> {
    if !app.agent_watch.active() {
        return None;
    }
    Some(match app.agent_watch.next_check() {
        Some(t) => format!(
            "⊙ next check {}",
            crate::goal::format_duration(std::time::Duration::from_secs(t.saturating_duration_since(now).as_secs()))
        ),
        None => "⊙ checking…".to_string(),
    })
}

/// Footer segments for an active goal and loop.
fn goal_loop_segments(app: &App, now: std::time::Instant) -> Vec<String> {
    let mut out = Vec::new();
    // The agents strip's header shows the shared status check; the
    // footer only does when there is no strip to show it.
    if app.agents_view.is_empty() {
        if let Some(w) = agent_watch_text(app, now) {
            out.push(w);
        }
    }
    if app.background_pending {
        out.push(if live_agents(crate::agent_registry::global().as_deref()) > 0 {
            "◐ to background after agents report".to_string()
        } else {
            "◐ to background after this turn".to_string()
        });
    }
    if app.goal_prep.is_some() {
        out.push("◎ goal: aligning".to_string());
    }
    if let Some(g) = &app.goal {
        out.push(if g.paused.is_some() {
            "◎ goal paused".to_string()
        } else {
            format!("◎ goal {}", crate::goal::format_duration(now.duration_since(g.started)))
        });
    }
    if let Some(l) = &app.loop_state {
        let pace = match l.pace {
            crate::loops::Pace::Fixed(d) => crate::loops::human(d),
            crate::loops::Pace::SelfPaced => "auto".into(),
        };
        out.push(match l.next_fire {
            Some(t) => {
                let left = t.saturating_duration_since(now).as_secs();
                format!("⟳ loop {pace} · next {}", crate::goal::format_duration(std::time::Duration::from_secs(left)))
            }
            None => format!("⟳ loop {pace} · running"),
        });
    }
    out
}

/// `  · ◎ <goal>` (or `  · ⟳ <loop prompt>`) for the footer's first
/// line, fitted into `room` terminal columns. `None` when there is
/// nothing to show or no room for a useful part of it.
fn footer_brief(app: &App, room: usize) -> Option<String> {
    let (mark, text) = if let Some(g) = &app.goal {
        ("◎", g.condition.clone())
    } else if let Some(l) = &app.loop_state {
        ("⟳", l.prompt.clone().unwrap_or_else(|| "loop.md / maintenance prompt".into()))
    } else {
        return None;
    };
    let prefix = format!("  · {mark} ");
    let prefix_w = unicode_width::UnicodeWidthStr::width(prefix.as_str());
    // Below this, a sliver of the goal says nothing.
    if room < prefix_w + 8 {
        return None;
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(format!("{prefix}{}", fit_width(&text, room - prefix_w)))
}

/// `s` cut to `cols` terminal columns, with `…` when cut. Wide (CJK)
/// characters count as two.
fn fit_width(s: &str, cols: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    if cols == 0 {
        return String::new();
    }
    if s.width() <= cols {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw + 1 > cols {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

fn abort_goal_eval(app: &mut App) {
    if let Some(t) = app.goal_eval.take() {
        t.abort();
    }
}

// ── /goal's preflight alignment interview ───────────────────────────
//
// `/goal <condition>` no longer starts on the condition alone. The
// condition goes through a short, read-only alignment interview
// (`crate::goal::run_interview`) whose answers become a goal agreement:
// outcome, out of scope, assumptions, and every mandatory criterion
// with the evidence that proves it. Only an explicit "confirm" answer
// starts the goal — with the agreement carried by the kickoff, every
// continuation and the evaluator, so all three judge the same criteria.
//
// The interview runs in its own task and reports through `rx`; this
// code only moves state on a tick. Nothing here writes to the
// repository: `crate::goal::scout` reads a few files and the only actor
// is the user, through the `ask_user` overlay that is already available
// before automation starts.

/// A `/goal` waiting on its alignment interview.
struct GoalPrep {
    condition: String,
    /// Text that came with the command (an inline `/goal` line): it goes
    /// out with the kickoff, once confirmed — never before.
    preamble: String,
    /// The goal this one replaces, restored if the interview is
    /// cancelled. Taken out of `app.goal` meanwhile, so none of it can
    /// drive a turn during the interview.
    previous: Option<crate::goal::Goal>,
    /// What the conversation already settled when the interview began
    /// (the check it names, the area it is about), so those are not
    /// asked about. Read once, here: the conversation goes on changing
    /// and a mid-interview read would be another moving part.
    scout: crate::goal::Scout,
    tx: tokio::sync::mpsc::UnboundedSender<crate::goal::InterviewEvent>,
    rx: tokio::sync::mpsc::UnboundedReceiver<crate::goal::InterviewEvent>,
}

/// What one tick of the interview did: lines for scrollback, and the
/// kickoff prompt once the goal may start.
#[derive(Default)]
struct GoalPrepTick {
    lines: Vec<(String, Color)>,
    kickoff: Option<String>,
}

fn prep_color(line: &str) -> Color {
    if line.starts_with('◎') {
        Color::Magenta
    } else {
        Color::DarkGray
    }
}

/// The state half of starting the interview: moves the current goal out
/// of the way (remembered for cancel) and opens the event channel. The
/// caller then spawns `crate::goal::run_interview` on it.
fn begin_goal_prep(
    app: &mut App,
    condition: String,
    preamble: String,
    scout: crate::goal::Scout,
) -> Vec<(String, Color)> {
    abort_goal_eval(app);
    app.goal_gen += 1;
    // A kickoff that had not started yet belongs to the goal this one
    // replaces, and must never run under the new agreement.
    app.goal_kickoff = None;
    let mut previous = app.goal.take();
    // A second `/goal` while the first is still being aligned: the goal
    // being replaced is the one the first interview was replacing.
    if let Some(old) = app.goal_prep.take() {
        previous = old.previous.or(previous);
    }
    // The questions go through the same overlay as a model's
    // `ask_user`; one left open by the previous interview (or by a turn
    // that is going away) must not block this one.
    close_open_ask_user(app);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.goal_prep = Some(GoalPrep { condition: condition.clone(), preamble, previous, scout, tx, rx });
    let mut lines = vec![(
        format!("◎ goal not set yet — aligning it first: {condition}"),
        Color::Magenta,
    )];
    lines.push((
        "  read-only scouting of the repository and the conversation, then only what they leave open \
         · nothing runs until you confirm · Esc or /goal clear cancels"
            .to_string(),
        Color::DarkGray,
    ));
    if let Some(g) = app.goal_prep.as_ref().and_then(|p| p.previous.as_ref()) {
        lines.push((
            format!("  it replaces the goal <{}>: that goal waits, and resumes if you cancel", g.condition),
            Color::DarkGray,
        ));
    }
    lines
}

/// Answer the open `ask_user` overlay as cancelled. Only the interview
/// path calls this, and only when the interview itself is going away;
/// on a model's question it is a cancelled answer, which the tool
/// already reports as such.
fn close_open_ask_user(app: &mut App) -> bool {
    match app.ask_user.take() {
        Some(p) => {
            p.request.answer(crate::tool::ask_user::AskUserReply::Cancelled);
            true
        }
        None => false,
    }
}

/// The state half of [`poll_goal_prep`]: drain what the interview
/// reported, and — on a confirmation only — install the goal and hand
/// back its kickoff prompt.
fn goal_prep_tick(app: &mut App, idle: bool) -> GoalPrepTick {
    let mut out = GoalPrepTick::default();
    let mut done = None;
    if let Some(p) = app.goal_prep.as_mut() {
        while let Ok(ev) = p.rx.try_recv() {
            match ev {
                crate::goal::InterviewEvent::Lines(ls) => {
                    out.lines.extend(ls.into_iter().map(|l| {
                        let c = prep_color(&l);
                        (l, c)
                    }));
                }
                crate::goal::InterviewEvent::Done(o) => {
                    done = Some(o);
                    break;
                }
            }
        }
    }
    let Some(outcome) = done else { return out };
    let Some(prep) = app.goal_prep.take() else { return out };
    use crate::goal::InterviewOutcome;
    match outcome {
        InterviewOutcome::Confirmed(a) => {
            app.goal_gen += 1;
            let mut g = crate::goal::Goal::new(prep.condition.clone(), usage_tokens(&app.usage), app.goal_gen);
            g.agreement = Some(a.clone());
            app.goal = Some(g);
            out.lines.push((format!("◎ goal set: {}", prep.condition), Color::Green));
            out.lines.push((
                "  confirmed — judged after every turn against the agreement · /goal for status · /goal clear to stop"
                    .into(),
                Color::DarkGray,
            ));
            let kickoff = crate::goal::kickoff_prompt_with(&prep.condition, Some(&a));
            if !idle {
                // A turn started before this goal is still running: it
                // must not be judged for the new goal when it ends, and
                // the kickoff waits for an idle session (which clears
                // this pause when it runs).
                if let Some(g) = app.goal.as_mut() {
                    g.paused = Some("waiting for the running turn to end".into());
                }
                out.lines.push((
                    "  (a turn is still running — the goal starts when it ends)".into(),
                    Color::DarkGray,
                ));
            }
            out.kickoff = Some(if prep.preamble.is_empty() {
                kickoff
            } else {
                format!("{}\n\n{kickoff}", prep.preamble)
            });
        }
        InterviewOutcome::Cancelled(why) => {
            out.lines.push((format!("◎ goal not started — {why}"), Color::Yellow));
            out.lines.extend(restore_previous_goal(app, prep.previous, &prep.condition));
        }
        InterviewOutcome::Unavailable(e) => {
            out.lines.push((
                format!("◎ goal not started — the alignment interview needs an interactive session: {e}"),
                Color::Yellow,
            ));
            out.lines.extend(restore_previous_goal(app, prep.previous, &prep.condition));
        }
    }
    out
}

/// Put back the goal an interview was replacing.
fn restore_previous_goal(
    app: &mut App,
    previous: Option<crate::goal::Goal>,
    unstarted: &str,
) -> Vec<(String, Color)> {
    let Some(mut g) = previous else {
        return vec![(
            format!("  nothing was started for: {unstarted}"),
            Color::DarkGray,
        )];
    };
    app.goal_gen += 1;
    g.generation = app.goal_gen;
    let condition = g.condition.clone();
    let paused = g.paused.is_some();
    app.goal = Some(g);
    let mut out = vec![(format!("  the previous goal is still set: {condition}"), Color::Magenta)];
    out.push(if paused {
        ("  it stays paused — send a message to resume, or /goal clear".into(), Color::DarkGray)
    } else {
        ("  it is set again — send a message to continue it, or /goal clear".into(), Color::DarkGray)
    });
    out
}

/// Print what an interview step produced.
fn print_prep_lines(term: &mut Term, lines: Vec<(String, Color)>) -> Result<()> {
    for (l, c) in lines {
        goal_line(term, &l, c)?;
    }
    Ok(())
}

/// What the conversation already settled, read off the agent's context
/// without blocking the tick. Read-only; an empty scout when the agent
/// is busy or absent, which only means the interview asks more.
fn goal_scout(agent_slot: &Arc<Mutex<Option<Agent>>>) -> crate::goal::Scout {
    let Ok(guard) = agent_slot.try_lock() else { return crate::goal::Scout::default() };
    match guard.as_ref() {
        Some(a) => crate::goal::scout_conversation(&a.context, 12),
        None => crate::goal::Scout::default(),
    }
}

/// Start the interview task for the prep just begun. From that moment
/// the user is at the keyboard, so a stale "unattended" flag from a
/// goal turn must not refuse every question.
fn spawn_goal_interview(app: &mut App) {
    let Some(p) = app.goal_prep.as_ref() else { return };
    app.ask_user_tool.set_unattended(false);
    let tool = app.ask_user_tool.clone();
    let condition = p.condition.clone();
    let cwd = app.cwd.clone();
    let scout = p.scout.clone();
    let tx = p.tx.clone();
    tokio::spawn(async move {
        crate::goal::run_interview(tool, condition, cwd, scout, tx).await;
    });
}

/// Called on every tick; prints what the interview reported and hands
/// back the kickoff prompt once the agreement was confirmed.
fn poll_goal_prep(term: &mut Term, app: &mut App, idle: bool) -> Result<Option<String>> {
    let tick = goal_prep_tick(app, idle);
    print_prep_lines(term, tick.lines)?;
    Ok(tick.kickoff)
}

/// `/goal …`. Returns the prompt of a turn to start, if any.
fn handle_goal_cmd(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    cmd: crate::goal::GoalCmd,
) -> Result<Option<String>> {
    use crate::goal::GoalCmd;
    match cmd {
        GoalCmd::Status => {
            for l in goal_status_lines(app, std::time::Instant::now()) {
                goal_line(term, &l, Color::Magenta)?;
            }
            Ok(None)
        }
        GoalCmd::Clear => {
            abort_goal_eval(app);
            app.goal_gen += 1;
            if let Some(p) = app.goal_prep.take() {
                close_open_ask_user(app);
                app.goal_kickoff = None;
                goal_line(term, &format!("Goal alignment cancelled: {}", p.condition), Color::Magenta)?;
            }
            match app.goal.take() {
                Some(g) => goal_line(term, &format!("Goal cleared: {}", g.condition), Color::Magenta)?,
                None => goal_line(term, "No goal set", Color::DarkGray)?,
            }
            Ok(None)
        }
        GoalCmd::Set(condition) => {
            // No turn starts here: the goal is aligned with the user
            // first, and only the confirmation starts it (see
            // `goal_prep_tick`).
            let lines = begin_goal_prep(app, condition, String::new(), goal_scout(agent_slot));
            print_prep_lines(term, lines)?;
            spawn_goal_interview(app);
            Ok(None)
        }
    }
}

fn handle_loop_cmd(term: &mut Term, app: &mut App, cmd: crate::loops::LoopCmd) -> Result<()> {
    use crate::loops::{LoopCmd, LoopState, Pace};
    match cmd {
        LoopCmd::Status => {
            for l in loop_status_lines(app, std::time::Instant::now()) {
                goal_line(term, &l, Color::Magenta)?;
            }
        }
        LoopCmd::Stop => match app.loop_state.take() {
            Some(l) => {
                let _ = crate::loops::take_wakeup();
                let _ = crate::loops::take_stop_request();
                goal_line(term, &format!("⟳ loop stopped after {} iteration(s)", l.iterations), Color::Magenta)?;
            }
            None => goal_line(term, "No loop running", Color::DarkGray)?,
        },
        LoopCmd::Start { interval, prompt } => {
            let (pace, note) = match interval {
                Some(d) => {
                    let (d, note) = crate::loops::clamp_interval(d);
                    (Pace::Fixed(d), note)
                }
                None => (Pace::SelfPaced, None),
            };
            let _ = crate::loops::take_wakeup();
            let _ = crate::loops::take_stop_request();
            let replaced = app.loop_state.is_some();
            let what = match &prompt {
                Some(p) => p.clone(),
                None => crate::loops::default_prompt(&app.cwd).1,
            };
            let state = LoopState::new(prompt, pace, std::time::Instant::now());
            goal_line(
                term,
                &format!(
                    "⟳ loop {} ({}): {what}",
                    if replaced { "replaced" } else { "started" },
                    state.describe_pace()
                ),
                Color::Magenta,
            )?;
            if let Some(n) = note {
                dim_line(term, &format!("  {n}"))?;
            }
            dim_line(term, "  runs while the session is idle · /loop for status · /loop stop or Esc on an empty prompt to stop")?;
            app.loop_state = Some(state);
        }
    }
    Ok(())
}

/// `/new`, `/resume`, fork: a goal or loop belongs to its conversation.
fn end_goal_and_loop(term: &mut Term, app: &mut App, why: &str) -> Result<()> {
    abort_goal_eval(app);
    app.goal_gen += 1;
    if app.goal_prep.take().is_some() {
        close_open_ask_user(app);
        goal_line(term, &format!("Goal alignment cancelled ({why})"), Color::Magenta)?;
    }
    app.goal_kickoff = None;
    if let Some(g) = app.goal.take() {
        goal_line(term, &format!("Goal cleared ({why}): {}", g.condition), Color::Magenta)?;
    }
    if app.loop_state.take().is_some() {
        let _ = crate::loops::take_wakeup();
        goal_line(term, &format!("⟳ loop stopped ({why})"), Color::Magenta)?;
    }
    app.loop_turn = false;
    Ok(())
}

/// A loop iteration ended: schedule the next one, or end the loop.
fn after_loop_iteration(term: &mut Term, app: &mut App, cancelled: bool, error: Option<&str>) -> Result<()> {
    // `stop_loop`, from any turn — an iteration, or the user asking for
    // it in chat.
    if let Some(reason) = crate::loops::take_stop_request() {
        app.loop_turn = false;
        let _ = crate::loops::take_wakeup();
        if let Some(l) = app.loop_state.take() {
            let why = reason.map(|r| format!(" — {r}")).unwrap_or_default();
            return goal_line(term, &format!("⟳ loop ended by the model after {} iteration(s){why}", l.iterations), Color::Magenta);
        }
        return Ok(());
    }
    if !std::mem::take(&mut app.loop_turn) {
        return Ok(());
    }
    let now = std::time::Instant::now();
    let Some(l) = app.loop_state.as_mut() else {
        let _ = crate::loops::take_wakeup();
        return Ok(());
    };
    if cancelled {
        let n = l.iterations;
        app.loop_state = None;
        let _ = crate::loops::take_wakeup();
        return goal_line(term, &format!("⟳ loop stopped: iteration {n} was interrupted"), Color::Magenta);
    }
    if let Some(e) = error {
        dim_line(term, &format!("⟳ iteration {} failed: {e}", l.iterations))?;
    }
    match l.pace {
        crate::loops::Pace::Fixed(_) => {
            let left = l.next_fire.map(|t| t.saturating_duration_since(now)).unwrap_or_default();
            dim_line(term, &format!("⟳ next iteration in {}", crate::goal::format_duration(left)))
        }
        crate::loops::Pace::SelfPaced => {
            let req = crate::loops::take_wakeup();
            if l.after_self_paced_iteration(req, now) {
                let left = l.next_fire.map(|t| t.saturating_duration_since(now)).unwrap_or_default();
                let reason = l.last_reason.clone().unwrap_or_default();
                dim_line(
                    term,
                    &format!("⟳ next iteration in {} — {reason}", crate::loops::human(std::time::Duration::from_secs(left.as_secs()))),
                )
            } else {
                let n = l.iterations;
                let reason = l.last_reason.clone();
                app.loop_state = None;
                let why = reason.map(|r| format!(" — {r}")).unwrap_or_default();
                goal_line(term, &format!("⟳ loop ended after {n} iteration(s){why}"), Color::Magenta)
            }
        }
    }
}

/// Automatic retries of one interactive user prompt after transient
/// provider errors.
const MAX_TURN_RETRIES: u32 = 2;
/// Longest wait before an automatic turn retry.
const TURN_RETRY_CAP: std::time::Duration = std::time::Duration::from_secs(60);
const TURN_RETRY_NOTE_PREFIX: &str = "provider unavailable — retrying in ";
/// Sent as the retry turn. The failed turn already put the user's
/// message (and any finished tool rounds) into context, so the retry
/// continues from there instead of repeating the message.
const TURN_RETRY_NUDGE: &str = "[The previous request failed with a temporary provider error and is being \
     retried automatically. Continue where you left off; if you had not started yet, respond to \
     my last message above.]";

/// A failed interactive turn waiting to be retried.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TurnRetry {
    at: std::time::Instant,
    /// 1-based number of this retry.
    attempt: u32,
}

/// Whether a failed turn's error is worth retrying unattended: rate
/// limits, server errors, timeouts, network trouble, a model that is
/// temporarily unavailable. Not auth, billing, bad requests, context
/// overflow, hooks, local I/O, or a stuck tool loop.
fn turn_error_is_transient(e: &str) -> bool {
    use crate::goal::{classify_error, ErrorKind};
    let e = &crate::provider::health::without_recorded_failure(e);
    let l = e.to_ascii_lowercase();
    let any = |ws: &[&str]| ws.iter().any(|w| l.contains(w));
    if l.starts_with("io error")
        || l.starts_with("session error")
        || l.starts_with("turn panic")
        || any(&[
            "aborting turn",
            "hook",
            "payment required",
            "insufficient",
            "quota",
            "usage limit",
            "invalid_request",
            "invalid request",
            "bad request",
            "error 400",
            "http 400",
            "status 400",
            " 400 ",
            "400:",
        ])
    {
        return false;
    }
    match classify_error(e) {
        ErrorKind::Transient => true,
        ErrorKind::Pause => any(&["429", "rate limit", "rate_limit", "too many requests"]),
        ErrorKind::Fatal => false,
    }
}

/// The provider's own `(retry in Ns)` hint, capped.
fn turn_retry_hint(e: &str) -> Option<std::time::Duration> {
    let i = e.find("retry in ")? + "retry in ".len();
    let rest = &e[i..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    let n: u64 = digits.parse().ok()?;
    if !rest[digits.len()..].starts_with('s') {
        return None;
    }
    Some(std::time::Duration::from_secs(n.max(1)).min(TURN_RETRY_CAP))
}

/// Decide whether a failed turn is retried, given the retries already
/// spent on this prompt.
fn plan_turn_retry(e: &str, done: u32, now: std::time::Instant) -> Option<TurnRetry> {
    if done >= MAX_TURN_RETRIES || !turn_error_is_transient(e) {
        return None;
    }
    let attempt = done + 1;
    let d = turn_retry_hint(e).unwrap_or_else(|| crate::goal::retry_delay(attempt)).min(TURN_RETRY_CAP);
    Some(TurnRetry { at: now + d, attempt })
}

fn turn_retry_note(r: &TurnRetry, now: std::time::Instant) -> String {
    let left = r.at.saturating_duration_since(now);
    let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
    format!("{TURN_RETRY_NOTE_PREFIX}{secs}s (Esc cancels)")
}

fn is_turn_retry_note(n: &str) -> bool {
    n.starts_with(TURN_RETRY_NOTE_PREFIX)
}

fn clear_turn_retry_note(app: &mut App) {
    if app.status_note.as_deref().is_some_and(is_turn_retry_note) {
        app.status_note = None;
    }
}

fn cancel_turn_retry(app: &mut App) {
    app.turn_retry = None;
    clear_turn_retry_note(app);
}

/// A turn ended with a goal set: triage it, or retry / pause / clear on
/// a failure.
async fn after_goal_turn(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    cancelled: bool,
    error: Option<String>,
) -> Result<()> {
    use crate::goal::{classify_error, retry_delay, ErrorKind, MAX_RETRIES};
    let Some(g) = app.goal.as_mut() else { return Ok(()) };
    if g.paused.is_some() {
        return Ok(());
    }
    if cancelled {
        g.paused = Some("the turn was interrupted".into());
        return goal_line(term, "◎ goal paused (turn interrupted) — send a message to resume, or /goal clear", Color::Yellow);
    }
    if let Some(e) = error {
        match classify_error(&e) {
            ErrorKind::Fatal => {
                let c = g.condition.clone();
                app.goal = None;
                app.goal_gen += 1;
                goal_line(term, &format!("Goal cleared after an unrecoverable error: {e}"), Color::Red)?;
                return dim_line(term, &format!("  goal was: {c} — fix the cause, then run /goal again to continue"));
            }
            ErrorKind::Pause => {
                g.paused = Some(format!("error: {e}"));
                return goal_line(term, "◎ goal paused after an error that a retry would repeat — send a message to resume", Color::Yellow);
            }
            ErrorKind::Transient => {
                g.retries += 1;
                if g.retries > MAX_RETRIES {
                    g.paused = Some(format!("{MAX_RETRIES} retries failed: {e}"));
                    return goal_line(term, &format!("◎ goal paused after {MAX_RETRIES} failed retries — send a message to resume"), Color::Yellow);
                }
                let d = retry_delay(g.retries);
                g.retry_at = Some(std::time::Instant::now() + d);
                g.last_reason = Some(format!("the last turn failed: {e}"));
                return goal_line(
                    term,
                    &format!("◎ Goal still active — retrying in {} ({}/{MAX_RETRIES})", crate::goal::format_duration(d), g.retries),
                    Color::Yellow,
                );
            }
        }
    }
    // Background agents still running: their reports arrive as a new
    // turn, which is judged when it ends.
    let live = live_agents(crate::agent_registry::global().as_deref());
    if live > 0 {
        return dim_line(term, &format!("◎ goal check deferred: {} still running", agents_phrase(live)));
    }
    spawn_goal_eval(app, agent_slot).await;
    Ok(())
}

async fn spawn_goal_eval(app: &mut App, agent_slot: &Arc<Mutex<Option<Agent>>>) {
    let Some(g) = app.goal.as_ref() else { return };
    let condition = g.condition.clone();
    let generation = g.generation;
    // The confirmed agreement goes to the evaluator too: the same
    // criteria the model was given, and the evidence each one needs.
    let agreement = g.agreement.clone();
    let (model, base_url, api_key, transcript, blocked) = {
        let guard = agent_slot.lock().await;
        let Some(a) = guard.as_ref() else { return };
        let start = crate::goal::kickoff_index(&a.context, &condition);
        (
            a.model.clone(),
            a.base_url.clone(),
            a.api_key.clone(),
            crate::goal::transcript(&a.context, start),
            // Asked for a decision during unattended automation: pausing
            // with the model's own words beats three more turns saying it.
            crate::goal::blocked_on_user(&a.context, start),
        )
    };
    // The evaluator can run on a cheaper model of the same endpoint.
    let model = std::env::var("NANOPI_GOAL_MODEL").ok().filter(|m| !m.trim().is_empty()).unwrap_or(model);
    let provider = session_provider(app, &base_url, &api_key, &model);
    let tool_calls = app.turn_tool_calls;
    app.goal_eval = Some(tokio::spawn(async move {
        let r = crate::goal::evaluate_with(provider.as_ref(), &condition, agreement.as_ref(), &transcript).await;
        (generation, tool_calls, blocked, r)
    }));
    app.status_note = Some("◎ checking the goal…".into());
}

/// Called on every tick. Returns the prompt of a turn to start: a goal
/// continuation or retry, or a loop iteration.
async fn poll_goal_and_loop(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    idle: bool,
) -> Result<Option<String>> {
    use crate::goal::{Verdict, NO_PROGRESS_LIMIT};
    let now = std::time::Instant::now();
    // 0. `/goal`'s preflight alignment interview. Nothing of the goal
    // exists until the user confirms it; the loop does not fire into a
    // half-aligned goal either.
    if let Some(prompt) = poll_goal_prep(term, app, idle)? {
        app.goal_kickoff = Some(prompt);
    }
    if app.goal_prep.is_some() {
        return Ok(None);
    }
    if let Some(text) = app.goal_kickoff.take() {
        if idle && app.ask_user.is_none() {
            // The first turn starts now: the waiting pause is over and
            // there is no verdict to continue from yet.
            if let Some(g) = app.goal.as_mut() {
                g.paused = None;
                g.last_reason = None;
            }
            return Ok(Some(text));
        }
        app.goal_kickoff = Some(text);
        return Ok(None);
    }
    // 1. A finished goal evaluation.
    if let Some(task) = app.goal_eval.take() {
        if !task.is_finished() {
            app.goal_eval = Some(task);
        } else {
            if app.status_note.as_deref() == Some("◎ checking the goal…") {
                app.status_note = None;
            }
            let Ok((generation, tool_calls, blocked, result)) = task.await else { return Ok(None) };
            let Some(g) = app.goal.as_mut() else { return Ok(None) };
            // Replaced or cleared meanwhile, or the user already started
            // another turn (judged when it ends).
            if g.generation != generation || !idle {
                return Ok(None);
            }
            match result {
                Err(e) => {
                    g.paused = Some(e.clone());
                    goal_line(term, &format!("◎ goal paused — {e}"), Color::Yellow)?;
                    dim_line(term, "  send a message to resume, or /goal clear")?;
                }
                Ok((eval, usage)) => {
                    g.eval_tokens += usage_tokens(&usage);
                    g.turns_evaluated += 1;
                    g.retries = 0;
                    g.last_reason = Some(eval.reason.clone());
                    let reason = if eval.reason.is_empty() { "(no reason given)".to_string() } else { eval.reason.clone() };
                    match eval.verdict {
                        Verdict::Met | Verdict::Impossible => {
                            let achieved = eval.verdict == Verdict::Met;
                            let g = app.goal.take().expect("checked above");
                            app.goal_gen += 1;
                            let done = crate::goal::Finished {
                                condition: g.condition.clone(),
                                achieved,
                                reason: reason.clone(),
                                elapsed: now.duration_since(g.started),
                                turns: g.turns_evaluated,
                                tokens: g.spent(usage_tokens(&app.usage)),
                            };
                            if achieved {
                                goal_line(term, &format!("◎ Goal achieved: {}", g.condition), Color::Green)?;
                            } else {
                                goal_line(term, &format!("◎ Goal failed — judged impossible: {}", g.condition), Color::Red)?;
                            }
                            dim_line(
                                term,
                                &format!(
                                    "  {reason} ({} · {} turn(s) · {} tokens)",
                                    crate::goal::format_duration(done.elapsed),
                                    done.turns,
                                    done.tokens
                                ),
                            )?;
                            app.goal_done = Some(done);
                        }
                        Verdict::NotMet if blocked.is_some() => {
                            // A new blocker the model cannot clear alone.
                            // Pause with what it asked for; the goal,
                            // its progress and its agreement stay.
                            let what = blocked.clone().unwrap_or_default();
                            g.paused = Some(format!("needs your decision: {what}"));
                            g.last_reason = Some(format!("blocked: {what}"));
                            goal_line(
                                term,
                                "◎ goal paused — a turn asked you for a decision automation may not ask",
                                Color::Yellow,
                            )?;
                            dim_line(term, &format!("  it needs: {what}"))?;
                            dim_line(
                                term,
                                "  progress and the agreement are kept — send a message to resume, or /goal clear",
                            )?;
                        }
                        Verdict::NotMet => {
                            g.no_progress = if tool_calls == 0 { g.no_progress + 1 } else { 0 };
                            if g.no_progress >= NO_PROGRESS_LIMIT {
                                g.paused = Some(format!("{NO_PROGRESS_LIMIT} turns in a row without tool use"));
                                goal_line(
                                    term,
                                    &format!("◎ goal paused: {NO_PROGRESS_LIMIT} turns in a row made no progress (no tool use)"),
                                    Color::Yellow,
                                )?;
                                dim_line(term, &format!("  last check: {reason} — send a message to resume, or /goal clear"))?;
                            } else {
                                dim_line(term, &format!("◎ not yet: {reason}"))?;
                                return Ok(Some(crate::goal::continue_prompt_with(
                                    &g.condition,
                                    &reason,
                                    g.agreement.as_ref(),
                                )));
                            }
                        }
                    }
                }
            }
            return Ok(None);
        }
    }
    if !idle || app.goal_eval.is_some() {
        return Ok(None);
    }
    let modal = app.sudo_pending.is_some()
        || app.ask_user.is_some()
        || app.profile_wizard.is_some()
        || app.account_editor.is_some()
        || app.backup_prompt.is_some()
        || app.backup_import.is_some()
        || app.profile_editor.is_some() || app.profile_picker.is_some()
        || app.summarize_task.is_some()
        || app.command_task.is_some()
        || app.pending_fork.is_some()
        || app.capture != CaptureMode::None;
    if modal {
        return Ok(None);
    }
    // Back from the background: the step the worker owed.
    if let Some(act) = app.goal_restore.take() {
        if app.goal.as_ref().is_some_and(|g| g.paused.is_none()) {
            match act {
                GoalRestore::Triage(tool_calls) => {
                    app.turn_tool_calls = tool_calls;
                    spawn_goal_eval(app, agent_slot).await;
                    return Ok(None);
                }
                GoalRestore::Prompt(p) => return Ok(Some(p)),
            }
        }
    }
    // 2. A goal retry that came due.
    if let Some(g) = app.goal.as_mut() {
        if g.paused.is_none() && g.retry_at.is_some_and(|t| now >= t) {
            g.retry_at = None;
            let why = g.last_reason.clone().unwrap_or_default();
            return Ok(Some(crate::goal::retry_prompt(&g.condition, &why)));
        }
        if g.paused.is_none() && g.retry_at.is_some() {
            return Ok(None);
        }
    }
    // 3. The loop.
    let pace = app.loop_state.as_ref().map(|l| l.pace);
    let want_tool = pace == Some(crate::loops::Pace::SelfPaced);
    sync_wakeup_tool(app, agent_slot, pace);
    let Some(l) = app.loop_state.as_mut() else { return Ok(None) };
    if l.expired(now) {
        let n = l.iterations;
        app.loop_state = None;
        goal_line(term, &format!("⟳ loop expired after 7 days ({n} iterations)"), Color::Magenta)?;
        return Ok(None);
    }
    if !l.due(now) {
        return Ok(None);
    }
    if want_tool && !app.wakeup_tool_on {
        // The agent was busy; register the tool first, fire next tick.
        return Ok(None);
    }
    let prompt = match &l.prompt {
        Some(p) => p.clone(),
        None => crate::loops::default_prompt(&app.cwd).0,
    };
    let _ = crate::loops::take_wakeup();
    l.fired(now);
    let text = crate::loops::iteration_prompt(&prompt, l.pace, l.iterations);
    app.loop_turn = true;
    Ok(Some(text))
}

/// Keep `schedule_wakeup` on the agent exactly while a self-paced loop
/// runs. Re-checked every idle tick because `/model`, `/reload` and
/// profile switches rebuild the agent's tool set.
fn sync_wakeup_tool(app: &mut App, agent_slot: &Arc<Mutex<Option<Agent>>>, pace: Option<crate::loops::Pace>) {
    if pace.is_none() && !app.wakeup_tool_on {
        return;
    }
    let Ok(mut guard) = agent_slot.try_lock() else { return };
    let Some(a) = guard.as_mut() else { return };
    if crate::loops::sync_tools(&mut a.registry, pace) {
        a.context.tools = a.registry.all_specs();
    }
    // "Loop tools are registered": what the next fire waits for.
    let wanted = match pace {
        Some(crate::loops::Pace::SelfPaced) => crate::loops::TOOL_NAME,
        Some(_) => crate::loops::STOP_TOOL_NAME,
        None => "",
    };
    app.wakeup_tool_on = !wanted.is_empty() && a.registry.get(wanted).is_some();
}

// ── shared agent status check ─────────────────────────────────────────

/// One worker's timeline reader and its last view (design §2.4). Memory only.
pub struct AgentTimelineCache {
    dir: std::path::PathBuf,
    /// Reader and line buffer. `None` while a read is running on the blocking
    /// pool; they come back with the result.
    state: Option<(crate::agent::worker_timeline::TimelineReader, Vec<crate::agent::worker_timeline::TimelineLine>)>,
    /// The read in flight, if any.
    pending: Option<tokio::task::JoinHandle<TimelineRead>>,
    /// When the journal was last read; gates the next read (1 s / 5 s).
    last_read: Option<std::time::Instant>,
    /// The last view. `None` for a legacy worker (no journal on disk).
    pub view: Option<crate::agent::worker_timeline::LiveView>,
    /// Retry counters derived from the journal (`agent_watch::retry_counters`).
    pub counters: (u64, u64, u64),
    /// p90 of the active tool/job (its own tool, class and mode) from the
    /// local baseline, when known (finding 19).
    pub tool_p90: Option<u64>,
    /// Reconciled unknown share, unknown ms and coverage ms (`unknown_high`).
    pub unknown: Option<(Option<f64>, u64, u64)>,
    /// Calls already recorded to the baseline (keyed hashes, memory only).
    pub recorded: crate::agent_watch::RecordedCalls,
    /// Consecutive edit/write failures and identical failing calls, read
    /// from the transcript tail (`agent_watch::failure_runs`). Memory only.
    pub failure_runs: (u64, u64),
    /// `unknown_high` share computed from the in-memory lines (finding 10).
    /// Travels with the read like `recorded`.
    unknown_cache: crate::agent_watch::UnknownCache,
}

/// What one blocking timeline read hands back to the UI tick.
type TimelineRead = (
    crate::agent::worker_timeline::TimelineReader,
    Vec<crate::agent::worker_timeline::TimelineLine>,
    crate::agent::worker_timeline::LiveView,
    (u64, u64, u64),
    (u64, u64),
    Option<u64>,
    Option<(Option<f64>, u64, u64)>,
    crate::agent_watch::RecordedCalls,
    crate::agent_watch::UnknownCache,
);

/// `~/.nanopi/cache`, where the local baseline and its key live (design §3.2).
fn baseline_dir() -> Option<std::path::PathBuf> {
    crate::paths::nanopi_home().map(|h| h.join("cache"))
}

/// Repo label for the baseline scope: the worker's working directory from its
/// transcript `session` line. Hashed by the caller before use; never stored.
/// Without a session line the worker directory itself stands in.
fn repo_label(dir: &std::path::Path) -> String {
    crate::mode::agents_strip::worker_cwd(&dir.join("transcript.jsonl"))
        .unwrap_or_else(|| dir.to_string_lossy().into_owned())
}

/// Refresh the per-agent timeline caches for this tick (design §2.4). The UI
/// tick never reads files here: reads run on the blocking pool, gated by
/// `agent_watch::timeline_scan_due`, and their results are taken on a later
/// tick. The view is then copied into each `AgentInfo`.
fn poll_agent_timelines(app: &mut App, snapshot: &[crate::agent_registry::AgentEntry]) {
    let now = std::time::Instant::now();
    let visible: std::collections::HashSet<String> = app.agents_view.agents().iter()
        .filter(|a| !a.state.is_terminal())
        .map(|a| a.id.clone())
        .collect();
    app.agent_timelines.retain(|id, _| snapshot.iter().any(|e| &e.id == id));
    for entry in snapshot {
        let live = !entry.state.is_terminal();
        let is_visible = visible.contains(&entry.id);
        let cache = app.agent_timelines.entry(entry.id.clone()).or_insert_with(|| AgentTimelineCache {
            dir: entry.dir.clone(),
            state: Some((crate::agent::worker_timeline::TimelineReader::new(&entry.dir), Vec::new())),
            pending: None,
            last_read: None,
            view: None,
            counters: (0, 0, 0),
            failure_runs: (0, 0),
            tool_p90: None,
            unknown: None,
            recorded: crate::agent_watch::RecordedCalls::default(),
            unknown_cache: crate::agent_watch::UnknownCache::default(),
        });
        // Collect a finished read first: it hands back the reader and lines.
        if cache.pending.as_ref().is_some_and(|h| h.is_finished()) {
            if let Some(handle) = cache.pending.take() {
                match futures_util::FutureExt::now_or_never(handle) {
                    Some(Ok((reader, lines, view, counters, runs, p90, unknown, seen, unknown_cache))) => {
                        cache.recorded = seen;
                        cache.unknown_cache = unknown_cache;
                        cache.unknown = unknown;
                        cache.tool_p90 = p90;
                        cache.counters = counters;
                        cache.failure_runs = runs;
                        cache.state = Some((reader, lines));
                        cache.view = Some(view);
                    }
                    // A panicked read lost its reader; start again from byte 0.
                    // The journal's `(proc, seq)` keys keep a repeat harmless.
                    _ => cache.state = Some((crate::agent::worker_timeline::TimelineReader::new(&cache.dir), Vec::new())),
                }
            }
        }
        if cache.pending.is_some() || !crate::agent_watch::timeline_scan_due(cache.last_read, now, is_visible, live) {
            continue;
        }
        let Some((mut reader, mut lines)) = cache.state.take() else { continue };
        cache.last_read = Some(now);
        let dir = cache.dir.clone();
        let now_mono = crate::agent::worker_timeline::mono_now();
        let key = app.agent_watchdog_key.clone_handle();
        let transcript = dir.join("transcript.jsonl");
        let mut seen = std::mem::take(&mut cache.recorded);
        let mut unknown_cache = std::mem::take(&mut cache.unknown_cache);
        cache.pending = Some(tokio::task::spawn_blocking(move || {
            let view = crate::agent_watch::read_timeline(&dir, &mut reader, &mut lines, now_mono);
            let counters = crate::agent_watch::retry_counters(&lines, now_mono);
            let runs = crate::agent_watch::failure_runs(&transcript, &key, 0);
            let base = baseline_dir();
            let local = base.as_ref().map(|b| crate::agent_watch::local_key(&b.join("baseline.key")).unwrap_or_default());
            let repo = repo_label(&dir);
            // Successful durations feed the local baseline (design §3.2,
            // §6.7): foreground calls from the transcript, job lanes from the
            // journal under `mode: "job"` (finding 19). Best-effort.
            if let (Some(base), Some(local)) = (&base, &local) {
                let path = base.join("tool-durations.json");
                let samples = crate::agent_watch::completed_durations(&transcript, local, &repo, 0);
                crate::agent_watch::update_baseline(&path, &samples, &mut seen, now_mono);
                let jobs = crate::agent_watch::completed_job_durations(&lines, &transcript, local, &repo);
                crate::agent_watch::update_baseline_mode(&path, &jobs, &mut seen, now_mono, "job");
            }
            // p90 of the span `tool_overrun` judges, by its own tool, class
            // and mode (finding 19), read back from the baseline.
            let p90 = match (&base, &local, crate::mode::agents_strip::worker_cwd(&transcript)) {
                (Some(base), Some(local), Some(_)) => crate::agent_watch::active_baseline_key(&view, &lines, &transcript)
                    .and_then(|k| crate::agent_watch::active_p90(&base.join("tool-durations.json"), local, &repo, &k)),
                _ => None,
            };
            // Reconciled unknown share (design §5.1, §3.2 unknown_high) from
            // the lines already in memory — never a full journal re-read
            // (finding 10).
            let unknown = crate::agent_watch::unknown_share(&lines, &mut unknown_cache, std::time::Instant::now());
            (reader, lines, view, counters, runs, p90, unknown, seen, unknown_cache)
        }));
    }
    // Publish the last view of each live agent into the strip. A worker with
    // no timeline keeps `live: None`, so the legacy text applies (T20).
    for info in app.agents_view.agents_mut() {
        if let Some(cache) = app.agent_timelines.get(&info.id) {
            info.live = cache.view.clone();
        }
    }
}

type AgentWatchResult = Result<(crate::agent_watch::Decision, crate::event::Usage), String>;

struct AgentWatchTask {
    handle: tokio::task::JoinHandle<AgentWatchResult>,
    statuses: Vec<crate::agent_watch::AgentStatus>,
}

/// Called on every tick: start, run and stop the one watcher that checks
/// on all live agents. Lines are queued and printed only when idle, so a
/// check never cuts into a streaming reply.
fn poll_agent_watch(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    idle: bool,
) -> Result<bool> {
    use crate::agent_watch::{Step, RETRY_DELAY};
    let now = std::time::Instant::now();
    if let Ok(g) = agent_slot.try_lock() {
        if let Some(a) = g.as_ref() {
            app.agent_watch_conn = Some((a.model.clone(), a.base_url.clone(), a.api_key.clone()));
        }
    }
    // A finished check: schedule the next one on the model's word.
    if app.agent_watch_task.as_ref().is_some_and(|t| t.handle.is_finished()) {
        let task = app.agent_watch_task.take().expect("checked");
        let result = futures_util::FutureExt::now_or_never(task.handle)
            .unwrap_or_else(|| Ok(Err("agent status check did not finish".into())))
            .unwrap_or_else(|e| Err(format!("agent status check failed: {e}")));
        match result {
            Ok((d, _usage)) => {
                let next = crate::goal::format_duration(d.delay);
                app.agent_watch_lines.push((format!("⊙ agents: {} running · next check in {next}", task.statuses.len()), Color::DarkGray));
                for st in &task.statuses {
                    let colour = if d.stuck.contains(&st.id) { Color::Yellow } else { Color::DarkGray };
                    let mark = if d.stuck.contains(&st.id) { " · looks stuck" } else { "" };
                    app.agent_watch_lines.push((format!("{}{mark}", crate::agent_watch::status_line(st)), colour));
                }
                if let Some(n) = &d.note {
                    app.agent_watch_lines.push((format!("  {n}"), Color::Indexed(108)));
                }
                app.agent_watch.checked(d.delay, d.note, now);
            }
            Err(e) => {
                app.agent_watch_lines.push((
                    format!("⊙ agent status check failed ({e}); next try in {}", crate::goal::format_duration(RETRY_DELAY)),
                    Color::DarkGray,
                ));
                app.agent_watch.checked(RETRY_DELAY, None, now);
            }
        }
    }
    let snap = crate::agent_registry::global().map(|r| r.snapshot()).unwrap_or_default();
    let live = snap.iter().filter(|e| !e.state.is_terminal()).count();
    // Deterministic warnings run on every tick, not only on the model's
    // schedule, so a failing worker is reported promptly. Each warning is
    // queued once per failure state (`id:warning`), so nothing repeats.
    // The scan reads files, so it runs at most once per WARNING_SCAN_INTERVAL,
    // not on every 120 ms tick. A failure still surfaces within one interval.
    if crate::agent_watch::warning_scan_due(app.agent_watch_scan_due, now, live) {
        app.agent_watch_scan_due = Some(now);
        let statuses = crate::agent_watch::snapshot(&snap, now);
        let mut thresholds = crate::agent_watch::Thresholds::from_config(&app.watchdog_cfg);
        // stream_silence: max(floor, 0.5 x the adapter's idle timeout) (design §3.2).
        let idle_secs = std::env::var("NANOPI_STREAM_IDLE_TIMEOUT_SECS").ok().and_then(|v| v.trim().parse::<u64>().ok());
        thresholds.stream_silence_ms = crate::agent_watch::stream_silence_threshold(thresholds.stream_silence_ms, idle_secs);
        let mut findings = Vec::new();
        for st in &statuses {
            // New rules supersede the legacy warning when a live view exists
            // (design §3.3); legacy workers keep `deterministic_warning`.
            let view = app.agent_timelines.get(&st.id).and_then(|c| c.view.clone());
            match view {
                Some(view) if app.watchdog_cfg.enabled => {
                    let (retries, wait, cont) = app.agent_timelines.get(&st.id).map_or((0, 0, 0), |c| c.counters);
                    let (edit, same) = app.agent_timelines.get(&st.id).map_or((0, 0), |c| c.failure_runs);
                    let ev = crate::agent_watch::Evidence {
                        agent: st.id.clone(),
                        // Suspend/resume or a wall-clock step in the live
                        // process: heartbeat rules hold off (design T25).
                        clock_jump: view.clock_jump,
                        view: Some(view),
                        retries_10m: retries,
                        retry_wait_ms: wait,
                        continuations: cont,
                        tool_has_output: app.agent_timelines.get(&st.id).and_then(|c| c.view.as_ref()).is_some_and(crate::agent_watch::tool_has_output),
                        edit_failures: edit,
                        same_call_failures: same,
                        unknown_pct: app.agent_timelines.get(&st.id).and_then(|c| c.unknown).and_then(|u| u.0),
                        unknown_ms: app.agent_timelines.get(&st.id).and_then(|c| c.unknown).map_or(0, |u| u.1),
                        coverage_ms: app.agent_timelines.get(&st.id).and_then(|c| c.unknown).map_or(0, |u| u.2),
                        tool_p90_ms: app.agent_timelines.get(&st.id).and_then(|c| c.tool_p90),
                        exiting: snap.iter().any(|e| e.id == st.id && e.finished.is_some_and(|t| now.saturating_duration_since(t) < std::time::Duration::from_secs(2))),
                        ..Default::default()
                    };
                    findings.extend(crate::agent_watch::evaluate(&ev, &thresholds));
                }
                Some(_) => {}
                None => {
                    if let Some(w) = crate::agent_watch::deterministic_warning(st) {
                        let key = format!("{}:{w}", st.id);
                        if !app.agent_watch_warned.contains(&key) {
                            app.agent_watch_lines.push((format!("⚠ {} · {w}", st.id), Color::Yellow));
                            app.agent_watch_warned.insert(key);
                        }
                    }
                }
            }
        }
        // Dedup per `(dispatch, rule, scope)` (design §3.1): each finding
        // carries its real dispatch id and span/lane scope; "watchdog" only
        // names this scan group. Notify only: nothing is cancelled, killed or
        // steered. Each report goes to the scrollback and, as one
        // batched note, to the orchestrator's outbox (the agent-report channel).
        let notices = app.agent_watchdog.observe("watchdog", &findings, now);
        for notice in notices {
            match notice {
                crate::agent_watch::Notice::Report { message, severity, .. } => {
                    let colour = if severity == crate::agent_watch::Severity::Warn { Color::Yellow } else { Color::DarkGray };
                    app.agent_watch_lines.push((format!("⊙ {message}"), colour));
                    if let Some(reg) = crate::agent_registry::global() {
                        reg.push_entry(format!("[watchdog] {message}"));
                    }
                }
                crate::agent_watch::Notice::Cleared { message, .. } => {
                    app.agent_watch_lines.push((format!("⊙ {message}"), Color::DarkGray));
                }
            }
        }
    }
    match app.agent_watch.tick(live, now) {
        Step::Nothing => {}
        Step::Started => app.agent_watch_lines.push((
            format!(
                "⊙ watching running agents — one shared status check for all of them, first in {}",
                crate::goal::format_duration(crate::agent_watch::FIRST_DELAY)
            ),
            Color::DarkGray,
        )),
        Step::Stopped => app.agent_watch_lines.push(("⊙ all agents finished — status checks stopped".into(), Color::DarkGray)),
        Step::Check => {
            let statuses = crate::agent_watch::snapshot(&snap, now);
            // The reviewer must differ from every watched model.
            // An agent with no route record runs on the parent's own model, so
            // that model counts as watched too.
            let parent = crate::tool::agent::installed_launch_spec().and_then(|s| s.parent);
            let watched: Vec<(String, String)> = statuses.iter().filter_map(|st| {
                let e = snap.iter().find(|e| e.id == st.id)?;
                Some(match (&e.route.account, &e.route.model) {
                    (Some(a), Some(m)) => (a.clone(), m.clone()),
                    _ => parent.as_ref().map(|p| (p.account_id.clone(), p.model.clone()))?,
                })
            }).collect();
            let reviewer = independent_reviewer(&watched);
            match (reviewer, statuses.is_empty()) {
                (Some(model), false) => {
                    let provider = reviewer_provider(&model);
                    let asked = statuses.clone();
                    let handle = tokio::spawn(async move { crate::agent_watch::check(provider.as_ref(), &asked).await });
                    app.agent_watch_task = Some(AgentWatchTask { handle, statuses });
                }
                (None, false) => {
                    // One line per stuck state, not one per retry: while the
                    // same agents stay live and nothing else changes, a repeat
                    // check only reschedules, without printing again. A new
                    // agent, an agent leaving, or a changed route makes the
                    // state new, so the line shows once for that state.
                    let state_key: Vec<String> = watched.iter().map(|(a, m)| format!("{a}/{m}")).collect();
                    if app.agent_watch_unavailable_seen.as_deref() != Some(&state_key) {
                        app.agent_watch_lines.push((crate::agent_watch::UNAVAILABLE_LINE.into(), Color::DarkGray));
                        app.agent_watch_unavailable_seen = Some(state_key);
                    }
                    app.agent_watch.checked(RETRY_DELAY, None, now);
                }
                _ => {
                    // A reviewer was found (or nothing is live any more): a
                    // later unavailable state may print again.
                    app.agent_watch_unavailable_seen = None;
                    app.agent_watch.checked(RETRY_DELAY, None, now);
                }
            }
        }
    }
    // Inserting scrollback clears the inline dock, even if the watcher
    // has already stopped and there will be no further animated frames.
    let wrote_scrollback = idle && !app.agent_watch_lines.is_empty();
    if wrote_scrollback {
        for (text, colour) in std::mem::take(&mut app.agent_watch_lines) {
            goal_line(term, &text, colour)?;
        }
    }
    Ok(wrote_scrollback)
}

// ── /effort ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum EffortCmd {
    Show,
    /// `None` = auto: send nothing, the model's own default.
    Set(Option<crate::agent::thinking::ThinkingLevel>),
}

const EFFORT_USAGE: &str = "usage: /effort [low | medium | high | xhigh | max | auto]   (no argument: show the current effort)";

fn parse_effort_args(arg: &str) -> Result<EffortCmd, String> {
    let a = arg.trim().to_ascii_lowercase();
    match a.as_str() {
        "" => Ok(EffortCmd::Show),
        "auto" | "default" | "off" | "none" => Ok(EffortCmd::Set(None)),
        other => other
            .parse::<crate::agent::thinking::ThinkingLevel>()
            .map(|l| EffortCmd::Set(Some(l)))
            .map_err(|()| format!("unknown effort `{arg}`\n{EFFORT_USAGE}")),
    }
}

/// The effort label for the footer and messages.
fn effort_label(level: Option<crate::agent::thinking::ThinkingLevel>) -> String {
    match level {
        None => "auto".into(),
        Some(crate::agent::thinking::ThinkingLevel::Minimal) => "minimal (= low)".into(),
        Some(l) => l.to_string(),
    }
}

/// Give a fresh TUI session its configured default, and record it so a
/// later resume is independent of changes to the global setting.
fn seed_default_effort(agent: &mut Agent, default: Option<crate::agent::thinking::ThinkingLevel>) {
    if let Some(level) = default {
        let _ = crate::session::append_entry(
            &agent.session_path,
            &crate::session::SessionEntry::ThinkingChange {
                timestamp: crate::util::time::now_iso8601(),
                from: None,
                to: Some(level.to_string()),
            },
        );
        agent.context.thinking = Some(level);
    }
}

/// Set the thinking level on the agent (from the next turn), record the
/// change in the session, and say what the model will now receive.
/// Shared by `/effort` and Shift+Tab.
async fn apply_effort(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    next: Option<crate::agent::thinking::ThinkingLevel>,
) -> Result<()> {
    let model = {
        let mut g = agent_slot.lock().await;
        let Some(a) = g.as_mut() else {
            return goal_line(term, "the agent is busy; try again when the turn ends", Color::Yellow);
        };
        let current = a.context.thinking;
        // Persisted: how hard the model was allowed to think is part of
        // why an answer looks the way it does, and without this a session
        // where the user went to `max` halfway through replays as though
        // every answer was produced under the level in force at the end.
        let _ = crate::session::append_entry(
            &a.session_path,
            &crate::session::SessionEntry::ThinkingChange {
                timestamp: crate::util::time::now_iso8601(),
                from: current.map(|l| l.to_string()),
                to: next.map(|l| l.to_string()),
            },
        );
        a.context.thinking = next;
        a.model.clone()
    };
    app.thinking = next;
    insert_line(
        term,
        Line::from(vec![Span::styled(
            format!(
                "[effort → {} · {model} receives: {}]",
                effort_label(next),
                crate::agent::thinking::describe(&model, next)
            ),
            Style::default().fg(Color::Indexed(108)).add_modifier(Modifier::ITALIC),
        )]),
    )
}

// ── /background ───────────────────────────────────────────────────────

/// What a session back from the background still owes its goal.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GoalRestore {
    /// Triage the worker's last turn (it made this many tool calls).
    Triage(usize),
    /// Run this turn next.
    Prompt(String),
}

const BACKGROUND_USAGE: &str = "usage: /background (hand the goal / loop to a background worker and quit; waits for running agents) · /background now (stop the agents and go at once) · /background cancel · /background list";

/// `/background now`: stop this run's live agents and describe them for
/// the worker — id and the brief that holds the task.
fn stop_agents_for_handoff(reg: &crate::agent_registry::AgentRegistry) -> String {
    let live: Vec<_> = reg.snapshot().into_iter().filter(|e| !e.state.is_terminal()).collect();
    reg.stop_all();
    let list = live
        .iter()
        .map(|e| format!("{} (task: {})", e.id, e.dir.join("brief.md").display()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "[background hand-off] These agents were stopped before finishing, because the session \
         moved to the background: {list}. Their reports will not arrive. Check what they \
         completed, and dispatch the unfinished work again if it is still needed."
    )
}

/// Why `/background` cannot hand off now, if it cannot.
fn background_refusal(app: &App) -> Option<String> {
    if app.goal_prep.is_some() {
        return Some(
            "◐ a /goal is still being aligned: confirm the agreement first, then /background sends it"
                .into(),
        );
    }
    let goal_live = app.goal.as_ref().is_some_and(|g| g.paused.is_none());
    if !goal_live && app.loop_state.is_none() {
        return Some(
            "◐ nothing to run in the background: start a /goal or a /loop first (a paused goal resumes with your next message)"
                .into(),
        );
    }
    if app.background_pending {
        return Some("◐ already going to the background when this turn ends".into());
    }
    None
}

/// Write the state, start the worker, and quit the TUI.
async fn hand_off_to_background(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    needs_eval: bool,
    next_goal_prompt: Option<String>,
) -> Result<()> {
    app.background_pending = false;
    let Some(home) = crate::paths::nanopi_home() else {
        return goal_line(term, "◐ cannot locate the nanopi home directory", Color::Red);
    };
    let (session_id, session_path, cwd, tokens) = {
        let g = agent_slot.lock().await;
        let Some(a) = g.as_ref() else {
            return goal_line(term, "◐ the session is busy; try /background again", Color::Red);
        };
        (a.session_id.clone(), a.session_path.clone(), a.cwd.clone(), usage_tokens(&a.usage_total))
    };
    let now = std::time::Instant::now();
    let goal_live = app.goal.as_ref().is_some_and(|g| g.paused.is_none());
    let mut next_goal_prompt = next_goal_prompt.or_else(|| {
        let g = app.goal.as_ref().filter(|_| goal_live && !needs_eval)?;
        g.retry_at.map(|_| crate::goal::retry_prompt(&g.condition, g.last_reason.as_deref().unwrap_or("")))
    });
    // `/background now` stopped agents: the next goal turn hears which,
    // so their work is not silently lost. Without a goal there is no
    // turn to tell; the note still lands in the log.
    let stopped_note = app.background_note.take();
    if let (Some(note), Some(g)) = (&stopped_note, app.goal.as_ref().filter(|_| goal_live)) {
        let base = next_goal_prompt.take().unwrap_or_else(|| g.turn_prompt());
        next_goal_prompt = Some(format!("{note}\n\n{base}"));
    }
    // The worker must not judge a turn whose agents were cut short
    // before it has re-dispatched them.
    let needs_eval = needs_eval && stopped_note.is_none();
    let mut st = crate::background::BgState {
        session_id: session_id.clone(),
        session_path,
        cwd,
        profile: crate::profile::current(),
        pid: None,
        started_unix: crate::background::unix_now(),
        updated_unix: crate::background::unix_now(),
        status: crate::background::Status::Starting,
        note: stopped_note.clone(),
        goal: app.goal.as_ref().map(|g| crate::background::GoalSnap::of(g, now, tokens)),
        goal_done: app.goal_done.as_ref().map(crate::background::FinishedSnap::of),
        loop_: app.loop_state.as_ref().map(|l| crate::background::LoopSnap::of(l, now)),
        needs_eval: needs_eval && goal_live,
        last_tool_calls: app.turn_tool_calls,
        next_goal_prompt,
        worker_turns: 0,
        log_path: crate::background::log_path_in(&home, &session_id),
    };
    if !st.has_work() {
        return goal_line(term, "◐ nothing left to run in the background", Color::Yellow);
    }
    let started = crate::background::write_in(&home, &st).and_then(|()| crate::background::spawn_worker(&st));
    match started {
        Err(e) => {
            crate::background::remove_in(&home, &st.session_id);
            goal_line(term, &format!("◐ could not start the background worker: {e}"), Color::Red)
        }
        Ok(pid) => {
            // The worker may already have written its own state; only
            // fill in the pid if it has not.
            if let Ok(cur) = crate::background::read_in(&home, &st.session_id) {
                if cur.pid.is_none() {
                    st = cur;
                    st.pid = Some(pid);
                    let _ = crate::background::write_in(&home, &st);
                }
            }
            app.goal = None;
            app.goal_gen += 1;
            app.loop_state = None;
            app.loop_turn = false;
            goal_line(
                term,
                &format!("◐ working in the background — session {} · worker pid {pid}", st.short_id()),
                Color::Magenta,
            )?;
            dim_line(term, "  nanopi --foreground brings it back · nanopi --background lists background sessions")?;
            dim_line(term, &format!("  log: {}", st.log_path.display()))?;
            app.should_exit = true;
            Ok(())
        }
    }
}

/// Put a background worker's goal and loop back on the TUI.
fn restore_from_background(term: &mut Term, app: &mut App, st: crate::background::BgState) -> Result<()> {
    let now = std::time::Instant::now();
    let since = st.since_write();
    app.goal_gen += 1;
    app.goal = st
        .goal
        .as_ref()
        .map(|g| g.to_goal(now, since, usage_tokens(&app.usage), app.goal_gen));
    app.loop_state = st.loop_.as_ref().map(|l| l.to_state(now, since));
    if let Some(d) = &st.goal_done {
        app.goal_done = Some(d.to_finished());
    }
    let goal_live = app.goal.as_ref().is_some_and(|g| g.paused.is_none());
    app.goal_restore = if !goal_live {
        None
    } else if st.needs_eval {
        Some(GoalRestore::Triage(st.last_tool_calls))
    } else {
        st.next_goal_prompt.clone().map(GoalRestore::Prompt).or_else(|| {
            app.goal.as_ref().filter(|g| g.retry_at.is_none()).map(|g| GoalRestore::Prompt(g.turn_prompt()))
        })
    };
    goal_line(
        term,
        &format!(
            "◐ back from the background: {} after {} turn(s){}",
            st.status.as_str(),
            st.worker_turns,
            st.note.as_deref().map(|n| format!(" — {n}")).unwrap_or_default()
        ),
        Color::Magenta,
    )?;
    for l in goal_status_lines(app, now).into_iter().filter(|_| app.goal.is_some()) {
        dim_line(term, &format!("  {l}"))?;
    }
    if app.loop_state.is_some() {
        for l in loop_status_lines(app, now) {
            dim_line(term, &format!("  {l}"))?;
        }
    }
    dim_line(term, &format!("  background log: {}", st.log_path.display()))
}

fn command_lines(term: &mut Term, lines: impl IntoIterator<Item = String>) -> Result<()> {
    for line in lines { insert_line(term, Line::from(line))?; }
    Ok(())
}

fn account_pool_hint(id: &str) -> String {
    format!("Profile unchanged. Use /profile edit to select models from {id}.")
}

#[cfg(test)]
fn validate_named_chat_model(home: &std::path::Path, store: &crate::account::AccountStore, reference: &crate::account::ModelRef, default_account: &str) -> std::result::Result<(), String> {
    let id = reference.account_or(default_account);
    let account = store.accounts().get(id).ok_or_else(|| format!("Unknown account `{id}`; use /account add {id} first"))?;
    if reference.is_wildcard() { return Err("Choose an exact chat model, not account/*".into()); }
    let list = crate::discovery::snapshot(home, id, account);
    let chat = list.models.iter().find(|m| m.id == reference.model()).map_or_else(
        || crate::models::is_chat_model(reference.model()), |m| m.is_chat());
    if !chat { return Err("Choose a chat model; this model is not chat-capable".into()); }
    Ok(())
}

fn pool_overlaps_project(reference: &crate::account::ModelRef, project: &[crate::account::ModelRef], default_account: &str) -> bool {
    project.iter().any(|p| p.account_or(default_account) == reference.account_or(default_account)
        && (p.is_wildcard() || reference.is_wildcard() || p.model() == reference.model()))
}

fn routing_show_lines(
    profile: &str, current: (&str, &str), enabled: bool, cfg: &crate::config::Config,
    lists: &[crate::discovery::ModelList], routing: Option<&crate::worker_routing::WorkerRouting>,
    width: usize,
) -> Vec<Line<'static>> {
    use crate::discovery::Source;
    let account = cfg.named_model().and_then(|m| m.account()).unwrap_or(current.0);
    let model = crate::worker_routing::model_label(current.0, current.1);
    let mut block = StatusBlock::new("Orchestrator", width, 18);
    block.field("Mode", orchestrator_mode(enabled));
    block.field("Profile", profile);
    block.field("Orchestrator", &model);
    if let Some(reason) = crate::config::disabled_model(&cfg.disabled_models, current.0, current.1)
        .or_else(|| crate::paths::nanopi_home().and_then(|h| crate::provider::health::snapshot(&h).block(current.0, current.1))) {
        block.row(4, &format!("unavailable: {reason}; not replaced automatically"), Style::new().fg(Color::Yellow));
    }
    if !cfg.disabled_models.is_empty() {
        block.field("Disabled", cfg.disabled_models.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "));
    }
    if let Some(saved) = cfg.orchestrator.as_ref().filter(|o| !o.legacy_compat).and_then(|o| o.model.as_ref())
        .map(ToString::to_string).or_else(|| cfg.model.clone()).filter(|m| m != &model) {
        block.field("Profile model", saved);
    }
    if let Some(preference) = cfg.work_preference() {
        block.field("Work preference", preference.label());
    } else {
        block.field("Routing", "fixed");
    }
    let health = crate::paths::nanopi_home().map(|h| crate::provider::health::snapshot(&h)).unwrap_or_default();
    let status = |r: &crate::account::ModelRef, in_pool: bool| -> String {
        let id = r.account_or(account);
        if !r.is_wildcard() {
            if let Some(block) = crate::config::disabled_model(&cfg.disabled_models, id, r.model())
                .or_else(|| health.block(id, r.model())) {
                return format!("unavailable: {block}");
            }
        } else if let Some(rule) = cfg.disabled_models.iter().find(|d| d.is_wildcard() && d.account() == Some(id)) {
            return format!("unavailable: disabled by profile rule {rule}");
        }
        if in_pool && !routing.is_some_and(|route| route.models.iter().any(|m| r.matches(&m.account, &m.model, account)))
            && cfg.workers.as_ref().and_then(|w| w.project_pool.as_ref()).is_some_and(|p| !pool_overlaps_project(r, p, account)) {
            return "unavailable: excluded by project pool".into();
        }
        let Some(list) = lists.iter().find(|l| l.account == id) else {
            return if id == current.0 && id.starts_with('@') {
                "unverified: implicit account (no discovery snapshot)"
            } else { "unavailable: account not configured" }.into();
        };
        let eligible = |m: &&crate::discovery::ListedModel| m.is_chat()
            && (!r.is_wildcard() || list.is_annotated(m))
            && r.matches(id, &m.id, account)
            && (!in_pool || cfg.workers.as_ref().is_none_or(|w| w.allows_model(id, &m.id, account)));
        let count = list.models.iter().filter(eligible).count();
        if list.models.iter().any(|m| m.id == r.model() && !m.is_chat()) {
            "unavailable for chat: listed as non-chat".into()
        } else if list.diagnostic.is_some() || list.stale {
            format!("unverified: {} ({count} eligible in offline snapshot)", if list.diagnostic.is_some() { "last discovery failed" } else { "stale cache" })
        } else if list.source == Source::Catalogue {
            format!("unverified: offline catalogue only ({count} eligible)")
        } else if count == 0 {
            "unverified: no eligible model advertised in cache".into()
        } else {
            format!("cached discovery: {count} eligible (not live-verified)")
        }
    };
    let auto = cfg.work_preference() == Some(crate::config::WorkPreference::Auto);
    match cfg.decision_service() {
        Some(d) => {
            block.field("Decision", decision_service_label(d));
            let detail = if auto { decision_key_status(d) } else { "not used by current routing policy".into() };
            block.row(4, &detail, STATUS_DIM);
        }
        None if auto => block.field("Decision", "random among eligible workers (no decision service)"),
        None => {}
    }
    let workers = cfg.workers.as_ref();
    match workers.and_then(|w| w.pool.as_deref()) {
        None => block.muted("Profile pool", if cfg.work_preference().is_some() { "inherits orchestrator model" } else if workers.is_some() { "not set (no profile allowlist)" } else { "not set (single-endpoint routing)" }),
        Some([]) => block.muted("Profile pool", "empty (no listed alternatives)"),
        Some(pool) => {
            block.group("Profile pool");
            for entry in pool {
                block.row(4, &entry.to_string(), Style::default());
                block.row(6, &status(entry, true), STATUS_DIM);
            }
        }
    }
    if let Some(pool) = workers.and_then(|w| w.project_pool.as_ref()) {
        if pool.is_empty() {
            block.muted("Project restriction", "empty (no listed alternatives)");
        } else {
            block.group("Project restriction");
            for entry in pool {
                block.row(4, &entry.to_string(), Style::default());
            }
        }
    }
    if let Some(routing) = routing {
        let ids = routing.ids();
        let inherited = routing.default_is_own();
        let available = ids.contains(&routing.default_id.as_str());
        let default = if inherited { "inherits orchestrator model" } else { &routing.default_id };
        block.field("Worker default", default);
        if !available {
            block.row(4, "unavailable (not in runtime roster)", STATUS_DIM);
        }
        if inherited && ids.as_slice() == [routing.default_id.as_str()] && (model == routing.default_id
            || cfg.named_model().is_some_and(|saved| saved.to_string() == routing.default_id && cfg.work_preference().is_some())) {
            block.muted("Runtime roster", "orchestrator model only (inherited)");
        } else if ids.is_empty() {
            block.muted("Runtime roster", "empty");
        } else {
            block.group("Runtime roster");
            let stats = routing.latency();
            for id in ids {
                block.row(4, id, Style::default());
                if let Some(m) = routing.models.iter().find(|m| m.id == id) {
                    if let Some(reason) = crate::config::disabled_model(&cfg.disabled_models, &m.account, &m.model)
                        .or_else(|| health.block(&m.account, &m.model)) {
                        block.row(6, &format!("skipped: {reason}"), Style::new().fg(Color::Yellow));
                    }
                }
                if let Some(sample) = stats.get(id) {
                    let ms = |t: Option<f64>| t.map_or_else(|| "—".into(), |t| format!("{:.0} ms", t / 1000.0));
                    block.row(6, &format!("Mean: first text {}, complete {}", ms(sample.mean_visible_us()), ms(sample.mean_complete_us())), STATUS_DIM);
                }
            }
        }
    }
    block.lines
}

/// `/profile use` with no name: list the profiles and let the next Enter pick one.
async fn open_profile_picker(term: &mut Term, app: &mut App, agent: &Arc<Mutex<Option<Agent>>>, home: &std::path::Path) -> Result<()> {
    use crate::profile;
    if agent.lock().await.is_none() || app.status == Status::Streaming || compacting(app) {
        return command_lines(term, ["Wait for the active turn to finish before selecting a profile.".into()]);
    }
    let names = profile::list_in(home);
    let active = profile::current();
    command_lines(term, names.iter().enumerate().map(|(i, name)| {
        format!("  {}. {name}{}", i + 1, if *name == active { " (active)" } else { "" })
    }))?;
    app.input.clear();
    app.palette = None;
    app.status_note = Some("Profile: number or name; Enter keeps current, Esc cancels".into());
    app.profile_picker = Some(names);
    Ok(())
}

/// `/profile show`: the active profile and its effective routing, offline.
fn show_active_profile(term: &mut Term, app: &App, home: &std::path::Path) -> Result<()> {
    use crate::{account::AccountStore, profile};
    let result = (|| -> std::result::Result<_, String> {
        let name = profile::current();
        let path = profile::config_path_in(home, &name);
        let cfg = crate::config::load_config_from(Some(&path), &app.cwd).map_err(|_| "Cannot load active profile/project config; fix the TOML and retry")?;
        let store = AccountStore::load_in(home)?;
        let lists = crate::discovery::snapshots(home, &store, None)?;
        Ok(routing_show_lines(&name, (&app.account_id, &app.model), app.orchestrator, &cfg, &lists,
            crate::tool::agent::worker_routing().as_deref(), status_width(term)))
    })();
    match result {
        Ok(lines) => print_status(term, lines),
        Err(e) => command_lines(term, [format!("Profile: {e}")]),
    }
}

/// Model rows per page and clip width for the text `/profile` model
/// list ([`crate::wizard::ProfileSetup`]), bounded by the terminal:
/// roughly a third of the screen, floored at 4 rows and capped at 12.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn profile_setup_layout_for(width: u16, height: u16) -> (usize, usize) {
    let rows = (usize::from(height) / 3).clamp(4, 12);
    (rows, usize::from(width.max(20)))
}

/// Open the `/profile edit|create` overlay on the profile's current
/// routing and the discovered catalogue.
fn open_profile_setup(term: &mut Term, app: &mut App, home: &std::path::Path, name: String, create: bool) -> Result<()> {
    use crate::{account::AccountStore, profile, wizard, worker_routing};
    let result = (|| -> std::result::Result<_, String> {
        let path = profile::config_path_in(home, &name);
        let cfg = crate::config::load_config_from(Some(&path), &app.cwd).map_err(|_| "Cannot load profile/project config")?;
        let mut models = worker_routing::discovered(home, &AccountStore::load_in(home)?);
        for m in &mut models { worker_routing::apply_tier(m, cfg.workers.as_ref()); }
        let model = (!create).then(|| {
            cfg.named_model().map(ToString::to_string).or_else(|| {
                profile::resolve_endpoint_in(home, &name, &cfg, |k| std::env::var(k).ok())
                    .ok().map(|ep| worker_routing::model_label(&ep.account_id, &ep.model))
            })
        }).flatten();
        if model.is_none() && models.is_empty() {
            return Err("No chat models available. Add an account with /account add, then use /model refresh.".into());
        }
        let pool = cfg.workers.as_ref().and_then(|w| w.pool.as_ref()).map(|p| p.iter().map(ToString::to_string).collect::<Vec<_>>());
        let decision = cfg.decision_service().cloned();
        let disabled = cfg.disabled_models.iter().map(ToString::to_string).collect();
        Ok((models, wizard::ProfileCurrent { model, pool, decision, preference: cfg.work_preference(), disabled }))
    })();
    let (models, current) = match result {
        Ok(v) => v,
        Err(e) => return command_lines(term, [format!("Profile `{name}`: {e}")]),
    };
    let editor = crate::mode::profile_editor::ProfileEditor::new(name, create, models, current)
        .with_latency(crate::provider::latency::snapshot(home));
    app.input.clear();
    app.palette = None;
    app.status_note = None;
    app.profile_editor = Some(editor);
    Ok(())
}

/// Validate and write the editor's answers with the text setup's
/// semantics: an explicitly chosen orchestrator must resolve to an
/// account and key first; a new profile's folder is created only now.
fn save_profile_editor(editor: &crate::mode::profile_editor::ProfileEditor) -> std::result::Result<crate::mode::profile_editor::Saved, String> {
    use crate::{account::{AccountStore, ModelRef}, profile, wizard};
    let answers = editor.answers()?;
    let name = editor.name();
    let home = crate::paths::nanopi_home().ok_or("Cannot resolve nanopi home")?;
    if let Some(model) = &answers.model {
        let store = AccountStore::load_in(&home)?;
        store.resolve_model(&model.parse::<ModelRef>()?, "", |k| std::env::var(k).ok())?;
    }
    if editor.create() { profile::prepare_dir_in(&home, name)?; }
    let path = profile::config_path_in(&home, name);
    wizard::save_profile_setup(&home, &path, &answers)?;
    Ok(crate::mode::profile_editor::Saved { path, checked: answers.model, active: name == crate::profile::current() })
}

/// Act on a decision from the profile editor overlay. Saving keeps the
/// overlay open on its result; the active profile is then re-applied to
/// this session exactly as the text setup did (no profile switch).
async fn profile_editor_event(term: &mut Term, app: &mut App, agent: &Arc<Mutex<Option<Agent>>>, ev: crate::mode::profile_editor::EditorEvent) -> Result<()> {
    use crate::mode::profile_editor::EditorEvent;
    match ev {
        EditorEvent::None => redraw(term, app),
        EditorEvent::Cancel | EditorEvent::Close => {
            let Some(e) = app.profile_editor.take() else { return Ok(()) };
            app.status_note = None;
            redraw(term, app)?;
            command_lines(term, e.transcript())
        }
        EditorEvent::Save => {
            let Some(e) = app.profile_editor.as_mut() else { return Ok(()) };
            let result = save_profile_editor(e);
            let reload = result.as_ref().ok().filter(|s| s.active).map(|_| e.name().to_string());
            e.finish(result);
            redraw(term, app)?;
            if let (Some(name), Some(home)) = (reload, crate::paths::nanopi_home()) {
                handle_profile_use(term, app, agent, &home, &name, false).await?;
            }
            Ok(())
        }
    }
}

fn refresh_account_routing(app: &mut App, agent: Option<&mut Agent>) {
    retarget_worker_routing(app, agent, None);
}

/// Rebuild the worker roster (and the prompt/tool schema that show it).
/// Legacy configurations may follow the session's new `/model` endpoint;
/// preference-driven profiles keep their saved routing endpoint.
fn retarget_worker_routing(app: &mut App, agent: Option<&mut Agent>, parent: Option<&crate::account::ResolvedEndpoint>) {
    let (Some(a), Some(home), Ok(cfg)) = (agent, crate::paths::nanopi_home(), crate::config::load_config(&app.cwd)) else { return; };
    // /model is a session override, not an edit to preference-driven routes.
    let parent = if cfg.work_preference().is_some() { None } else { parent };
    reload_worker_roster(&home, &cfg, parent, app, a);
}

fn reload_worker_roster(home: &std::path::Path, cfg: &crate::config::Config, parent: Option<&crate::account::ResolvedEndpoint>, app: &App, a: &mut Agent) {
    let Ok(store) = crate::account::AccountStore::load_in(home) else { return; };
    crate::tool::agent::update_launch_spec(|s| {
        if let Some(parent) = parent.cloned().or_else(|| s.parent.clone()) { s.configure(home, store, cfg, parent); }
    });
    a.context.tools = a.registry.all_specs();
    a.set_system_base(orchestrator_aware_base_prompt(a, app.orchestrator));
}

/// `/backup export|import …`: parse with the CLI's parser, then hand the
/// input line to a [`crate::backup::cli::Prompt`] modal.
fn start_backup(term: &mut Term, app: &mut App, arg: &str) -> Result<()> {
    use crate::backup::cli::{parse_words, Prompt, Request, USAGE};
    let Some(home) = crate::paths::nanopi_home() else {
        return command_lines(term, ["backup: cannot resolve ~/.nanopi".into()]);
    };
    let words: Vec<String> = arg.split_whitespace().map(str::to_owned).collect();
    if words.is_empty() {
        return command_lines(term, USAGE.lines().map(|l| l.replace("backup ", "/backup ")));
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| home.clone());
    match parse_words(&words, &cwd) {
        Ok(Request::Export { password_stdin: true, .. } | Request::Import { password_stdin: true, .. }) => {
            command_lines(term, ["backup: --password-stdin is only available from the command line".into()])
        }
        Ok(request) => {
            let prompt = Prompt::new(&home, request).interactive_review();
            command_lines(term, [format!("{} · Esc cancels", prompt.title()), prompt.prompt()])?;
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
async fn backup_prompt_input(term: &mut Term, app: &mut App, input: String) -> Result<()> {
    use crate::backup::cli::Reply;
    let Some(mut prompt) = app.backup_prompt.take() else { return Ok(()); };
    let input = zeroize::Zeroizing::new(input);
    app.status_note = Some("backup: working…".into());
    redraw(term, app)?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut task = tokio::task::spawn_blocking(move || {
        let reply = prompt.answer_with_progress(&input, &mut |phase| { let _ = tx.send(phase); });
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
        let (file, dir) = prompt.import_paths().map(|(f, d)| (f.to_owned(), d.to_owned())).unwrap_or_default();
        let view = crate::mode::backup_import::ImportView::new(plan, &file, &dir);
        app.input.clear();
        app.backup_import = Some(BackupImport { view, prompt: Some(prompt) });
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
struct BackupImport {
    view: crate::mode::backup_import::ImportView,
    /// Taken (and dropped, with its password) when the plan is applied.
    prompt: Option<crate::backup::cli::Prompt>,
}

/// Act on a decision from the import review: cancel/close print a short
/// record to scrollback; apply runs on a blocking thread with its phases
/// shown in the overlay. Nothing is reloaded or activated.
async fn backup_import_event(term: &mut Term, app: &mut App, ev: crate::mode::backup_import::ImportEvent) -> Result<()> {
    use crate::mode::backup_import::ImportEvent;
    match ev {
        ImportEvent::None => redraw(term, app),
        ImportEvent::Cancel | ImportEvent::Close => {
            let Some(b) = app.backup_import.take() else { return Ok(()) };
            app.status_note = None;
            let lines = b.view.transcript();
            redraw(term, app)?;
            command_lines(term, lines)
        }
        ImportEvent::Apply => {
            let Some(b) = app.backup_import.as_mut() else { return Ok(()) };
            let Some(mut prompt) = b.prompt.take() else { return Ok(()) };
            let Some(plan) = b.view.begin_apply() else {
                b.prompt = Some(prompt);
                return Ok(());
            };
            redraw(term, app)?;
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let mut task = tokio::task::spawn_blocking(move || {
                let result = prompt.apply_reviewed(plan, &mut |phase| { let _ = tx.send(phase); });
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

struct AccountForm {
    editor: crate::wizard::AccountEditor,
    focus: usize,
    editing: bool,
    confirm: bool,
    error: Option<String>,
}

impl AccountForm {
    fn masked(&self) -> bool { true }
    fn draw(&self, buf: &mut Buffer, area: Rect, input: &str) {
        use ratatui::widgets::{Paragraph, Widget};
        let hints = "↑/↓ or Tab: select  Enter: edit/apply  Ctrl+S: save  Esc: cancel";
        let Some(body) = super::overlay::frame(buf, area, "Account edit", &self.editor.title(), hints) else { return; };
        let mut rows: Vec<Line<'static>> = self.editor.form_rows().into_iter().enumerate().map(|(i, row)| {
            Line::from(format!(" {} {}", if i == self.focus { ">" } else { " " }, row))
        }).collect();
        rows.push(Line::from(""));
        if self.confirm {
            rows.push(Line::from(" Save changes without testing? y: save  n: return"));
        } else if self.editing {
            rows.push(Line::from(format!(" {}", self.editor.prompt())));
            rows.push(Line::from(if input.is_empty() { " > ".to_string() } else { " > ••••".to_string() }));
        } else {
            rows.push(Line::from(" Select a field to change; Ctrl+S reviews save."));
        }
        if let Some(error) = &self.error { rows.push(Line::from(format!(" account: {error}"))); }
        Paragraph::new(rows).render(body, buf);
    }
}

fn account_editor_input(term: &mut Term, app: &mut App, input: &str) -> Result<()> {
    use crate::wizard::{AccountEditReply, ACCOUNT_EDIT_SAVED};
    let Some(form) = app.account_editor.as_mut() else { return Ok(()); };
    let result = form.editor.answer(input);
    match result {
        Ok(AccountEditReply::Ask) => {
            form.error = None;
            if !form.editor.form_credential_pending() { form.editing = false; }
        }
        Err(e) => { form.error = Some(e); if form.confirm { form.confirm = false; form.editing = false; } }
        Ok(reply) => {
            let message = match reply {
                AccountEditReply::Cancel => "Account edit cancelled; nothing saved.",
                AccountEditReply::Saved(false) => "Account unchanged.",
                AccountEditReply::Saved(true) => ACCOUNT_EDIT_SAVED,
                AccountEditReply::Ask => unreachable!(),
            };
            if message == ACCOUNT_EDIT_SAVED { app.model_probe = None; }
            app.account_editor = None;
            app.status_note = None;
            command_lines(term, [message.into()])?;
        }
    }
    Ok(())
}

fn account_status_lines(accounts: &[crate::account_ui::AccountStatus], width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    if accounts.is_empty() {
        let mut block = StatusBlock::new("Accounts", width, 11);
        block.row(2, "No accounts configured. Use /account add [id].", STATUS_DIM);
        return block.lines;
    }
    for account in accounts {
        if !out.is_empty() { out.push(Line::from("")); }
        let mut block = StatusBlock::new("Account", width, 11);
        block.field("ID", if account.active { format!("{} (active)", account.id) } else { account.id.clone() });
        block.field("Endpoint", &account.endpoint);
        block.field("Protocol", &account.protocol);
        block.field("Vendor", account.vendor);
        block.field("Credentials", account.credentials);
        block.field("Models", &account.models);
        block.muted("Discovery", &account.discovery);
        if account.discovery_failed { block.row(2, "Last discovery attempt failed.", STATUS_DIM); }
        if account.health.is_empty() { block.muted("Health", "no active cooldown"); }
        for health in &account.health { block.field_styled("Health", health, Style::new().fg(Color::Yellow)); }
        out.extend(block.lines);
    }
    out.push(Line::from(Span::styled("  Discovery is an offline snapshot; health is from recent real requests.", STATUS_DIM)));
    out.push(Line::from(Span::styled("  /account add [id] · edit <id> · remove <id> · test <id>", STATUS_DIM)));
    out
}

async fn handle_account_command(term: &mut Term, app: &mut App, arg: &str) -> Result<bool> {
    use crate::{account::AccountStore, account_ui, discovery, wizard};
    let Some(home) = crate::paths::nanopi_home() else {
        return command_lines(term, ["account: cannot resolve ~/.nanopi".into()]).map(|_| false);
    };
    let words: Vec<_> = arg.split_whitespace().collect();
    if let ["edit", id] = words.as_slice() {
        match wizard::AccountEditor::open(&home, id) {
            Ok(editor) => {
                app.account_editor = Some(AccountForm { editor, focus: 0, editing: false, confirm: false, error: None });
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
            name: id.unwrap_or_default().into(), flow, target: wizard::WizardTarget::in_dir(&home),
            account_home: Some(home), prompt: String::new(),
        });
        return profile_wizard_drive(term, app, reply).await.map(|_| false);
    }
    if matches!(words.as_slice(), [] | ["list"] | ["show", _]) {
        let id = words.get(1).copied();
        match AccountStore::load_in(&home).and_then(|store| {
            account_ui::account_statuses(&home, &store, id, Some(&app.account_id))
        }) {
            Ok(accounts) => print_status(term, account_status_lines(&accounts, status_width(term)))?,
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
    let changed = result.is_ok() && matches!(words.as_slice(), ["remove" | "delete" | "rm", _] | ["import"]);
    command_lines(term, result.unwrap_or_else(|e| vec![format!("account: {e}")]))?;
    Ok(changed)
}

/// Bare `/model`: picker over every account's discovered (cached) models.
async fn open_model_picker(term: &mut Term, app: &mut App, agent_slot: &Arc<Mutex<Option<Agent>>>) -> Result<()> {
    let mut items = Vec::new();
    let (current, base_url) = {
        let g = agent_slot.lock().await;
        let Some(a) = g.as_ref() else {
            return command_lines(term, ["model: wait for the current turn to finish".into()]);
        };
        (a.model.clone(), a.base_url.clone())
    };
    if let Some(home) = crate::paths::nanopi_home() {
        let health = crate::provider::health::snapshot(&home);
        let cfg = crate::config::load_config(&app.cwd).unwrap_or_default();
        let latency = crate::provider::latency::snapshot(&home);
        match crate::account::AccountStore::load_in(&home) {
            Ok(store) => for (id, account) in store.accounts() {
                let list = crate::discovery::snapshot(&home, id, account);
                for m in &list.models {
                    // Speech/image/embedding ids can't drive a chat; still reachable by typing the id.
                    if !m.is_chat() && !(id == &app.account_id && m.id == current) { continue; }
                    let Some(reference) = crate::discovery::model_ref(id, &m.id) else { continue; };
                    let ctx = list.context_window(m).map(crate::models::fmt_tokens).unwrap_or_else(|| "?".into());
                    let marker = if id == &app.account_id && m.id == current { " · current" } else { "" };
                    let unavailable = crate::config::disabled_model(&cfg.disabled_models, id, &m.id)
                        .map(|_| " · disabled".to_string())
                        .or_else(|| health.block(id, &m.id).map(|_| " · temporarily unavailable".into()))
                        .unwrap_or_default();
                    let mut tags = list.metadata(m);
                    let label = reference.to_string();
                    if let Some(tier) = cfg.workers.as_ref().and_then(|w| w.tiers.as_ref()).and_then(|tiers| tiers.get(&label)) {
                        tags.tier = Some(*tier);
                    }
                    let metrics = crate::models::picker_metrics(&m.id, tags, latency.get(&label).and_then(|x| x.mean_complete_us()));
                    items.push(MenuItem::new(label, format!("{metrics}{marker}{unavailable} · {ctx} ctx · {}", list.source.as_str()), ModelChoice::Named(reference)));
                }
            },
            Err(e) => command_lines(term, [format!("model: {e}")])?,
        }
    }
    // Keep the legacy/CLI account usable even with no named accounts.
    if app.account_id.starts_with('@') {
        let vendor = crate::vendor::pick_vendor(app.cfg_provider.as_deref(), Some(&base_url), &current);
        let mut active = crate::models::models_for_vendor(vendor.id());
        if !active.iter().any(|m| m.id == current) {
            let metrics = crate::models::picker_metrics(&current, crate::models::lookup(&current).map_or(crate::models::Tags::EMPTY, |m| m.metadata), None);
            items.push(MenuItem::new(&current, format!("{metrics} · current"), ModelChoice::Current(current.clone())));
        }
        items.extend(active.drain(..).map(|m| MenuItem::new(
            m.id, format!("{}{} · {} ctx", crate::models::picker_metrics(m.id, m.metadata, None), if m.id == current { " · current" } else { "" }, crate::models::fmt_tokens(m.context_window)),
            ModelChoice::Current(m.id.to_owned()),
        )));
    }
    app.model_picker = Some(MenuState::new(items).with_free_text());
    Ok(())
}

/// `/model refresh [account]`: force a discovery refresh so the picker that
/// follows reads fresh listings from the cache.
async fn refresh_models(term: &mut Term, id: Option<&str>) -> Result<()> {
    use crate::{account::AccountStore, discovery};
    let result: std::result::Result<Vec<String>, String> = async {
        let home = crate::paths::nanopi_home().ok_or("cannot resolve ~/.nanopi")?;
        let store = AccountStore::load_in(&home)?;
        let lists = discovery::refresh_accounts(&home, &store, id, true).await?;
        if lists.is_empty() { return Ok(vec!["model refresh: no accounts configured".into()]); }
        Ok(lists.iter().map(|l| match &l.diagnostic {
            Some(note) => format!("[refreshed {} · {} · {} models · {note}]", l.account, l.source.as_str(), l.models.len()),
            None => format!("[refreshed {} · {} · {} models]", l.account, l.source.as_str(), l.models.len()),
        }).collect())
    }.await;
    command_lines(term, result.unwrap_or_else(|e| vec![format!("model refresh: {e}")]))
}

fn picked_endpoint(choice: ModelChoice, app: &App, a: &Agent) -> std::result::Result<crate::account::ResolvedEndpoint, String> {
    use crate::account::{AccountStore, ModelRef, ResolvedEndpoint};
    let current = |model: String| {
        if model.is_empty() || model == "*" || model.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err("expected a model id or account/model".into());
        }
        Ok(ResolvedEndpoint {
            account_id: app.account_id.clone(), model, base_url: a.base_url.clone(), api_key: a.api_key.clone(),
            api_kind: app.api_kind.map(|k| match k {
                crate::provider::ApiKind::Openai => "openai".into(), crate::provider::ApiKind::Anthropic => "anthropic".into(),
            }), provider: app.cfg_provider.clone(), inline_think_tags: app.inline_think_tags, legacy_inline_key: false,
        })
    };
    let (reference, store) = match choice {
        ModelChoice::Current(model) => return current(model),
        ModelChoice::Named(reference) => {
            let home = crate::paths::nanopi_home().ok_or("cannot resolve ~/.nanopi")?;
            (reference, AccountStore::load_in(&home)?)
        }
        ModelChoice::Raw(model) => {
            let Some((first, _)) = model.split_once('/') else { return current(model); };
            let Some(home) = crate::paths::nanopi_home() else { return current(model); };
            let store = AccountStore::load_in(&home)?;
            // An unrecognized prefix is a raw provider ID (e.g. org/model).
            if !store.accounts().contains_key(first) { return current(model); }
            (model.parse::<ModelRef>()?, store)
        }
    };
    let mut ep = store.resolve_model(&reference, &app.account_id, |k| std::env::var(k).ok())?;
    ep.inline_think_tags = app.inline_think_tags;
    Ok(ep)
}

struct ModelProbe {
    endpoint: crate::account::ResolvedEndpoint,
    task: tokio::task::JoinHandle<std::result::Result<(), String>>,
}

impl ModelProbe {
    fn start(endpoint: crate::account::ResolvedEndpoint) -> Self {
        let target = endpoint.clone();
        let task = tokio::spawn(async move { crate::provider::probe::model(&target).await });
        Self { endpoint, task }
    }
}

impl Drop for ModelProbe {
    fn drop(&mut self) { self.task.abort(); }
}

fn model_probe_label(endpoint: &crate::account::ResolvedEndpoint) -> String {
    fit_width(&agents_strip::sanitize(&crate::worker_routing::model_label(&endpoint.account_id, &endpoint.model)), 80)
}

async fn apply_ready_model_probe(app: &mut App, agent: &mut Agent) -> Option<(String, std::result::Result<(), String>)> {
    if app.status == Status::Streaming || compacting(app)
        || !app.model_probe.as_ref().is_some_and(|p| p.task.is_finished())
    {
        return None;
    }
    let mut probe = app.model_probe.take()?;
    let label = model_probe_label(&probe.endpoint);
    // No network wait here: the task is finished and only the most recent
    // selection is still in the slot.
    let outcome = (&mut probe.task).await.unwrap_or_else(|_| Err("probe stopped".into()));
    if outcome.is_ok() {
        swap_endpoint(app, agent, &probe.endpoint);
        retarget_worker_routing(app, Some(agent), Some(&probe.endpoint));
    }
    Some((label, outcome))
}

async fn finish_model_probe(term: &mut Term, app: &mut App, agent_slot: &Arc<Mutex<Option<Agent>>>) -> Result<()> {
    if !app.model_probe.as_ref().is_some_and(|p| p.task.is_finished()) { return Ok(()); }
    let mut slot = agent_slot.lock().await;
    let Some(agent) = slot.as_mut() else { return Ok(()); };
    match apply_ready_model_probe(app, agent).await {
        Some((label, Ok(()))) => command_lines(term, [format!("[probe passed · session model → {label}] Use /profile edit to change the saved profile.")])?,
        Some((label, Err(reason))) => goal_line(term, &format!("[probe failed · {label}: {reason}] Current model unchanged."), Color::Yellow)?,
        None => return Ok(()),
    }
    redraw(term, app)
}

/// The endpoint of a reviewer model for the watcher's own check. Its model
/// NAME differs from every watched agent's (in any account) and it is not
/// health-blocked or user-disabled. That is all it guarantees: it may share a
/// gateway, account or base URL with a watched worker, so it is a *different
/// model*, not independent infrastructure. Returns `None` when no such model
/// can be resolved; the caller then calls no model at all.
///
/// The endpoint is kept COMPLETE — account id, `api_kind`, vendor and
/// `inline_think_tags`, not just model/URL/key — because the status check
/// must speak the reviewer's account protocol and log latency under that
/// account, never the main session's (see [`reviewer_provider`]).
type ReviewerEndpoint = crate::account::ResolvedEndpoint;

fn independent_reviewer(watched: &[(String, String)]) -> Option<ReviewerEndpoint> {
    let spec = crate::tool::agent::installed_launch_spec()?;
    independent_reviewer_with(watched, &spec, spec.routing.as_deref(), crate::agent_registry::global().as_deref())
}

/// [`independent_reviewer`] with its process-global inputs passed in, so
/// tests need no installed launch spec or global registry (the same seam
/// as `pick_follow_up_with_registry`).
fn independent_reviewer_with(
    watched: &[(String, String)],
    spec: &crate::tool::agent::ChildLaunchSpec,
    routing: Option<&crate::worker_routing::WorkerRouting>,
    reg: Option<&crate::agent_registry::AgentRegistry>,
) -> Option<ReviewerEndpoint> {
    let routing = routing?;
    let parent = spec.parent.as_ref()?;
    // The eligible pool: profile/project policy already applied (`allows`).
    // Candidates are filtered through the same block rules dispatch uses
    // (disabled models, account circuit, provider health, budget), so the
    // watcher never picks a model a worker could not run on.
    let eligible = routing.ranked(None);
    let candidates: Vec<crate::agent_watch::Candidate> = eligible.iter()
        .map(|m| crate::agent_watch::Candidate { account: m.account.clone(), model: m.model.clone() })
        .collect();
    let blocked = |account: &str, model: &str| match reg {
        Some(reg) => crate::tool::agent::worker_block_for_watch(reg, spec, account, model).is_some(),
        None => true,
    };
    let pick = crate::agent_watch::pick_reviewer(&candidates, watched, &blocked)?;
    let m = eligible.iter().find(|m| m.account == pick.account && m.model == pick.model)?;
    let ep = routing.endpoint(parent, m, |k| std::env::var(k).ok()).ok()?;
    Some(ep)
}

fn session_provider(app: &App, base_url: &str, api_key: &str, model: &str) -> Box<dyn crate::agent::loop_::Provider> {
    let vendor = crate::vendor::pick_vendor(app.cfg_provider.as_deref(), Some(base_url), model);
    let provider = crate::provider::build(app.api_kind, base_url, api_key, model, Some(vendor), app.inline_think_tags);
    crate::provider::latency::wrap(provider, crate::paths::nanopi_home(), &app.account_id, model)
}

/// Build the watcher's status-check provider from the reviewer endpoint's
/// OWN settings: its account's `api_kind`, vendor and `inline_think_tags`,
/// with latency recorded under that account — not the main session's
/// `App`, which describes a different account. Reusing the session's
/// protocol for a reviewer on another account speaks the wrong wire (an
/// `api_kind=anthropic` account checked through an openai session POSTs
/// `/chat/completions` and 404s) and logs the time under
/// `default/<model>` instead of the account that served it.
///
/// The inputs are split into [`ReviewerProviderParams`] so a test can
/// assert them without a live request.
fn reviewer_provider(ep: &ReviewerEndpoint) -> Box<dyn crate::agent::loop_::Provider> {
    let p = reviewer_provider_params(ep);
    let vendor = crate::vendor::pick_vendor(p.provider.as_deref(), Some(&p.base_url), &p.model);
    let provider = crate::provider::build(p.kind, &p.base_url, &p.api_key, &p.model, Some(vendor), p.inline_think_tags);
    crate::provider::latency::wrap(provider, crate::paths::nanopi_home(), &p.account_id, &p.model)
}

/// What [`reviewer_provider`] feeds `provider::build` and `latency::wrap`,
/// taken verbatim from the reviewer's own endpoint. No `Debug`: it holds
/// the reviewer's API key.
struct ReviewerProviderParams {
    kind: Option<crate::provider::ApiKind>,
    base_url: String,
    api_key: String,
    model: String,
    provider: Option<String>,
    inline_think_tags: Option<bool>,
    account_id: String,
}

fn reviewer_provider_params(ep: &ReviewerEndpoint) -> ReviewerProviderParams {
    ReviewerProviderParams {
        kind: crate::provider::ApiKind::from_config_opt(ep.api_kind.as_deref()),
        base_url: ep.base_url.clone(),
        api_key: ep.api_key.clone(),
        model: ep.model.clone(),
        provider: ep.provider.clone(),
        inline_think_tags: ep.inline_think_tags,
        account_id: ep.account_id.clone(),
    }
}

fn swap_endpoint(app: &mut App, a: &mut Agent, ep: &crate::account::ResolvedEndpoint) {
    app.model_probe = None; // profile/endpoint changes supersede pending probes
    if a.model != ep.model || app.account_id != ep.account_id {
        let qualify = |account: &str, model: &str| {
            if account.starts_with('@') { model.into() } else { format!("{account}/{model}") }
        };
        let _ = crate::session::append_entry(&a.session_path, &crate::session::SessionEntry::ModelChange {
            timestamp: crate::util::time::now_iso8601(),
            from: qualify(&app.account_id, &a.model), to: qualify(&ep.account_id, &ep.model),
        });
    }
    app.api_kind = crate::provider::ApiKind::from_config_opt(ep.api_kind.as_deref());
    app.cfg_provider = ep.provider.clone();
    app.inline_think_tags = ep.inline_think_tags;
    app.account_id = ep.account_id.clone();
    a.provider = session_provider(app, &ep.base_url, &ep.api_key, &ep.model);
    a.model = ep.model.clone();
    a.base_url = ep.base_url.clone();
    a.api_key = ep.api_key.clone();
    app.model = ep.model.clone();
    // A different account/model starts a fresh footer segment; earlier
    // ones stay in the ledger for `/usage`.
    a.main_usage.select(&app.account_id, &a.model);
    app.endpoint_usage = a.main_usage.current().clone();
    app.set_footer_vendor(ep.vendor(), &ep.base_url);
    // A session-only selection never rewrites profile settings.
}

fn refresh_worker_routing(home: &std::path::Path, cfg: &crate::config::Config, ep: &crate::account::ResolvedEndpoint) {
    let store = crate::account::AccountStore::load_in(home).unwrap_or_default();
    crate::tool::agent::update_launch_spec(|s| {
        s.configure(home, store, cfg, ep.clone());
        let limits = cfg.agent.resolve();
        s.limits.max_turns = limits.max_turns;
        s.limits.token_budget = limits.token_budget;
        s.limits.timeout = std::time::Duration::from_secs(limits.timeout_secs);
    });
}

const FOOTER_SEP: &str = " · ";
const FOOTER_SEP_COLS: usize = 3;

/// Add a whole footer field, including its separator, only if it fits.
fn push_footer_field(line: &mut Line<'static>, width: usize, field: Span<'static>) {
    let sep = if line.spans.is_empty() { 0 } else { FOOTER_SEP_COLS };
    if field.width() != 0 && line.width() + sep + field.width() <= width {
        if sep != 0 {
            line.spans.push(Span::styled(FOOTER_SEP, STATUS_DIM));
        }
        line.spans.push(field);
    }
}

fn profile_model_label(cfg: &crate::config::Config) -> String {
    cfg.named_model().map(ToString::to_string)
        .or_else(|| cfg.model.clone())
        .unwrap_or_else(|| "not configured".into())
}

/// `/profile` lists saved settings, without project, CLI or env overrides.
fn profile_list_lines(home: &std::path::Path, active: &str, width: usize) -> Vec<Line<'static>> {
    use crate::{config, profile};
    let mut out = StatusBlock::new("Profiles", width, 18);
    for name in profile::list_in(home) {
        let mut block = StatusBlock::indented(width, 18, 4);
        let path = profile::config_path_in(home, &name);
        out.row(2, &format!("{name}{}", if name == active { " (active)" } else { "" }),
            Style::new().add_modifier(Modifier::BOLD));
        block.field("Config", path.to_string_lossy());
        match config::load_profile_config(&path) {
            Ok(cfg) => {
                block.field("Orchestrator", profile_model_label(&cfg));
                let workers = cfg.workers.as_ref();
                match workers.and_then(|w| w.pool.as_deref()) {
                    Some(pool) if !pool.is_empty() => block.field("Workers", pool.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")),
                    _ => match workers.and_then(|w| w.default.as_ref()) {
                        Some(model) => block.field("Workers", model.to_string()),
                        None => block.muted("Workers", "inherits orchestrator"),
                    },
                }
                match cfg.decision_service() {
                    Some(d) => block.field("Decision", decision_service_label(d)),
                    None => block.muted("Decision", "none (Auto picks at random)"),
                }
                match cfg.work_preference() {
                    Some(pref) => block.field("Preference", pref.label()),
                    None => block.muted("Preference", "default (fixed routing)"),
                }
                if cfg.disabled_models.is_empty() {
                    block.muted("Disabled", "none");
                } else {
                    block.field("Disabled", cfg.disabled_models.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "));
                }
            }
            // TOML diagnostics can include source text, including inline keys.
            Err(_) => block.field_styled("Error", "could not load config; check the TOML file", Style::new().fg(Color::Yellow)),
        }
        out.lines.extend(block.lines);
    }
    out.row(2, "/profile create <name> · /profile edit [name] · /profile use [name] · /profile show", STATUS_DIM);
    out.row(2, "/profile copy_as_new <source> <new> · /profile rename <old> <new>", STATUS_DIM);
    out.row(2, "/profile delete <name>", STATUS_DIM);
    out.lines
}

fn check_profile_delete(home: &std::path::Path, name: &str, active: &str) -> std::result::Result<(), String> {
    if name == active && name != crate::profile::DEFAULT {
        return Err(format!("cannot delete active profile `{name}`; switch first with /profile use <name>"));
    }
    crate::profile::validate_delete_in(home, name)
}

/// Returns true if removed, false if the in-place confirmation was opened.
fn request_profile_delete(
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
            MenuItem::new("Delete", "Select with ↑/↓, then Enter", ProfileDeleteChoice::Delete),
        ]),
    });
    sync_palette(app);
    Ok(false)
}

async fn handle_profile(
    term: &mut Term,
    app: &mut App,
    agent: &Arc<Mutex<Option<Agent>>>,
    cmd: ProfileCmd,
) -> Result<()> {
    fn say(term: &mut Term, msg: String, color: Color) -> Result<()> {
        insert_line(
            term,
            Line::from(vec![Span::styled(msg, Style::default().fg(color).add_modifier(Modifier::ITALIC))]),
        )
    }
    let Some(home) = crate::paths::nanopi_home() else {
        return say(term, "profile: cannot resolve ~/.nanopi".to_string(), Color::Red);
    };
    match cmd {
        ProfileCmd::List => print_status(term, profile_list_lines(&home, &crate::profile::current(), status_width(term))),
        ProfileCmd::Use(Some(name)) => handle_profile_use(term, app, agent, &home, &name, true).await,
        ProfileCmd::Use(None) => open_profile_picker(term, app, agent, &home).await,
        ProfileCmd::Show => show_active_profile(term, app, &home),
        ProfileCmd::Delete { name, confirmed } => {
            match request_profile_delete(app, &home, &crate::profile::current(), &name, confirmed) {
                Ok(false) => Ok(()),
                Ok(true) => say(term, format!("Deleted profile `{name}`."), Color::Indexed(108)),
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
                Color::Indexed(108),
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
                Color::Indexed(108),
            )?;
            app.profile_wizard = Some(ProfileWizard { name, flow, target, account_home: None, prompt: String::new() });
            profile_wizard_drive(term, app, reply).await
        }
        ProfileCmd::Rename { old, new } => handle_profile_rename(term, app, agent, &home, &old, &new).await,
        ProfileCmd::CopyAsNew { source, name } => match crate::profile::copy_as_new_in(&home, &source, &name) {
            Ok(_) => say(term, format!("Copied `{source}` to `{name}`. Activate it with /profile use {name}."), Color::Indexed(108)),
            Err(e) => say(term, format!("profile: {e}"), Color::Red),
        },
    }
}

/// Why the profile this session uses cannot be renamed right now, if it
/// cannot. Agent children inherit the name through `NANOPI_PROFILE`, so
/// live or queued agents would look for a profile that no longer exists.
fn profile_rename_busy(turn_in_flight: bool, compacting: bool, live_agents: usize) -> Option<String> {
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
fn apply_active_profile_rename(app: &mut App, agent: &mut Agent, home: &std::path::Path, old: &str, new: &str) {
    crate::profile::set_current(new);
    app.active_profile = new.to_string();
    let (old_account, new_account) = (format!("@{old}"), format!("@{new}"));
    if app.account_id == old_account {
        app.account_id = new_account.clone();
        // Same endpoint under a new label: keep the footer segment.
        agent.main_usage.rename_account(&old_account, &new_account);
        // Latency samples are keyed by account; rebuild the same provider.
        let (base_url, api_key, model) = (agent.base_url.clone(), agent.api_key.clone(), agent.model.clone());
        agent.provider = session_provider(app, &base_url, &api_key, &model);
    }
    if let Some(probe) = app.model_probe.as_mut().filter(|p| p.endpoint.account_id == old_account) {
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
fn request_profile_rename(
    app: &mut App,
    agent: Option<&mut Agent>,
    home: &std::path::Path,
    old: &str,
    new: &str,
    live: usize,
) -> std::result::Result<bool, String> {
    let active = crate::profile::current() == old;
    if active {
        if let Some(reason) = profile_rename_busy(agent.is_none() || app.status == Status::Streaming, compacting(app), live) {
            return Err(format!("cannot rename active profile `{old}` now: {reason}"));
        }
    }
    crate::profile::rename_in(home, old, new)?;
    if let Some(a) = agent.filter(|_| active) {
        apply_active_profile_rename(app, a, home, old, new);
    }
    Ok(active)
}

async fn handle_profile_rename(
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
fn wizard_echo(prompt: &str, answer: &str, secret: bool) -> String {
    let shown = if secret && !answer.is_empty() {
        format!("•••• ({} chars)", answer.chars().count())
    } else {
        answer.to_string()
    };
    format!("{prompt}{shown}")
}

async fn profile_wizard_input(term: &mut Term, app: &mut App, text: String) -> Result<()> {
    let Some(w) = app.profile_wizard.as_mut() else {
        return Ok(());
    };
    let answer = crate::wizard::clean_input(&text);
    let echo = wizard_echo(&w.prompt, &answer, w.flow.asking_secret());
    let reply = w.flow.answer(&answer);
    insert_line(
        term,
        Line::from(vec![Span::styled(echo, Style::default().fg(Color::DarkGray))]),
    )?;
    profile_wizard_drive(term, app, reply).await
}

/// The status line while a wizard waits for input. An account whose id
/// is not chosen yet shows as `account (new)`.
fn wizard_status_note(w: &ProfileWizard, prompt: &str) -> String {
    let kind = if w.account_home.is_some() { "account" } else { "profile" };
    let name = w.flow.account_id().unwrap_or(&w.name);
    let name = if name.is_empty() { "(new)" } else { name };
    format!("{kind} {name}: {}  (Esc cancels)", prompt.trim_end())
}

/// Act on a wizard reply: print its lines, then show the next question,
/// probe, or finish. Loops through probe failures (which yield a new
/// question) until the wizard needs input again or is done.
async fn profile_wizard_drive(
    term: &mut Term,
    app: &mut App,
    mut reply: crate::wizard::Reply,
) -> Result<()> {
    use crate::wizard::Next;
    fn say(term: &mut Term, msg: String, color: Color) -> Result<()> {
        insert_line(term, Line::from(vec![Span::styled(msg, Style::default().fg(color))]))
    }
    loop {
        for l in reply.lines.iter().filter(|l| !l.is_empty()) {
            say(term, l.clone(), Color::Indexed(108))?;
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
            Next::Probe => {
                if w.account_home.is_none() { crate::wizard::save_target_draft(&w.target, &w.flow); }
                let a = w.flow.answers();
                say(term, "Probing endpoint…".into(), Color::Indexed(108))?;
                app.status_note = Some("Probing endpoint…".into());
                redraw(term, app)?;
                let probed =
                    crate::wizard::probe_config(&a.base_url, &a.api_kind, &a.model, &a.api_key).await;
                let Some(w) = app.profile_wizard.as_mut() else {
                    return Ok(());
                };
                match probed {
                    Err(e) => reply = w.flow.probe_failed(&e),
                    Ok(()) => {
                        let mut w = app.profile_wizard.take().expect("checked above");
                        app.status_note = None;
                        say(term, "probe OK.".into(), Color::Indexed(108))?;
                        if let Some(id) = w.flow.account_id() { w.name = id.to_string(); }
                        if let Some(home) = w.account_home {
                            // Re-check right before saving: the id may have been taken meanwhile.
                            let saved = crate::wizard::check_new_account(&home, &w.name)
                                .and_then(|()| crate::wizard::finish_account(&home, &w.name, &a));
                            return match saved {
                                Ok(()) => {
                                    say(term, crate::wizard::discover_new_account(&home, &w.name).await, Color::Green)?;
                                    say(term, account_pool_hint(&w.name), Color::Green)
                                }
                                Err(e) => say(term, format!("account: {e}"), Color::Red),
                            };
                        }
                        return match crate::wizard::finish(&w.target, &a) {
                            Ok(lines) => {
                                for l in lines {
                                    say(term, l, Color::Indexed(108))?;
                                }
                                say(
                                    term,
                                    format!("profile `{0}` created. Switch to it with /profile use {0}", w.name),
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
async fn handle_profile_use(
    term: &mut Term,
    app: &mut App,
    agent: &Arc<Mutex<Option<Agent>>>,
    home: &std::path::Path,
    name: &str,
    activate: bool,
) -> Result<()> {
    fn warn(term: &mut Term, msg: String) -> Result<()> {
        insert_line(
            term,
            Line::from(vec![Span::styled(msg, Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD))]),
        )
    }
    // The Agent is moved out of the slot while a turn runs; switching
    // the provider under it is not possible, so say so.
    if agent.lock().await.is_none() || app.status == Status::Streaming || compacting(app) {
        return warn(term, "profile: a turn is in flight — try again once it finishes".to_string());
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
        Err(_) => return warn(term, format!("profile `{name}`: could not load profile/project TOML")),
    };
    let ep = match crate::profile::resolve_endpoint_in(home, name, &cfg, |k| std::env::var(k).ok()) {
        Ok(ep) => ep,
        Err(e) => return warn(term, format!("profile `{name}` not switched: {e} ({})", path.display())),
    };
    {
        let mut g = agent.lock().await;
        let Some(a) = g.as_mut() else {
            return warn(term, "profile: a turn is in flight — try again once it finishes".into());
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
            Style::default().fg(Color::Indexed(108)).add_modifier(Modifier::ITALIC),
        )]),
    )?;
    // Hooks, skills, extensions and the system prompt, from the new
    // profile (load_config now reads it).
    handle_reload(term, app, agent).await?;
    Ok(())
}

/// Apply the profile connection and routes without changing the live mode
/// or tool registry. Only startup and explicit on/off own that decision.
fn apply_profile_endpoint(app: &mut App, agent: &mut Agent, home: &std::path::Path,
    cfg: &crate::config::Config, ep: &crate::account::ResolvedEndpoint) {
    swap_endpoint(app, agent, ep);
    refresh_worker_routing(home, cfg, ep);
    app.active_profile = crate::profile::current();
}

async fn handle_reload(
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
    let (extensions, config_note, routing_cfg) =
        match crate::config::load_config(&app.cwd) {
            Ok(cfg) => {
                app.skill_load.disabled = cfg.skills.disabled.clone();
                (Some(cfg.extensions.clone()), None, Some(cfg))
            }
            Err(e) => (None, Some(format!("config.toml: {e}")), None),
        };

    // ── 2. settings.toml → hooks ──
    let (hooks_new, settings_note): (Option<HooksConfig>, Option<String>) =
        match settings::load_settings(&app.cwd) {
            Ok(h) => (Some(h), None),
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
            let base = orchestrator_aware_base_prompt(a, app.orchestrator);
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

// ─────────────────────────────────────────────────────────────────────
// Agent event → scrollback insertion
// ─────────────────────────────────────────────────────────────────────

fn worker_route_line(notice: crate::agent_registry::WorkerRouteNotice) -> String {
    // Bound characters as well as display columns (combining characters can
    // have zero width). Flatten separators and discard terminal/bidi controls.
    fn clean(s: &str, width: usize) -> String {
        let limited: String = s.chars().take(240).map(|c| if c.is_whitespace() { ' ' } else { c })
            .filter(|c| !c.is_control() && !matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
            .collect();
        fit_width(&limited.split_whitespace().collect::<Vec<_>>().join(" "), width)
    }
    let route = notice.route;
    let model = route.model.as_deref().unwrap_or_default();
    let model = route.account.as_deref().map_or_else(|| model.to_owned(), |a| crate::worker_routing::model_label(a, model));
    let reason = clean(route.reason.as_deref().unwrap_or_default(), 100);
    let source = match route.source.as_deref() {
        Some("decision") => "decision service",
        Some("auto") => "Auto",
        Some("fast") => "Fast",
        Some("high_quality") => "High Quality",
        Some("override") => "routing override",
        Some("agent_file") => "agent file",
        Some("fallback") => "fallback",
        Some("default") => "default",
        _ => "configured endpoint",
    };
    let changed = if notice.changed && source != "fallback" { "route changed · " } else { "" };
    let detail = if reason.to_ascii_lowercase().starts_with("decision fallback:") {
        format!("decision fallback ({source}): {}", reason["decision fallback:".len()..].trim())
    } else if reason.is_empty() {
        source.to_owned()
    } else {
        let reason = reason.strip_prefix(source).and_then(|s| s.strip_prefix(": ")).unwrap_or(&reason);
        format!("{source}: {reason}")
    };
    format!("↳ {} · {} · {changed}{detail}", notice.id, clean(&model, 64))
}

fn drain_worker_routes(
    term: &mut Term,
    notices: &mut Option<mpsc::UnboundedReceiver<crate::agent_registry::WorkerRouteNotice>>,
) -> Result<()> {
    if let Some(rx) = notices {
        while let Ok(notice) = rx.try_recv() {
            dim_line(term, &worker_route_line(notice))?;
        }
    }
    Ok(())
}

fn on_agent_event(term: &mut Term, app: &mut App, ev: AgentEvent) -> Result<()> {
    match ev {
        AgentEvent::TextDelta { text, .. } => {
            // Real assistant text → flush any pending thinking, then
            // accumulate + emit full lines through the markdown parser.
            flush_thinking_buf(term, app)?;
            app.stream_buf.push_str(&text);
            while let Some(nl) = app.stream_buf.find('\n') {
                let line: String = app.stream_buf.drain(..=nl).collect();
                let trimmed = line.trim_end_matches('\n');
                let spans = crate::render::markdown::render_line(trimmed, &mut app.md_state);
                insert_line(term, Line::from(spans))?;
            }
        }
        AgentEvent::ThinkingDelta { text, .. } => {
            app.thinking_buf.push_str(&text);
            while let Some(nl) = app.thinking_buf.find('\n') {
                let line: String = app.thinking_buf.drain(..=nl).collect();
                let trimmed = line.trim_end_matches('\n');
                if !trimmed.is_empty() {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            trimmed.to_string(),
                            Style::default()
                                .fg(Color::DarkGray)
                                .add_modifier(Modifier::ITALIC),
                        )]),
                    )?;
                }
            }
        }
        AgentEvent::ToolCall { call, .. } => {
            if call.name != crate::loops::TOOL_NAME {
                app.turn_tool_calls += 1;
            }
            flush_stream_buf(term, app)?;
            flush_thinking_buf(term, app)?;
            let (leading, body) = tool_call_bar_text(&call.name, &call.arguments);
            let bg_default = crate::agent_registry::global().is_some_and(|r| r.background_default());
            let wait = bar_wait(&call.name, &call.arguments, bg_default);
            app.pending_tool_calls
                .push((call.id.clone(), PendingBar { leading, body, wait }));
            // Start the live "Elapsed X.Xs" clock so the dock can
            // render a blue running-state strip until ToolResult.
            app.tool_started_at = Some(std::time::Instant::now());
        }
        AgentEvent::ToolCallRewritten {
            call_id,
            tool_name,
            arguments,
        } => {
            // The card is only drawn when the result arrives, so the
            // stashed bar can still be corrected in place — the user
            // ends up seeing what actually ran rather than what the
            // model asked for. `↻` replaces the usual chip so the
            // difference is visible rather than silently swapped.
            let (_, body) = tool_call_bar_text(&tool_name, &arguments);
            if let Some(slot) = app
                .pending_tool_calls
                .iter_mut()
                .find(|(id, _)| *id == call_id)
            {
                slot.1.leading = format!(" ↻ {} ", tool_name.to_ascii_lowercase());
                slot.1.body = body;
            }
        }
        AgentEvent::ToolResult {
            call_id,
            tool_name,
            content,
            is_error,
            elapsed_ms,
        } => {
            flush_stream_buf(term, app)?;
            flush_thinking_buf(term, app)?;
            let preview = if matches!(tool_name.as_str(), "agent" | "send_message") && content.contains("# Report\n") {
                Some(collapsed_report_preview(term, app, &content))
            } else {
                None
            };
            render_tool_card(
                term,
                app,
                &call_id,
                &tool_name,
                preview.as_deref().unwrap_or(&content),
                is_error,
                elapsed_ms,
            )?;
            // Only once every in-flight call has reported: with
            // parallel execution the batch is still running.
            if app.pending_tool_calls.is_empty() {
                app.tool_started_at = None;
            }
            // Stash full output so Ctrl+O can expand it later — with
            // the outcome flag so expansion uses matching bg.
            app.last_tool_output = Some(LastTool {
                content,
                is_error,
                expanded: false,
            });
        }
        AgentEvent::Error { error } => {
            flush_stream_buf(term, app)?;
            flush_thinking_buf(term, app)?;
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    format!("[error: {error}]"),
                    Style::default().fg(Color::Red),
                )]),
            )?;
        }
        AgentEvent::CompactionStart { .. } => {
            // The live panel above the input shows the pass; just make
            // sure streamed text so far is in the scrollback first.
            flush_stream_buf(term, app)?;
            flush_thinking_buf(term, app)?;
        }
        AgentEvent::CompactionEnd {
            replaced_count,
            used_llm,
            chars_before,
            chars_after,
            usage,
        } => {
            let via = if used_llm { "summary" } else { "truncation" };
            // Calculate before/after in tokens (chars / 4) and savings percentage
            let tokens_before = chars_before / 4;
            let tokens_after = chars_after / 4;
            let savings_pct = if chars_before > 0 {
                chars_before.saturating_sub(chars_after).saturating_mul(100) / chars_before
            } else {
                0
            };
            let detail = format!(
                "[compacted {replaced_count} messages via {via} · {}→{} tokens (-{}%)]",
                crate::models::fmt_tokens(tokens_before as u32),
                crate::models::fmt_tokens(tokens_after as u32),
                savings_pct
            );
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    detail,
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                )]),
            )?;
            // Separate notice for what the summarization call itself
            // cost — distinct from the before/after context size above.
            // Matches PI's `addCompactionCostNotice` ("Compaction: N
            // tokens billed"); nanopi has no per-model pricing table
            // yet, so unlike PI this omits the `(~$0.15)` cost suffix.
            if let Some(u) = usage {
                let billed = u.input_tokens.saturating_add(u.output_tokens);
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        format!(
                            "Compaction: {} tokens billed",
                            crate::models::fmt_tokens(billed)
                        ),
                        Style::default().fg(Color::Yellow),
                    )]),
                )?;
            }
            // Update cached context estimate immediately to the new value
            app.context_chars = chars_after;
        }
        AgentEvent::SkillInvocation {
            name,
            location,
            base_dir,
            body,
            user_message,
        } => {
            flush_stream_buf(term, app)?;
            flush_thinking_buf(term, app)?;
            render_skill_card(term, &name)?;
            // Stash for Ctrl-O expansion, using a second slot alongside
            // last_tool_output so tool + skill expand paths don't
            // collide. Expand-once semantics match tool expansion (see
            // BACKLOG.md — collapse-back isn't feasible on our
            // append-only scrollback).
            app.last_skill_block = Some(CollapsedSkill {
                name,
                location,
                base_dir,
                body,
                user_message,
                expanded: false,
            });
        }
        AgentEvent::Done { .. } | AgentEvent::Start { .. } => {}
    }
    Ok(())
}

/// If any partial (no trailing newline) assistant text sits in the
/// stream buffer, insert it as a line and clear.
fn flush_stream_buf(term: &mut Term, app: &mut App) -> Result<()> {
    if !app.stream_buf.is_empty() {
        let text = std::mem::take(&mut app.stream_buf);
        let spans = crate::render::markdown::render_line(&text, &mut app.md_state);
        // Own the strings so lifetime isn't tied to `text` which drops
        // at end of scope.
        let owned: Vec<Span<'static>> = spans
            .into_iter()
            .map(|s| Span::styled(s.content.into_owned(), s.style))
            .collect();
        insert_line(term, Line::from(owned))?;
    }
    Ok(())
}

/// Flush any pending thinking-buffer content as italic dim lines.
fn flush_thinking_buf(term: &mut Term, app: &mut App) -> Result<()> {
    if !app.thinking_buf.is_empty() {
        let text = std::mem::take(&mut app.thinking_buf);
        insert_line(
            term,
            Line::from(vec![Span::styled(
                text,
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            )]),
        )?;
    }
    Ok(())
}

/// Build the two parts of the tool-call bar:
///   leading (fixed short chip like ` $ ` or ` read `)
///   body    (the meat: command / path / pattern)
///
/// bash mimics a shell prompt: ` $ ls -la /tmp`.
/// Other tools show ` <name> <arg>`: ` read /etc/hostname`.
fn tool_call_bar_text(name: &str, args: &serde_json::Value) -> (String, String) {
    let name_lc = name.to_ascii_lowercase();
    match name_lc.as_str() {
        "bash" => {
            let cmd = args
                .get("command")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(String::new);
            (" $ ".to_string(), truncate_bar_body(&cmd))
        }
        "read" | "write" | "edit" | "ls" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            (format!(" {} ", name_lc), truncate_bar_body(path))
        }
        "grep" | "find" => {
            let pat = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
            (
                format!(" {} ", name_lc),
                truncate_bar_body(&format!("'{pat}'")),
            )
        }
        _ => {
            let s = args.to_string();
            (format!(" {} ", name_lc), truncate_bar_body(&s))
        }
    }
}

fn truncate_bar_body(s: &str) -> String {
    const MAX: usize = 120;
    if s.chars().count() <= MAX {
        s.to_string()
    } else {
        let taken: String = s.chars().take(MAX).collect();
        format!("{taken}…")
    }
}

/// Number of output lines to show inside a tool card. PI's screenshots
/// show ~4-6 lines of preview.
const TOOL_PREVIEW_LINES: usize = 6;

/// Render the full tool card:
///
///   (blank)
///   [green]  $ ls /tmp                              ← command
///   [green]  file1.txt                              ← output preview
///   [green]  file2.txt
///   [green]  ... (K earlier lines, ctrl+o expand)   ← truncation marker
///   [green]  (blank green row)
///   [green]  Took 32ms                              ← duration
///   (blank)
///
/// All rows share the same bg (green on success, red on error). The
/// pending bar text was stashed by the earlier ToolCall event; if
/// missing (shouldn't happen), we still render output + timing.
/// Replace `\t` with four spaces so styled backgrounds fill the whole
/// visible line inside tool / skill / user cards. Bare `\t` bytes
/// reach the terminal and are expanded by the terminal itself using
/// its DEFAULT (unstyled) background — the styled span covers only
/// the one tab character, leaving 3-7 columns of black gap per tab.
/// Most visible on TypeScript / Go / Makefile output where tabs
/// are the indent standard. See SCR-20260810-bfry.png for the
/// bug we're fixing.
fn expand_tabs(s: &str) -> String {
    s.replace('\t', "    ")
}

fn render_tool_card(
    term: &mut Term,
    app: &mut App,
    call_id: &str,
    tool_name: &str,
    content: &str,
    is_error: bool,
    elapsed_ms: u64,
) -> Result<()> {
    // Morandi palette (dusty, low-saturation) — reads clearly on both
    // light and dark terminals without shouting. Use 256-color
    // Indexed(...) so it renders identically on truecolor and
    // 256-only terminals.
    //   65  = #5f875f  muted sage    (success)
    //   131 = #af5f5f  dusty rose    (error)
    let (bar_bg, bar_fg) = if is_error {
        (Color::Indexed(131), Color::Indexed(230))
    } else {
        (Color::Indexed(65), Color::Indexed(230))
    };
    let bar_style = Style::default()
        .bg(bar_bg)
        .fg(bar_fg)
        .add_modifier(Modifier::BOLD);
    // Dimmed foreground on the same bg — for output preview + Took.
    let dim_style = Style::default().bg(bar_bg).fg(Color::Indexed(253));
    let hint_style = Style::default()
        .bg(bar_bg)
        .fg(Color::Indexed(250))
        .add_modifier(Modifier::ITALIC);

    // Breathing room above.
    insert_line(term, Line::from(""))?;

    // Row 1: command bar — the stash left by this call's ToolCall
    // event, matched on call id so a parallel batch can't mislabel a
    // card. Missing stash falls back to the tool's name rather than
    // dropping the row: a card with no header is unreadable, and the
    // name is the one thing the result event always carries.
    let pending = take_pending_bar(app, call_id).unwrap_or_else(|| PendingBar {
        // Replayed history carries no tool name on the result entry,
        // so the generic word beats an empty chip.
        leading: match tool_name {
            "" => " tool ".to_string(),
            n => format!(" {} ", n.to_ascii_lowercase()),
        },
        body: String::new(),
        wait: BarWait::Run,
    });
    insert_line_bg(
        term,
        Line::from(vec![
            Span::styled(pending.leading, bar_style),
            Span::styled(pending.body, bar_style),
        ]),
        Some(bar_style),
    )?;

    // Output preview: last N lines. If more, show a truncation marker.
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len();
    if total > TOOL_PREVIEW_LINES {
        let hidden = total - TOOL_PREVIEW_LINES;
        insert_line_bg(
            term,
            Line::from(vec![Span::styled(
                format!("  … ({} earlier lines, ctrl+o to expand)", hidden),
                hint_style,
            )]),
            Some(bar_style),
        )?;
    }
    let start = total.saturating_sub(TOOL_PREVIEW_LINES);
    for line in &lines[start..] {
        // Prefix with 2 spaces for visual indent inside the card.
        // Expand tabs so the bg doesn't tear open on tab-indented output.
        insert_line_bg(
            term,
            Line::from(vec![
                Span::styled("  ", dim_style),
                Span::styled(expand_tabs(line), dim_style),
            ]),
            Some(dim_style),
        )?;
    }

    // Empty divider row inside the card.
    insert_line_bg(
        term,
        Line::from(vec![Span::styled("", bar_style)]),
        Some(bar_style),
    )?;

    // Took Xs (right-side info, italic dim on the card bg).
    let took_str = if elapsed_ms < 50 {
        format!("Took {}ms", elapsed_ms)
    } else {
        format!("Took {:.1}s", elapsed_ms as f64 / 1000.0)
    };
    insert_line_bg(
        term,
        Line::from(vec![Span::styled(format!("  {}", took_str), hint_style)]),
        Some(bar_style),
    )?;

    // Breathing room below.
    insert_line(term, Line::from(""))?;
    Ok(())
}

/// Insert a collapsed skill invocation card into scrollback. Mirrors
/// PI's `SkillInvocationMessageComponent` (`skill-invocation-message.ts`)
/// in its collapsed state: a single row with `[skill] name (Ctrl+O to
/// expand)`, styled with the same subtle bg used for custom messages.
/// The expanded body lands in scrollback via `expand_last_skill_block`.
/// Rows of the collapsed skill card as `(line, row_background)` pairs.
///
/// Split out from `render_skill_card` so the card's shape is testable
/// without a live terminal — `insert_before` needs a real `Term`.
///
/// The two padded rows carrying `bg` are what make this read as a
/// block rather than a lone tinted line. PI gets them from
/// `SkillInvocationMessageComponent extends Box(1, 1, customMessageBg)`
/// — a padding of 1 whose rows are painted with the background. Our
/// `render_user_echo` already builds the same pad/content/pad shape
/// for user messages; the skill card was emitting unstyled blanks
/// instead, so an invoked skill barely announced itself.
fn skill_card_rows(name: &str) -> Vec<(Line<'static>, Option<Style>)> {
    let bg = Style::default()
        .bg(Color::Indexed(236))
        .fg(Color::Indexed(255));
    let dim = Style::default().bg(Color::Indexed(236)).fg(Color::DarkGray);
    let pad = || (Line::from(vec![Span::styled("", bg)]), Some(bg));
    vec![
        (Line::from(""), None),
        pad(),
        (
            Line::from(vec![
                Span::styled("  [skill] ".to_string(), bg.add_modifier(Modifier::BOLD)),
                Span::styled(name.to_string(), bg),
                Span::styled(" (Ctrl+O to expand)".to_string(), dim),
            ]),
            Some(bg),
        ),
        pad(),
        (Line::from(""), None),
    ]
}

fn render_skill_card(term: &mut Term, name: &str) -> Result<()> {
    for (line, bg) in skill_card_rows(name) {
        match bg {
            Some(b) => insert_line_bg(term, line, Some(b))?,
            None => insert_line(term, line)?,
        }
    }
    Ok(())
}

const REPORT_PREVIEW_LINES: usize = 3;

fn report_header(line: &str) -> Option<(&str, &str)> {
    let (header, _) = line.strip_prefix("[agent ")?.split_once(']')?;
    let (id, state) = header.split_once(" finished: ")?;
    (id.strip_prefix('a').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        && matches!(state, "done" | "failed" | "stopped" | "limit_reached" | "interrupted"))
        .then_some((id, state))
}

/// The name of agent `id` in this run, from its brief.
fn agent_codename(id: &str) -> Option<String> {
    let reg = crate::agent_registry::global()?;
    let entry = reg.snapshot().into_iter().find(|e| e.id == id)?;
    let brief = crate::memory::read_limited(&entry.dir.join("brief.md"), 64 * 1024).ok()?;
    crate::agent::brief::front_matter_get(&brief, "name")
        .map(|n| agents_strip::sanitize(&n))
        .filter(|n| !n.trim().is_empty() && n != "(none)")
}

fn is_agent_report(msg: &str) -> bool {
    msg.lines().next().and_then(report_header).is_some() || msg.starts_with("[chain finished] ")
        || group_notice(msg).is_some()
}

/// A background chain's final notice (`[chain c1 finished: ...]`) or a
/// background batch's integration notice (`[batch b1 integration] ...`).
fn group_notice(msg: &str) -> Option<&str> {
    let head = msg.lines().next()?;
    let (header, _) = head.split_once(']')?;
    let rest = header.strip_prefix("[chain c").or_else(|| header.strip_prefix("[batch b"))?;
    rest.split_once(' ').is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .then(|| &head[..=header.len()])
}

fn report_preview(msg: &str, width: usize, key: &str) -> String {
    let headline = msg.lines().next().unwrap_or_default();
    let headline = if let Some((id, state)) = report_header(headline) {
        // How it ended, from the report (a limit and its config key, a
        // failure's reason), not just the state word.
        let outcome = crate::agent_registry::AgentState::from_disk_str(state)
            .map(|s| agents_strip::outcome_from_report(s, msg.split_once("] ").map(|(_, r)| r)))
            .unwrap_or_else(|| state.to_string());
        let glyph = match state {
            "done" => "✓",
            "limit_reached" => "⏱",
            "failed" => "✗",
            _ => "■",
        };
        match agent_codename(id) {
            Some(name) => format!("{glyph} [{name} ({id}) {outcome}]"),
            None => format!("{glyph} [agent {id} {outcome}]"),
        }
    } else if msg.starts_with("[chain finished] ") {
        "[chain finished]".into()
    } else if let Some(h) = group_notice(msg) {
        h.to_string()
    } else {
        "[agent report]".into()
    };
    let summary = msg.split_once("\n## Summary\n").map(|(_, rest)| rest)
        .unwrap_or_else(|| msg.split_once("] ").map_or(msg, |(_, rest)| rest));
    let mut rows = vec![headline];
    for line in summary.lines().map(str::trim).filter(|l| !l.is_empty() && !((l.starts_with("[progress ") || l.starts_with("[plan ")) && l.ends_with(']'))).take_while(|l| !l.starts_with("## ")).take(REPORT_PREVIEW_LINES) {
        let clean = agents_strip::sanitize(line);
        let short = agents_strip::truncate_to_width(&clean, width.min(100).saturating_sub(5));
        if short.len() < clean.len() {
            rows.push(format!("{short}…"));
        } else if !short.is_empty() {
            rows.push(short);
        }
    }
    rows.push(format!("… {key} shows the full report"));
    rows.join("\n")
}

/// Recover a capped report only from the registered agent directory, and
/// only if the file still starts with that report's exact delivered text.
fn expand_agent_report(report: &str) -> String {
    let Some(registry) = crate::agent_registry::global() else { return report.to_owned() };
    let entries = registry.snapshot();
    let mut expanded = report.to_owned();
    // Also handles multiple finished reports batched into one prompt.
    for part in report.split_inclusive("\n").filter(|line| line.starts_with("…(report truncated at ")) {
        let marker = part.trim_end();
        let Some((_, path)) = marker.split_once(" KiB; full report: ") else { continue };
        let Some(path) = path.strip_suffix(')') else { continue };
        let Some(file) = entries.iter().map(|e| e.dir.join("report.md")).find(|p| p.to_string_lossy() == path) else { continue };
        let Ok(full) = crate::memory::read_limited(&file, 8 * 1024 * 1024) else { continue };
        let prefix_len = 8192.min(full.len());
        let mut boundary = prefix_len;
        while !full.is_char_boundary(boundary) { boundary -= 1; }
        if full.len() <= boundary { continue; }
        let capped = format!("{}\n{marker}", &full[..boundary]);
        if let Some(index) = expanded.find(&capped) {
            expanded.replace_range(index..index + capped.len(), &full);
        }
    }
    expanded
}

fn cache_report(app: &mut App, report: &str) {
    const RECENT_REPORT_LIMIT: usize = 16;
    if app.collapsed_reports.len() == RECENT_REPORT_LIMIT {
        app.collapsed_reports.pop_front();
    }
    app.collapsed_reports.push_back(report.to_owned());
}

fn collapsed_report_preview(term: &Term, app: &mut App, report: &str) -> String {
    let width = term.size().map(|size| size.width).unwrap_or(80) as usize;
    let key = app.bindings.get(crate::keys::ActionId::ToggleAgentsStrip)
        .map_or_else(|| "Ctrl+G".to_owned(), |key| key.to_string());
    cache_report(app, report);
    report_preview(report, width, &key)
}

fn render_prompt_echo(term: &mut Term, app: &mut App, msg: &str) -> Result<()> {
    if is_agent_report(msg) {
        let preview = collapsed_report_preview(term, app, msg);
        render_user_echo(term, &preview)
    } else {
        render_user_echo(term, msg)
    }
}

/// Insert a PI-style gray card into scrollback.
fn render_user_echo(term: &mut Term, msg: &str) -> Result<()> {
    // 256-color palette (Indexed 238) — visible on tmux-256color too;
    // truecolor fails silently there.
    let user_bg = Style::default()
        .bg(Color::Indexed(238))
        .fg(Color::Indexed(255));
    insert_line(term, Line::from(""))?;
    insert_line_bg(
        term,
        Line::from(vec![Span::styled("", user_bg)]),
        Some(user_bg),
    )?;
    for line in msg.lines() {
        insert_line_bg(
            term,
            Line::from(vec![
                Span::styled("  ", user_bg),
                Span::styled(expand_tabs(line), user_bg),
            ]),
            Some(user_bg),
        )?;
    }
    insert_line_bg(
        term,
        Line::from(vec![Span::styled("", user_bg)]),
        Some(user_bg),
    )?;
    insert_line(term, Line::from(""))?;
    Ok(())
}

/// Redraw a session's transcript into scrollback by walking its
/// entries and dispatching each to `on_agent_event` (assistant text
/// / tool calls / tool results) or rendering directly (user echo,
/// compaction markers, branch summaries). Called from
/// KeyAction::ResumeSession so `/resume` shows the full past
/// conversation, matching PI's behavior.
/// Upper bound on how many trailing session entries we *visually*
/// repaint into scrollback on resume. The full history is always
/// loaded into the model's context by `Agent::load_session` — this cap
/// only affects the cosmetic transcript redraw. Without it, resuming a
/// long session (hundreds of tool calls / large payloads) paints every
/// line one-by-one through `insert_before`, which is slow terminal I/O
/// and floods the screen for many seconds before the prompt appears.
///
/// Overridable via `max_replay_entries` in config.toml; this is the
/// fallback when the field is unset.
const DEFAULT_MAX_REPLAY_ENTRIES: usize = 40;

fn replay_history(term: &mut Term, app: &mut App, entries: &[session::SessionEntry]) -> Result<()> {
    // Ensure any live-streaming state is fresh (fenced-block toggle etc).
    app.md_state = crate::render::markdown::MdState::default();
    app.stream_buf.clear();
    app.thinking_buf.clear();
    app.pending_tool_calls.clear();
    app.collapsed_reports.clear();

    // Only repaint the tail of long transcripts. The hidden prefix is
    // still in context; we just note how much was elided so the user
    // knows the screen isn't the whole story. `max_replay_entries` (from
    // config.toml) tunes the cap; 0 shows only the summary line.
    let cap = app.max_replay_entries;
    let entries: &[session::SessionEntry] = if entries.len() > cap {
        let hidden = entries.len() - cap;
        insert_line(
            term,
            Line::from(vec![Span::styled(
                format!(
                    "[{hidden} earlier entries hidden — full history loaded into context; showing last {cap}]"
                ),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            )]),
        )?;
        insert_line(term, Line::from(""))?;
        &entries[entries.len() - cap..]
    } else {
        entries
    };

    for entry in entries {
        match entry {
            session::SessionEntry::Message { role, content, .. } => match role.as_str() {
                "user" => render_prompt_echo(term, app, content)?,
                "assistant" => {
                    // Feed a single big TextDelta so on_agent_event
                    // splits on newlines + renders through markdown
                    // exactly like the live streaming path.
                    let mut text = content.clone();
                    if !text.ends_with('\n') {
                        text.push('\n');
                    }
                    on_agent_event(
                        term,
                        app,
                        AgentEvent::TextDelta {
                            content_index: 0,
                            text,
                        },
                    )?;
                    // Blank spacer between assistant reply and next turn.
                    insert_line(term, Line::from(""))?;
                }
                _ => {}
            },
            session::SessionEntry::ToolCall {
                id,
                tool_name,
                arguments,
                ..
            } => {
                on_agent_event(
                    term,
                    app,
                    AgentEvent::ToolCall {
                        content_index: 0,
                        call: crate::event::ToolCall {
                            id: id.clone(),
                            name: tool_name.clone(),
                            arguments: arguments.clone(),
                        },
                    },
                )?;
            }
            session::SessionEntry::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } => {
                on_agent_event(
                    term,
                    app,
                    AgentEvent::ToolResult {
                        call_id: tool_call_id.clone(),
                        tool_name: String::new(),
                        content: content.clone(),
                        is_error: *is_error,
                        elapsed_ms: 0,
                    },
                )?;
            }
            session::SessionEntry::Compaction {
                summary,
                replaced_count,
                ..
            } => {
                let preview: String = summary
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(80)
                    .collect();
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        format!("[compaction: {replaced_count} msgs → {preview}]"),
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    )]),
                )?;
            }
            session::SessionEntry::BranchSummary { summary, .. } => {
                let preview: String = summary
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(80)
                    .collect();
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        format!("[branch summary: {preview}]"),
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    )]),
                )?;
            }
            session::SessionEntry::SkillInvocation {
                name,
                location,
                base_dir,
                body,
                user_message,
                ..
            } => {
                on_agent_event(
                    term,
                    app,
                    AgentEvent::SkillInvocation {
                        name: name.clone(),
                        location: location.clone(),
                        base_dir: base_dir.clone(),
                        body: body.clone(),
                        user_message: user_message.clone(),
                    },
                )?;
            }
            _ => {}
        }
    }
    // Flush any tail assistant text that didn't end on a newline.
    flush_stream_buf(term, app)?;
    Ok(())
}

/// The read-only live agent panel while it is open: a full-screen
/// terminal on the alternate screen, and what it shows.
struct AgentPanel {
    term: Term,
    view: crate::mode::agent_panel::PanelView,
    screen: AgentPanelScreen,
}

/// Owns the screen switch from the first write, including setup failures.
struct AgentPanelScreen(bool);

impl AgentPanelScreen {
    fn leave(&mut self) -> io::Result<()> {
        crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen)?;
        self.0 = false;
        Ok(())
    }
}

impl Drop for AgentPanelScreen {
    fn drop(&mut self) {
        if self.0 {
            let _ = self.leave();
            crate::mode::agent_panel::release();
            if std::thread::panicking() {
                let _ = disable_raw_mode();
                crate::render::raw_tty::set_raw_mode(false);
                let _ = crossterm::execute!(io::stdout(), DisableBracketedPaste, crossterm::cursor::Show);
            }
        }
    }
}

fn dock_overlay_open(app: &App) -> bool {
    app.profile_delete.is_some() || app.summary_prompt.is_some() || app.resume_picker.is_some()
        || app.agents_picker.is_some() || app.fork_picker.is_some() || app.model_picker.is_some()
        || app.palette.is_some() || app.settings_menu.is_some() || app.keybindings_menu.is_some()
}

/// Grow only for optional running-worker detail rows, and only on a tall
/// terminal. Compact worker rows still use the existing input slack.
fn wanted_dock_height(app: &App) -> u16 {
    wanted_dock_height_at(app, app.agents_view.draw_width(), app.term_rows)
}

/// [`wanted_dock_height`] for a dock drawn `width` columns wide. The agent
/// panel draws the dock in the left column of its split, which is narrower
/// than the terminal: long activity labels then need continuation rows the
/// full-width measurement did not count, so the height has to be re-derived
/// at the width that will actually be drawn.
fn wanted_dock_height_at(app: &App, width: u16, term_rows: u16) -> u16 {
    if app.account_editor.is_some() { return super::overlay::wanted_height(term_rows, DOCK_HEIGHT); }
    if app.backup_import.is_some() {
        return crate::mode::backup_import::ImportView::wanted_height(term_rows, DOCK_HEIGHT);
    }
    if app.profile_editor.is_some() {
        return crate::mode::profile_editor::ProfileEditor::wanted_height(term_rows, DOCK_HEIGHT);
    }
    if app.ask_user.is_some() {
        return crate::mode::ask_user::AskView::wanted_height(term_rows, DOCK_HEIGHT);
    }
    if term_rows < agents_strip::DETAIL_TERM_ROWS || dock_overlay_open(app) {
        return DOCK_HEIGHT;
    }
    let detailed = agents_strip::detailed_strip_height_at(&app.agents_view, width);
    let compact = agents_strip::strip_height(&app.agents_view, term_rows, false);
    DOCK_HEIGHT + detailed.saturating_sub(compact)
}

/// Rows the dock has grown by for the agents strip, as far as `area`
/// actually has them.
fn dock_extra(app: &App, area: Rect) -> u16 {
    app.dock_h
        .saturating_sub(DOCK_HEIGHT)
        .min(area.height.saturating_sub(DOCK_HEIGHT))
}

/// On resize, anchor the inline viewport from its previous top, clamped
/// so the dock still fits. Ratatui 0.29 otherwise queries the cursor in
/// `resize`, which races with the active EventStream.
fn sync_inline_size(term: &mut Term) -> Result<Size> {
    let screen = term.size()?;
    if term.backend_mut().inline_size != Some(screen) {
        let old = term.get_frame().area();
        let top = old.y.min(screen.height.saturating_sub(old.height));
        term.set_cursor_position((0, top))?;
        term.backend_mut().cursor = Some((0, top).into());
        term.resize(Rect::from((ratatui::layout::Position::ORIGIN, screen)))?;
        term.backend_mut().inline_size = Some(screen);
    }
    Ok(screen)
}

/// Rebuild the inline viewport at a new height. ratatui 0.29 cannot
/// resize an inline viewport in place, so the dock is cleared and a new
/// one is anchored to the old one's position. Growing pushes the
/// scrollback up; shrinking keeps a bottom-pinned dock at the bottom.
fn set_dock_height(term: &mut Term, app: &mut App, height: u16) -> Result<()> {
    let old = term.get_frame().area();
    let screen = term.size()?;
    let old_bottom = old.y.saturating_add(old.height);
    let bottom = if old_bottom == screen.height { screen.height } else { old_bottom.min(screen.height) };
    let top = if height < old.height { bottom.saturating_sub(height) } else { old.y };
    term.clear()?;
    term.set_cursor_position((0, top))?;
    *term = Terminal::with_options(
        DockBackend::at(ratatui::layout::Position { x: 0, y: top }),
        TerminalOptions { viewport: Viewport::Inline(height) },
    )?;
    term.backend_mut().inline_size = Some(screen);
    app.dock_h = height;
    Ok(())
}

/// Draw the screen: the inline dock normally, the full-screen split while
/// the agent panel is open. Every redraw goes through here.
fn redraw(term: &mut Term, app: &mut App) -> Result<()> {
    if !crate::diagnostics::enabled() {
        return redraw_inner(term, app);
    }
    crate::diagnostics::ui_phase(crate::diagnostics::UiPhase::Render);
    let mut span = crate::diagnostics::Span::new(crate::diagnostics::Metric::Redraw, crate::diagnostics::Label::None);
    let result = redraw_inner(term, app);
    span.finish(result.is_ok());
    result
}

fn redraw_inner(term: &mut Term, app: &mut App) -> Result<()> {
    if let Some(mut p) = app.agent_panel.take() {
        let r = {
            let AgentPanel { term: full, view, .. } = &mut p;
            full.draw(|f| {
                let area = f.area();
                draw_split(f.buffer_mut(), area, app, view);
            })
            .map(|_| ())
        };
        app.agent_panel = Some(p);
        return r.map_err(Into::into);
    }
    let screen = sync_inline_size(term)?;
    // The inline dock spans the terminal, so that is the width its strip is
    // measured at (the panel split records the narrower left column instead).
    app.agents_view.note_draw_area(screen.width, app.term_rows);
    let want = wanted_dock_height(app);
    if want != app.dock_h {
        set_dock_height(term, app, want)?;
    }
    term.draw(|f| {
        let area = f.area();
        draw_dock(f.buffer_mut(), area, app);
    })?;
    Ok(())
}

/// Re-derive `app.dock_h` for the split's left column and return the dock
/// area to draw in. The inline viewport is not touched: the panel lives on
/// the alternate screen, and `close_agent_panel` re-syncs the inline one.
/// Cheap and pure over `App`, so it runs on every split frame — that keeps
/// the height right through agent state changes (a worker starting or
/// finishing adds or drops a detail row) and through resizes.
fn split_dock_height(app: &mut App, left: Rect) -> u16 {
    // Measure at the left column: the strip's continuation rows and the
    // detailed-layout check both depend on the width it is drawn in.
    app.agents_view.note_draw_area(left.width, app.term_rows);
    let want = wanted_dock_height_at(app, left.width, app.term_rows);
    // Never taller than the column it lives in (the conversation keeps
    // whatever is left; the existing wrap cap still limits the extra rows).
    app.dock_h = want.min(left.height);
    app.dock_h
}

/// Left: the recent conversation above the usual dock. Right: the panel.
fn draw_split(buf: &mut Buffer, area: Rect, app: &mut App, view: &crate::mode::agent_panel::PanelView) {
    use crate::mode::agent_panel as ap;
    let (left, right) = ap::split(area);
    let dock_h = split_dock_height(app, left);
    let convo = Rect { height: left.height - dock_h, ..left };
    let dock = Rect { y: left.y + convo.height, height: dock_h, ..left };
    ap::draw_conversation(buf, convo);
    draw_dock(buf, dock, app);
    ap::draw_panel(buf, right, view, std::time::Instant::now());
}

/// Open the live panel for agent `id`: enter the alternate screen and
/// start holding scrollback output for later.
fn open_agent_panel(term: &mut Term, app: &mut App, id: &str) -> Result<()> {
    let Some(reg) = crate::agent_registry::global() else {
        return insert_line(term, Line::from(Span::styled("no agent registry in this session", Style::default().fg(Color::Yellow))));
    };
    let snapshot = reg.snapshot();
    let Some(entry) = snapshot.iter().find(|e| e.id == id) else {
        return insert_line(term, Line::from(Span::styled(format!("no agent {id} in this session"), Style::default().fg(Color::Yellow))));
    };
    if app.agent_panel.is_some() {
        close_agent_panel(term, app)?;
    }
    let label = agent_detail::collect_rows(&snapshot, std::time::Instant::now())
        .into_iter()
        .find(|r| r.id == id)
        .and_then(|r| r.label.or(r.role));
    let view = crate::mode::agent_panel::PanelView::new(entry, label);
    let screen = AgentPanelScreen(true);
    crossterm::execute!(io::stdout(), crossterm::terminal::EnterAlternateScreen)?;
    let mut full = Terminal::new(DockBackend::new())?;
    full.clear()?;
    crate::mode::agent_panel::hold();
    app.agent_panel_id = Some(id.to_string());
    app.agent_panel = Some(AgentPanel { term: full, view, screen });
    redraw(term, app)
}

/// Close the panel: back to the inline screen, then write everything held
/// back meanwhile into the real scrollback.
fn close_agent_panel(term: &mut Term, app: &mut App) -> Result<()> {
    app.agent_panel_id = None;
    let Some(mut panel) = app.agent_panel.take() else {
        return Ok(());
    };
    let leave = panel.screen.leave();
    let held = crate::mode::agent_panel::release();
    leave?;
    // The inline viewport did not receive resize events on the alternate
    // screen; synchronize it before inserting any rows into scrollback.
    sync_inline_size(term)?;
    for rec in held {
        let spans: Vec<Span> = rec.spans.into_iter().map(|(t, st)| Span::styled(t, st)).collect();
        match rec.bg {
            Some(bg) => insert_line_bg_raw(term, Line::from(spans), Some(bg))?,
            None => insert_line_raw(term, Line::from(spans))?,
        }
    }
    term.clear()?;
    redraw(term, app)
}

/// Insert a line into scrollback above the viewport. Wraps to
/// multiple rows when the content exceeds the terminal width so long
/// assistant replies stay visible instead of getting silently
/// truncated at the right edge (matches PI's wrapping — see
/// SCR-20260808-sihi.png).
fn insert_line(term: &mut Term, line: Line<'_>) -> Result<()> {
    if crate::mode::agent_panel::record(&line, None) {
        return Ok(());
    }
    insert_line_raw(term, line)
}

/// [`insert_line`] without recording: writes straight to scrollback.
fn insert_line_raw(term: &mut Term, line: Line<'_>) -> Result<()> {
    insert_line_bg_raw(term, line, None)
}

/// Wrap styled graphemes by display columns, preserving indentation and
/// breaking at a space when possible. Long unbroken text (including CJK)
/// wraps without dropping characters; tabs expand, zero-width characters
/// stay attached, combined emoji are never split (see
/// [`crate::render::layout::wrap_line`]).
fn wrap_scrollback(line: &Line<'_>, width: usize, base: Style) -> Vec<Vec<(Span<'static>, usize)>> {
    crate::render::layout::wrap_line(line, width, base)
}

/// Insert one line with an optional full-row background style. If
/// `bg_style` is Some, unset cells beyond the text get that style
/// (PI's "user echo" gray bar effect).
fn insert_line_bg(term: &mut Term, line: Line<'_>, bg_style: Option<Style>) -> Result<()> {
    if crate::mode::agent_panel::record(&line, bg_style) {
        return Ok(());
    }
    insert_line_bg_raw(term, line, bg_style)
}

fn image_note(term: &mut Term, message: String) -> Result<()> {
    insert_line(term, Line::from(Span::styled(message, Style::default().add_modifier(Modifier::DIM))))
}

/// Why an image cannot be drawn here, if it cannot (panel open, or the
/// terminal does not do inline images). `label` names it in the note.
fn inline_image_blocked(app: &App, label: &str) -> Option<String> {
    if app.agent_panel.is_some() {
        return Some(format!("[image: {label} — not shown while the agent panel is open]"));
    }
    match inline_image::support() {
        Support::Off(reason) => Some(format!(
            "inline images are off here ({reason}); NANOPI_INLINE_IMAGES=iterm2 forces them"
        )),
        Support::Iterm2 => None,
    }
}

/// Draw `data` in a `width` x `rows` box just above the dock. The box is
/// reserved first, so the image can never push the dock or tear it.
fn draw_inline_image(term: &mut Term, app: &mut App, data: &[u8], width: u16, rows: u16) -> Result<()> {
    let sequence = inline_image::encode(data, width, rows)?;
    term.insert_before(rows, |_| {})?;
    // insert_before can scroll and can move the dock. The reserved rows
    // now end just above its *new* top. The image may move the cursor,
    // so explicitly put it back inside the dock before redrawing.
    let top = term.get_frame().area().y;
    crossterm::queue!(term.backend_mut(), crossterm::cursor::MoveTo(2, top - rows))?;
    term.backend_mut().write_all(sequence.as_bytes())?;
    term.set_cursor_position((0, top))?;
    term.clear()?;
    term.backend_mut().flush()?;
    redraw(term, app)
}

/// `/image-test`: draw the nanopi logo, to check the terminal shows
/// inline images.
fn show_test_image(term: &mut Term, app: &mut App) -> Result<()> {
    if let Some(why) = inline_image_blocked(app, "nanopi-logo.png") {
        return image_note(term, why);
    }
    let screen = sync_inline_size(term)?;
    let dock = term.get_frame().area();
    let pixels = inline_image::dimensions(inline_image::LOGO_PNG);
    let Some((width, rows)) = inline_image::image_box(screen.width.min(44), screen.height, dock.height, pixels) else {
        return image_note(term, "[image: nanopi-logo.png — terminal too small]".into());
    };
    draw_inline_image(term, app, inline_image::LOGO_PNG, width, rows)
}

const IMAGE_USAGE: &str = "usage: /image <path>   (PNG, JPEG or GIF; shown here only, not sent to the model)";

/// Resolve `/image`'s argument: surrounding quotes dropped, `~` expanded,
/// relative paths taken from the session's working directory.
fn image_path(arg: &str, cwd: &std::path::Path) -> Option<std::path::PathBuf> {
    let t = arg.trim();
    let t = ['"', '\'']
        .iter()
        .find_map(|q| t.strip_prefix(*q).and_then(|r| r.strip_suffix(*q)))
        .unwrap_or(t);
    if t.is_empty() {
        return None;
    }
    let p = crate::paths::expand_home(t);
    Some(if p.is_absolute() { p } else { cwd.join(p) })
}

/// Read an image file for display, or say in one line why not.
fn load_display_image(path: &std::path::Path) -> std::result::Result<(Vec<u8>, &'static str), String> {
    let shown = path.display();
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot open {shown}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{shown} is not a file"));
    }
    if meta.len() > inline_image::MAX_FILE_BYTES {
        return Err(format!(
            "{shown} is {} bytes; images up to {} bytes can be shown",
            meta.len(),
            inline_image::MAX_FILE_BYTES
        ));
    }
    use std::io::Read as _;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // If the path becomes a pipe between metadata and open, never wait
    // for a writer. Verify the actual opened handle before reading it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| format!("cannot open {shown}: {e}"))?;
    if !file.metadata().map_err(|e| format!("cannot inspect {shown}: {e}"))?.is_file() {
        return Err(format!("{shown} is not a file"));
    }
    let mut data = Vec::new();
    file.take(inline_image::MAX_FILE_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|e| format!("cannot read {shown}: {e}"))?;
    if data.len() as u64 > inline_image::MAX_FILE_BYTES {
        return Err(format!("{shown}: images up to {} bytes can be shown", inline_image::MAX_FILE_BYTES));
    }
    match crate::util::image_detect::detect_media_type(&data) {
        Some(t) if inline_image::displayable(t) => Ok((data, t)),
        Some(t) => Err(format!("{shown} is {t}; only PNG, JPEG and GIF can be shown inline")),
        None => Err(format!("{shown} is not a PNG, JPEG or GIF image")),
    }
}

/// `/image <path>`: show a local image above the dock. Display only —
/// nothing is added to the conversation or sent to the model.
fn show_image_file(term: &mut Term, app: &mut App, arg: &str) -> Result<()> {
    let Some(path) = image_path(arg, &app.cwd) else {
        return image_note(term, IMAGE_USAGE.into());
    };
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = agents_strip::sanitize(&name);
    if let Some(why) = inline_image_blocked(app, &name) {
        return image_note(term, why);
    }
    let (data, _) = match load_display_image(&path) {
        Ok(v) => v,
        Err(why) => return image_note(term, agents_strip::sanitize(&why)),
    };
    let pixels = inline_image::dimensions(&data);
    let screen = sync_inline_size(term)?;
    let dock = term.get_frame().area();
    let Some((width, rows)) = inline_image::image_box(screen.width, screen.height, dock.height, pixels) else {
        return image_note(term, format!("[image: {name} — terminal too small]"));
    };
    let size = pixels.map(|(w, h)| format!(" {w}x{h}")).unwrap_or_default();
    image_note(term, format!("[image: {name}{size}]"))?;
    draw_inline_image(term, app, &data, width, rows)
}

fn insert_line_bg_raw(term: &mut Term, line: Line<'_>, bg_style: Option<Style>) -> Result<()> {
    sync_inline_size(term)?;
    let width = term.size()?.width.max(1);
    let rows = wrap_scrollback(&line, usize::from(width), bg_style.unwrap_or_default());
    // Bound each temporary buffer, not the amount of output displayed.
    for chunk in rows.chunks(64) {
        term.insert_before(chunk.len() as u16, |buf: &mut Buffer| {
            for (y, row) in chunk.iter().enumerate() {
                let y = y as u16;
                let mut x = 0;
                for (glyph, columns) in row {
                    let end = x + columns;
                    if end > usize::from(buf.area.width) {
                        // wrap_line never produces this (over-wide graphemes
                        // become escapes); stay safe if the width raced.
                        break;
                    }
                    buf[(x as u16, y)].set_symbol(&glyph.content).set_style(glyph.style);
                    // Inline insert_before draws every cell (not a buffer diff).
                    // Printing a space here would overwrite the wide glyph's
                    // second column. The glyph has already advanced the cursor.
                    for continuation in x + 1..end {
                        buf[(continuation as u16, y)].set_symbol("").set_style(glyph.style);
                    }
                    x = end;
                }
                if let Some(bg) = bg_style {
                    for x in x as u16..buf.area.width {
                        buf[(x, y)].set_style(bg);
                    }
                }
            }
        })?;
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// Dock rendering (5-row region at bottom)
// ─────────────────────────────────────────────────────────────────────

/// Compute the `[start, end)` slice of buffer lines to show in the input
/// box so the cursor row stays visible. Once the buffer overflows the
/// `visible` window, the window anchors to the bottom (cursor pinned to
/// the last visible row) — Claude Code's bounded-viewport scroll.
fn input_scroll_window(cursor_row: usize, total: usize, visible: usize) -> (usize, usize) {
    let visible = visible.max(1);
    let start = if cursor_row < visible {
        0
    } else {
        cursor_row + 1 - visible
    };
    let end = (start + visible).min(total);
    (start, end)
}

/// One on-screen row of the input box after soft-wrapping. Points back
/// into a logical line by byte range so the renderer can slice the text
/// and place the cursor without re-measuring.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InputDisplayRow {
    /// Which logical line (index into `TextBuffer::lines`) this came from.
    logical_row: usize,
    /// First wrapped segment of its logical line — gets the `> ` marker.
    is_first: bool,
    /// Byte range `[start, end)` within the logical line.
    start: usize,
    end: usize,
}

/// Soft-wrap logical input lines to `width` display columns (wide/CJK
/// chars count as 2). Returns the flat list of display rows plus the
/// index of the row the cursor sits on. A long single line becomes
/// several display rows so its tail — and the cursor — stay visible.
fn wrap_input_lines(
    lines: &[String],
    width: usize,
    cursor: (usize, usize),
) -> (Vec<InputDisplayRow>, usize) {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    let width = width.max(1);
    let (crow, ccol) = cursor;
    let mut rows: Vec<InputDisplayRow> = Vec::new();
    let mut cursor_index = 0usize;
    for (li, line) in lines.iter().enumerate() {
        let seg_start_before = rows.len();
        let mut seg_start = 0usize;
        let mut col = 0usize;
        let mut is_first = true;
        // Whole graphemes: a ZWJ emoji or base + combining mark is never
        // split across display rows.
        for (bi, glyph) in line.grapheme_indices(true) {
            let w = glyph.width();
            if col + w > width && bi > seg_start {
                rows.push(InputDisplayRow {
                    logical_row: li,
                    is_first,
                    start: seg_start,
                    end: bi,
                });
                is_first = false;
                seg_start = bi;
                col = 0;
            }
            col += w;
        }
        // Always push the trailing segment (covers empty lines too).
        rows.push(InputDisplayRow {
            logical_row: li,
            is_first,
            start: seg_start,
            end: line.len(),
        });
        // Leave a visible cell for the cursor when it sits just after a
        // full row; otherwise Paragraph clips it at the right edge.
        if li == crow && ccol == line.len() && col >= width {
            rows.push(InputDisplayRow {
                logical_row: li,
                is_first: false,
                start: line.len(),
                end: line.len(),
            });
        }
        // Locate the cursor's display row within this logical line.
        if li == crow {
            let mut found = None;
            for (idx, r) in rows.iter().enumerate().skip(seg_start_before) {
                if ccol >= r.start && ccol < r.end {
                    found = Some(idx);
                    break;
                }
            }
            // At end-of-line (ccol == line.len()) no segment contains it;
            // pin to the last segment of this logical line.
            cursor_index = found.unwrap_or_else(|| rows.len() - 1);
        }
    }
    (rows, cursor_index)
}

/// Pure helper (T-05-05: reuses `agents_strip`'s own sanitization — all
/// text in `view` was already control-char-stripped by `AgentsView::
/// refresh`) building the lines Ctrl+G inserts into scrollback: per-agent
/// activity, turns/tokens, worktree/branch and the report path (D-04).
fn agents_detail_block(app: &App, width: usize) -> Vec<String> {
    agents_strip::expanded_detail_lines(&app.agents_view, width, std::time::Instant::now())
}

/// WR-02: once all agents finish and `app.agents_view` empties out, clear
/// `agents_strip_expanded` so a later, unrelated run's strip always starts
/// collapsed (Ctrl+G is documented as the only way to expand it, per D-05).
/// Without this, an expand left over from a previous run would leak into
/// the next agent's first appearance and immediately dump a detail block
/// into scrollback with no user action.
fn reset_strip_expanded_on_became_empty(app: &mut App, became_empty: bool) {
    if became_empty {
        app.agents_strip_expanded = false;
    }
}

/// What a background `/compact` reports back.
#[derive(Debug)]
struct CompactOutcome {
    ran: bool,
    before: usize,
    after: usize,
    usage: crate::event::Usage,
    endpoint_usage: crate::event::Usage,
    turn_count: u32,
}

/// Compaction is running (a manual `/compact`, or an automatic pass
/// inside a turn): new input waits in `compact_queue` until it ends.
fn compacting(app: &App) -> bool {
    app.compact_task.is_some() || crate::agent::compact_progress::running()
}

/// The input box's frame. While browsing history, the top border names
/// the position: `── History 98/100 ──`.
fn input_block(position: Option<(usize, usize)>) -> Block<'static> {
    let block = Block::default().borders(Borders::TOP | Borders::BOTTOM);
    match position {
        // A short run of border first, so the label reads as part of
        // the line rather than starting flush at the left edge.
        Some((at, total)) => block.title(Line::from(vec![
            Span::raw("──"),
            Span::styled(format!(" History {at}/{total} "), Style::default().fg(Color::DarkGray)),
        ])),
        None => block,
    }
}

fn draw_dock(buf: &mut Buffer, area: Rect, app: &App) {
    // The backup import review takes over the whole dock (no input box:
    // it owns every key, and its own hint line replaces the footer).
    if let Some(form) = &app.account_editor { form.draw(buf, area, &app.input.as_string()); return; }
    if let Some(b) = &app.backup_import {
        b.view.draw(buf, area);
        return;
    }
    if let Some(e) = &app.profile_editor {
        e.draw(buf, area);
        return;
    }
    if let Some(a) = &app.ask_user {
        a.view.draw(buf, area);
        return;
    }
    // Is a dropdown overlay open? When one is, it claims the top 4 rows
    // and the input box collapses to a single content line. When none is
    // open, the input box grows into those rows (up to MAX_INPUT_LINES)
    // and scrolls internally to keep the cursor visible.
    let overlay_open = dock_overlay_open(app);
    // Agents strip height (D-01/D-07/D-08, 05-03-PLAN.md rendering_decision).
    // When an overlay is open the overlay wins the top slack: the strip
    // collapses to its header line only, or hides entirely if there would
    // be under 5 slack rows left (keeps menus from ever shrinking).
    let now = std::time::Instant::now();
    let compact = if overlay_open { None } else { crate::agent::compact_progress::snapshot(now) };
    let strip_h: u16 = if app.agents_view.is_empty() {
        0
    } else if overlay_open {
        // Rows the overlay would get if the strip took none. With an
        // overlay open the input box is 2 borders + exactly 1 content
        // line (`max_input_lines` below is 1), i.e. 3 — counting it as
        // 2 here overstated the slack by a row and let the strip take
        // one anyway, shrinking the dropdown it was meant to protect.
        let base_slack = area.height.saturating_sub(1 + 3 + FOOTER_ROWS); // status + input + footer
        if base_slack < OVERLAY_MIN_ROWS { 0 } else { 1 }
    } else {
        // Rows the dock grew by for the strip (see `wanted_dock_height`).
        let extra = dock_extra(app, area);
        let height = agents_strip::strip_height(&app.agents_view, app.term_rows, app.agents_strip_expanded) + extra;
        if compact.is_some() {
            height.min(area.height.saturating_sub(1 + 3 + FOOTER_ROWS + super::compact_bar::HEIGHT))
        } else {
            height
        }
    };
    // The live compaction panel takes the top slack unless a menu does.
    // Dream's live panel, when no compaction (which wins) or menu shows.
    let dream = if overlay_open || compact.is_some() { None } else { crate::memory::dream_progress::snapshot() };
    let compact_h = if compact.is_some() {
        super::compact_bar::HEIGHT as usize
    } else if dream.is_some() {
        super::compact_bar::DREAM_HEIGHT as usize
    } else {
        0
    };
    let max_input_lines = if overlay_open {
        1
    } else {
        MAX_INPUT_LINES
            .saturating_sub((strip_h.saturating_sub(dock_extra(app, area))) as usize + compact_h)
            .max(1)
    };
    // Content width available for the input text: full dock width minus
    // the 2-column `> ` marker (the box has no left/right border). Wrap
    // the buffer to that width so long lines occupy several display rows
    // instead of running off the right edge.
    let input_width = (area.width as usize).saturating_sub(2);
    let secret = app.profile_wizard.as_ref().is_some_and(|w| w.flow.asking_secret())
        || app.account_editor.as_ref().is_some_and(AccountForm::masked)
        || app.backup_prompt.as_ref().is_some_and(crate::backup::cli::Prompt::masked);
    let masked = [if app.input.is_empty() { String::new() } else { "••••".into() }];
    let (lines, cursor) = if secret { (masked.as_slice(), (0, masked[0].len())) }
        else { (app.input.lines(), app.input.cursor()) };
    let (wrapped_rows, cursor_display_index) = wrap_input_lines(lines, input_width, cursor);
    let input_content_h = wrapped_rows.len().clamp(1, max_input_lines) as u16;

    // An overlay (palette, picker…) squeezes the box to one content row.
    // A long line then used to render only its LAST wrapped segment
    // (scroll-window anchored to the cursor), so a pasted path showed
    // `…3ce42b.png (line 1/1)` and looked truncated from the FRONT while
    // the buffer was fine. With a single visible row, anchor at the
    // START of the cursor's line instead and mark the tail with `…`:
    // what is hidden is what FOLLOWS, which is what a one-row box means
    // everywhere else, and the head of the line — the part that
    // disambiguates `/tmp/…` from `p/…` — stays visible. Secrets keep
    // the masked rendering (nothing of a secret should be shown anyway).
    let (cursor_display_index, single_row_marker) =
        if max_input_lines == 1 && wrapped_rows.len() > 1 && !secret {
            let (crow, _) = cursor;
            let head = wrapped_rows
                .iter()
                .position(|r| r.logical_row == crow)
                .unwrap_or(cursor_display_index);
            (head, true)
        } else {
            (cursor_display_index, false)
        };

    // Layout: [overlay/top-slack] + status(1) + input(2 border+content) +
    // footer(2) + strip(strip_h) = DOCK_HEIGHT. `Min(0)` absorbs the slack
    // at the top so the input box grows upward; when an overlay is open it
    // lands in that same top region. The agents strip sits at the very
    // bottom, under the footer (Claude Code style), drawn from the row
    // budget the input box would otherwise grow into (ratatui 0.29 cannot
    // grow the fixed inline viewport per frame).
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(0),                      // palette / overlay / slack
            Constraint::Length(1),                   // status strip
            Constraint::Length(2 + input_content_h), // input box (borders + content)
            Constraint::Length(1),                   // cwd + branch
            Constraint::Length(1),                   // stats + profile
            Constraint::Length(strip_h),             // agents strip
        ])
        .split(area);

    // ── Overlay menus (dropdown). Priority matches interpret_key:
    // summary > resume > fork > model > slash palette.
    if let Some(confirm) = &app.profile_delete {
        draw_profile_delete(buf, chunks[0], confirm);
    } else if let Some(m) = &app.summary_prompt {
        draw_menu(buf, chunks[0], m, "summarize branch?");
    } else if let Some(m) = &app.settings_menu {
        draw_menu(buf, chunks[0], m, "settings");
    } else if let Some(m) = &app.keybindings_menu {
        draw_menu(buf, chunks[0], m, "keybindings");
    } else if let Some(m) = &app.resume_picker {
        draw_menu(buf, chunks[0], m, "resume session");
    } else if let Some(m) = &app.agents_picker {
        draw_menu(buf, chunks[0], m, "agent");
    } else if let Some(m) = &app.fork_picker {
        draw_menu(buf, chunks[0], m, "user message");
    } else if let Some(m) = &app.model_picker {
        draw_menu(buf, chunks[0], m, "model");
    } else if let Some(m) = &app.palette {
        draw_palette(buf, chunks[0], m);
    } else if let Some(p) = &compact {
        super::compact_bar::draw(buf, chunks[0], p, now, &app.compact_queue);
    } else if let Some(p) = &dream {
        super::compact_bar::draw_dream(buf, chunks[0], p, now);
    }

    // ── Status strip ─────────────────────────────────────────────
    // Priority: tool running (blue bar) > turn thinking > blank.
    draw_status_strip(buf, chunks[1], app);

    // ── Agents strip (UI-01, under the footer) ─────────────────────
    if strip_h > 0 {
        let toggle_key_label = app
            .bindings
            .get(crate::keys::ActionId::ToggleAgentsStrip)
            .map(|s| s.to_string())
            .unwrap_or_else(|| "Ctrl+G".to_string());
        let now = std::time::Instant::now();
        let opts = StripOpts {
            expanded: app.agents_strip_expanded,
            term_rows: app.term_rows,
            toggle_key_label,
            now,
            watch: agent_watch_text(app, now),
        };
        agents_strip::draw_agents_strip(buf, chunks[5], &app.agents_view, &opts);
    }

    // ── Input box ────────────────────────────────────────────────
    // The box shows up to `input_content_h` buffer lines, scrolling so
    // the cursor's line stays visible. The bordered block is
    // (2 + input_content_h) rows total (top ─, content…, bottom ─).
    let (cursor_row, cursor_col) = cursor;
    let total = wrapped_rows.len();
    let visible = input_content_h as usize;
    let (start, end) = input_scroll_window(cursor_display_index, total, visible);

    let marker_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let mut input_lines: Vec<Line> = Vec::with_capacity(end - start);
    for idx in start..end {
        let dr = &wrapped_rows[idx];
        let line = lines.get(dr.logical_row).map(String::as_str).unwrap_or("");
        let text = &line[dr.start..dr.end.min(line.len())];
        // Head-anchored single-row view: the rest of the line does not
        // fit. Clip the text one column early so the `…` marker is
        // never pushed off the right edge (a clipped `…` is no marker
        // at all — the tail marker is the whole point). Applies to the
        // cursor row too, which the head row normally IS.
        let head_clip = single_row_marker && idx == cursor_display_index;
        let text: String = if head_clip {
            use unicode_segmentation::UnicodeSegmentation;
            use unicode_width::UnicodeWidthStr;
            // `> ` marker, the reverse-video cursor cell, and `…` each
            // take a column before the marker can land on-screen.
            let budget = area
                .width
                .saturating_sub(2)
                .saturating_sub(1) // cursor cell
                .saturating_sub(1) // … marker
                as usize;
            let mut out = String::new();
            let mut w = 0usize;
            for g in text.graphemes(true) {
                let cw = g.width();
                if w + cw > budget {
                    break;
                }
                out.push_str(g);
                w += cw;
            }
            out
        } else {
            text.to_string()
        };
        let text = text.as_str();
        // Prompt marker on the first wrapped segment of the first logical
        // line; continuation / wrapped rows get a matching 2-space indent
        // so text stays column-aligned.
        let marker = if dr.logical_row == 0 && dr.is_first {
            "> "
        } else {
            "  "
        };
        let mut spans: Vec<Span> = vec![Span::styled(marker, marker_style)];
        if idx == cursor_display_index {
            // Cursor column is a byte offset into the logical line; make
            // it relative to this display segment.
            use unicode_segmentation::UnicodeSegmentation;
            let rel = cursor_col.saturating_sub(dr.start).min(text.len());
            // Snap to a grapheme start so the cursor block covers a whole
            // combined character (ZWJ emoji, base + combining mark).
            let rel = if rel == text.len() {
                rel
            } else {
                text.grapheme_indices(true)
                    .take_while(|(i, _)| *i <= rel)
                    .last()
                    .map_or(0, |(i, _)| i)
            };
            let (pre, post) = split_at_col(text, rel);
            spans.push(Span::raw(pre.to_string()));
            // Reverse-video block as cursor; grapheme under it or a space.
            let cursor_char = post.graphemes(true).next().unwrap_or(" ");
            spans.push(Span::styled(
                cursor_char.to_string(),
                Style::default().add_modifier(Modifier::REVERSED),
            ));
            spans.push(Span::raw(post.get(cursor_char.len()..).unwrap_or("").to_string()));
            if let Some(note) = &app.status_note {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(
                    format!("({note})"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::ITALIC),
                ));
            }
        } else {
            spans.push(Span::raw(text.to_string()));
        }
        // …and say what was hidden, right where the text stops.
        if head_clip {
            spans.push(Span::styled(
                "…",
                Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
            ));
        }
        // Only when the buffer overflows the box do we hint at scroll
        // position — shown once, on the top visible row.
        if total > visible && idx == start {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(
                format!("(line {}/{})", cursor_row + 1, lines.len()),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            ));
        }
        input_lines.push(Line::from(spans));
    }
    let input_para = Paragraph::new(input_lines)
        .block(input_block(app.input.history_position()));
    input_para.render(chunks[2], buf);

    let width = |row: usize| chunks[row].width as usize;
    let cwd = crate::render::status_line::cwd_display(&app.cwd);
    // Cached: a redraw never touches the filesystem (see `refresh_git_branch`).
    let branch = app.git_branch.branch.as_str();
    Paragraph::new(location_footer(app, &cwd, branch, width(3))).render(chunks[3], buf);
    Paragraph::new(stats_footer(app, width(4))).render(chunks[4], buf);
}

/// How often the tick re-reads the branch when `cwd` has not changed.
const GIT_BRANCH_REFRESH: std::time::Duration = std::time::Duration::from_secs(2);

/// The dock's branch label and when/where it was read.
#[derive(Default)]
struct GitBranchCache {
    branch: String,
    /// The `cwd` the branch was read for; None before the first read.
    cwd: Option<PathBuf>,
    read_at: Option<std::time::Instant>,
    /// Number of `.git/HEAD` reads, for tests.
    #[cfg(test)]
    reads: usize,
}

/// Re-read `app.cwd`'s branch when the cwd changed or the cached value is
/// at least [`GIT_BRANCH_REFRESH`] old. Called from the tick; returns true
/// when it read the filesystem.
fn refresh_git_branch(app: &mut App, now: std::time::Instant) -> bool {
    let cache = &mut app.git_branch;
    let fresh = cache.cwd.as_deref() == Some(app.cwd.as_path())
        && cache.read_at.is_some_and(|at| now.saturating_duration_since(at) < GIT_BRANCH_REFRESH);
    if fresh {
        return false;
    }
    cache.branch = crate::render::status_line::git_branch(&app.cwd);
    cache.cwd = Some(app.cwd.clone());
    cache.read_at = Some(now);
    #[cfg(test)]
    {
        cache.reads += 1;
    }
    true
}

fn location_footer(app: &App, cwd: &str, branch: &str, width: usize) -> Line<'static> {
    use crate::render::status_line::short_session_id;
    use unicode_width::UnicodeWidthStr;

    let cwd = agents_strip::sanitize(cwd);
    let branch = agents_strip::sanitize(branch);
    let session = format!("session {}", short_session_id(&agents_strip::sanitize(&app.session_id)));
    // Protect the session and a useful piece of the path on narrow terminals.
    let session_w = session.width() + FOOTER_SEP_COLS;
    let show_session = width >= session_w + 6;
    let path_and_branch = width - if show_session { session_w } else { 0 };
    let branch_room = if path_and_branch >= 18 && !branch.is_empty() {
        let inner = path_and_branch - 3; // " (" and ")"
        branch.width().min((inner / 2).max(inner.saturating_sub(cwd.width())))
    } else {
        0
    };
    let path_room = path_and_branch - if branch_room > 0 { branch_room + 3 } else { 0 };
    let mut line = Line::from(Span::styled(fit_width(&cwd, path_room), Style::new().fg(Color::Cyan)));
    if branch_room > 0 {
        line.spans.push(Span::styled(" (", STATUS_DIM));
        line.spans.push(Span::styled(fit_width(&branch, branch_room), Style::new().fg(Color::Magenta)));
        line.spans.push(Span::styled(")", STATUS_DIM));
    }
    if show_session {
        push_footer_field(&mut line, width, Span::styled(session, STATUS_DIM));
    }
    if let Some(brief) = footer_brief(app, width.saturating_sub(line.width())) {
        line.spans.push(Span::styled(agents_strip::sanitize(&brief), Style::new().fg(Color::Magenta)));
    }
    line
}

/// Display reasoning controls from the same adapters that write the request.
/// With no explicit setting, we don't infer a provider default.
fn footer_effort(app: &App) -> Option<String> {
    let level = app.thinking?;
    let vendor = app.footer_vendor.as_deref();
    let mut fields = serde_json::json!({});
    let native = app.footer_api_kind == crate::provider::ApiKind::Anthropic;
    if native {
        crate::agent::thinking::write_anthropic(&mut fields, level, &app.model);
    }
    if let Some(vendor) = vendor.filter(|v| (!native || v.id() != "anthropic") && v.supports_thinking(&app.model)) {
        if native {
            fields.as_object_mut()?.remove("thinking");
            vendor.write_anthropic_thinking(&mut fields, level, &app.model);
        } else {
            vendor.write_thinking(&mut fields, level, &app.model);
        }
    }
    if let Some(effort) = fields["output_config"]["effort"].as_str().or(fields["reasoning_effort"].as_str()) {
        Some(format!("effort:{effort}"))
    } else {
        let budget = fields["thinking"]["budget_tokens"].as_u64()?;
        Some(format!("thinking:{}", crate::models::fmt_tokens(budget as u32)))
    }
}

fn stats_footer(app: &App, width: usize) -> Line<'static> {
    use crate::render::status_line;
    use unicode_width::UnicodeWidthStr;

    // Keep both measurements legible before spending columns on the model,
    // vendor, or decoration. Only the main agent's usage since its current
    // account/model became active is used (workers and earlier endpoints
    // are in `/usage`).
    let (pct, ratio) = status_line::context_status(&app.model, app.context_chars);
    let ctx_color = match pct.map(status_line::context_color) {
        Some("red") => Color::Red,
        Some("yellow") => Color::Yellow,
        _ => Color::Indexed(108),
    };
    let mut context = format!("ctx {ratio}");
    let mut cache = status_line::cache_hit_percent(&app.endpoint_usage).map(|pct| format!("cache {pct:.1}%"));
    let metrics_width = |ctx: &str, cache: Option<&str>| {
        ctx.width() + cache.map_or(0, |s| FOOTER_SEP_COLS + s.width())
    };
    if metrics_width(&context, cache.as_deref()) > width {
        // Drop the context label if that fits both measurements.
        if metrics_width(&ratio, cache.as_deref()) <= width || context.width() > width {
            context = ratio;
        }
        if metrics_width(&context, cache.as_deref()) > width {
            cache = None;
        }
    }
    let available = width.saturating_sub(metrics_width(&context, cache.as_deref()));
    // Reserve a useful profile label only once the numeric metrics and a
    // recognizable part of the main model can fit. Bound a long profile so
    // it cannot crowd out the other fields on an otherwise roomy terminal.
    let profile = format!("profile: {}", agents_strip::sanitize(&app.active_profile));
    let profile_room = available.saturating_sub(2 * FOOTER_SEP_COLS + 6).min(28);
    let profile = (profile_room >= 11).then(|| fit_width(&profile, profile_room));
    let mut model_room = available.saturating_sub(FOOTER_SEP_COLS
        + profile.as_deref().map_or(0, |p| FOOTER_SEP_COLS + p.width()));
    let mut operational = Vec::new();
    if !app.orchestrator {
        operational.push(Span::styled("⎈ solo", Style::new().fg(Color::Yellow)));
    }
    if app.status == Status::Streaming {
        operational.push(Span::styled("streaming", Style::new().fg(Color::Yellow)));
    }
    for seg in goal_loop_segments(app, std::time::Instant::now()) {
        operational.push(Span::styled(seg, Style::new().fg(Color::Magenta)));
    }
    // Don't let a long model identifier consume the room for live status.
    for field in &operational {
        let needed = FOOTER_SEP_COLS + field.width();
        if model_room >= 6 + needed {
            model_room -= needed;
        }
    }
    let mut line = Line::default();
    if model_room >= 6 {
        let id = crate::worker_routing::model_label(&app.account_id, &app.model);
        push_footer_field(&mut line, width, Span::styled(
            fit_width(&agents_strip::sanitize(&id), model_room),
            Style::new().fg(Color::LightBlue).add_modifier(Modifier::BOLD),
        ));
    }
    push_footer_field(&mut line, width, Span::styled(fit_width(&context, width), Style::new().fg(ctx_color)));
    let bar_position = line.spans.len();
    if let Some(cache) = cache {
        push_footer_field(&mut line, width, Span::styled(cache, Style::new().fg(Color::LightCyan)));
    }
    if let Some(profile) = profile {
        push_footer_field(&mut line, width, Span::styled(profile, Style::new().fg(Color::Cyan)));
    }
    for field in operational {
        push_footer_field(&mut line, width, field);
    }
    if let Some(effort) = footer_effort(app) {
        push_footer_field(&mut line, width, Span::styled(effort, Style::new().fg(Color::Gray)));
    }
    if let Some(vendor) = app.footer_vendor.as_deref().filter(|v| v.id() != "fallback") {
        push_footer_field(&mut line, width, Span::styled(vendor.id().to_string(), STATUS_DIM));
    }
    push_footer_field(&mut line, width, Span::styled(status_line::token_counts(&app.endpoint_usage), STATUS_DIM));
    if let Some(pct) = pct.filter(|_| width >= line.width() + 1 + status_line::CONTEXT_BAR_CELLS) {
        let (filled, empty) = status_line::context_bar_parts(pct, status_line::CONTEXT_BAR_CELLS);
        line.spans.splice(bar_position..bar_position, [
            Span::raw(" "),
            Span::styled(filled, Style::new().fg(ctx_color)),
            Span::styled(empty, STATUS_DIM),
        ]);
    }
    line
}

/// Render the full tool output as an extension of the last tool card —
/// same green (or red) bg, with the whole content this time (not the
/// 6-line preview). Matches PI's behavior: the expanded output lives
/// INSIDE the colored zone (see tool-execution.ts:265).
fn render_tool_expansion(term: &mut Term, content: &str, is_error: bool) -> Result<()> {
    let (bar_bg, hint_fg) = if is_error {
        (Color::Indexed(131), Color::Indexed(250))
    } else {
        (Color::Indexed(65), Color::Indexed(250))
    };
    let bar_style = Style::default().bg(bar_bg).fg(Color::Indexed(230));
    let hint_style = Style::default()
        .bg(bar_bg)
        .fg(hint_fg)
        .add_modifier(Modifier::ITALIC);

    // Header: `── expanded (N lines) ──` inside the colored zone.
    let n = content.lines().count();
    insert_line_bg(
        term,
        Line::from(vec![Span::styled(
            format!("  ── expanded output ({n} lines) ──"),
            hint_style,
        )]),
        Some(bar_style),
    )?;
    // Every content line rendered as `  <line>` on the same bg.
    // Expand tabs so the bg doesn't tear open on tab-indented output.
    for line in content.lines() {
        insert_line_bg(
            term,
            Line::from(vec![
                Span::styled("  ", bar_style),
                Span::styled(expand_tabs(line), bar_style),
            ]),
            Some(bar_style),
        )?;
    }
    // Trailing padding row + blank outside for breathing room.
    insert_line_bg(
        term,
        Line::from(vec![Span::styled("", bar_style)]),
        Some(bar_style),
    )?;
    insert_line(term, Line::from(""))?;
    Ok(())
}

/// Expanded skill card: header + full SKILL.md body rendered through
/// the markdown pipeline, styled with the same subtle bg as the
/// collapsed row. If the user passed args after `/skill:name`, they
/// appear as an italic footer. PI equivalent: expanded
/// `SkillInvocationMessageComponent`.
fn render_skill_expansion(term: &mut Term, s: &CollapsedSkill) -> Result<()> {
    let bg = Style::default()
        .bg(Color::Indexed(236))
        .fg(Color::Indexed(255));
    let dim = Style::default()
        .bg(Color::Indexed(236))
        .fg(Color::Indexed(250));
    insert_line_bg(
        term,
        Line::from(vec![Span::styled(
            format!("  ── skill: {} ({}) ──", s.name, s.base_dir),
            dim.add_modifier(Modifier::ITALIC),
        )]),
        Some(bg),
    )?;
    // Render body through the shared markdown parser so headings /
    // code / emphasis look consistent with assistant replies. Expand
    // tabs BEFORE parsing so both the markdown parser and the bg
    // paint agree on column widths.
    let mut md = crate::render::markdown::MdState::default();
    for raw_line in s.body.lines() {
        let expanded = expand_tabs(raw_line);
        let spans = crate::render::markdown::render_line(&expanded, &mut md);
        let mut owned: Vec<Span<'static>> = vec![Span::styled("  ", bg)];
        for sp in spans {
            owned.push(Span::styled(sp.content.into_owned(), bg.patch(sp.style)));
        }
        insert_line_bg(term, Line::from(owned), Some(bg))?;
    }
    if let Some(u) = &s.user_message {
        insert_line_bg(term, Line::from(vec![Span::styled("", bg)]), Some(bg))?;
        insert_line_bg(
            term,
            Line::from(vec![Span::styled(
                format!("  > {u}"),
                dim.add_modifier(Modifier::ITALIC),
            )]),
            Some(bg),
        )?;
    }
    insert_line_bg(term, Line::from(vec![Span::styled("", bg)]), Some(bg))?;
    insert_line(term, Line::from(""))?;
    Ok(())
}

/// Draw the 1-row activity strip between palette and input box.
/// - tool running → blue `$ cmd  Elapsed X.Xs` (matches PI's blue bar
///   in img/PI_work_status.jpg)
/// - streaming with no active tool → `⣷ thinking (X.Xs)` dim
/// - idle → blank row
fn draw_status_strip(buf: &mut Buffer, area: Rect, app: &App) {
    const BRAILLE: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let frame = ((std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
        / 120) as usize)
        % BRAILLE.len();

    // Tool running has priority.
    // Oldest in-flight call: with a parallel batch the strip can only
    // show one, and the one that has been running longest is the one
    // the elapsed clock actually belongs to. A background `agent`
    // dispatch returns at once and shows nothing of its own; a
    // foreground one only waits on workers and says so.
    let shown = app.pending_tool_calls.iter().find(|(_, b)| b.wait != BarWait::Quiet);
    if let (Some(started), Some((_, bar))) = (app.tool_started_at, shown) {
        let elapsed = started.elapsed().as_secs_f64();
        if let BarWait::Workers(who) = &bar.wait {
            let line = Line::from(vec![
                Span::styled(
                    format!("⏳ waiting for {who}"),
                    Style::default().fg(Color::Indexed(180)).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("  ({elapsed:.1}s)"),
                    Style::default().fg(Color::Indexed(245)).add_modifier(Modifier::ITALIC),
                ),
            ]);
            buf.set_line(area.x, area.y, &line, area.width);
            return;
        }
        let blue_bg = Color::Indexed(24); // muted navy — matches Morandi
        let bar_style = Style::default()
            .bg(blue_bg)
            .fg(Color::Indexed(230))
            .add_modifier(Modifier::BOLD);
        let dim_style = Style::default()
            .bg(blue_bg)
            .fg(Color::Indexed(250))
            .add_modifier(Modifier::ITALIC);
        // truncate command to fit
        let width_budget = (area.width as usize).saturating_sub(30);
        let body_short = if bar.body.chars().count() > width_budget {
            let taken: String = bar.body.chars().take(width_budget).collect();
            format!("{taken}…")
        } else {
            bar.body.clone()
        };
        let line = Line::from(vec![
            Span::styled(format!("{} ", BRAILLE[frame]), bar_style),
            Span::styled(bar.leading.clone(), bar_style),
            Span::styled(body_short, bar_style),
            Span::styled(format!("  Elapsed {:.1}s", elapsed), dim_style),
        ]);
        // Row-fill with the bar bg so the strip extends to the edge.
        let full = Style::default().bg(blue_bg);
        for x in area.x..area.x + area.width {
            if let Some(cell) = buf.cell_mut((x, area.y)) {
                cell.set_char(' ').set_style(full);
            }
        }
        buf.set_line(area.x, area.y, &line, area.width);
        return;
    }

    // Assistant thinking / waiting.
    if let Some(started) = app.turn_started_at {
        let elapsed = started.elapsed().as_secs_f64();
        let line = Line::from(vec![Span::styled(
            format!("{} thinking ({:.1}s)", BRAILLE[frame], elapsed),
            Style::default()
                .fg(Color::Indexed(108))
                .add_modifier(Modifier::ITALIC),
        )]);
        buf.set_line(area.x, area.y, &line, area.width);
    }
    // else: leave blank
}

/// Split a string at the given byte position, returning (pre, post).
fn split_at_col(s: &str, col: usize) -> (&str, &str) {
    let clamped = col.min(s.len());
    s.split_at(clamped)
}

fn draw_profile_delete(buf: &mut Buffer, area: Rect, confirm: &ProfileDeleteConfirm) {
    let rows = Layout::vertical([Constraint::Length(2), Constraint::Min(2)]).split(area);
    let title = format!("  Delete `{}`?", confirm.name);
    Paragraph::new(vec![
        Line::styled(title, Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
        Line::raw("  Profile files are removed. Shared accounts are unaffected."),
    ]).render(rows[0], buf);
    draw_menu(buf, rows[1], &confirm.menu, "delete profile");
}

/// Same as draw_palette but for MenuState<String> (model picker etc).
/// A minimal re-implementation — TODO: unify via a trait once we have
/// a third menu type.
fn draw_menu<T: Clone>(buf: &mut Buffer, area: Rect, m: &MenuState<T>, label: &str) {
    let vis = m.visible();
    let sel = m.cursor();
    let dim = Style::default()
        .fg(Color::DarkGray)
        .add_modifier(Modifier::ITALIC);

    // Free-text menus own their filter, so echo it — otherwise the user
    // is typing blind (the input box isn't receiving these keystrokes).
    let mut lines: Vec<Line> = Vec::new();
    let typed = m.owns_filter().then(|| m.filter()).unwrap_or("");
    if !typed.is_empty() {
        lines.push(Line::from(vec![
            Span::styled(format!("  {label}: "), dim),
            Span::styled(
                typed.to_string(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    }

    if vis.is_empty() {
        // On a free-text menu "no match" is not a dead end: Enter takes
        // the typed id verbatim. Say so, or the user assumes they're stuck.
        lines.push(if m.is_free_text() && !typed.is_empty() {
            Line::from(vec![
                Span::styled("  (no match)  ", dim),
                Span::styled(
                    format!("⏎ use \"{typed}\""),
                    Style::default().fg(Color::Indexed(108)),
                ),
            ])
        } else {
            Line::from(vec![Span::styled(format!("  (no {label} matches)"), dim)])
        });
        Paragraph::new(lines).render(area, buf);
        return;
    }
    let max_rows = (area.height as usize).saturating_sub(lines.len()).max(1);
    let start = if vis.len() <= max_rows {
        0
    } else if sel < max_rows / 2 {
        0
    } else if sel >= vis.len() - (max_rows - max_rows / 2) {
        vis.len().saturating_sub(max_rows)
    } else {
        sel - max_rows / 2
    };
    let end = (start + max_rows).min(vis.len());
    let total_w = area.width as usize;
    let arrow_w = 2; // "→ " or "  " — both 2 display cols
    let gap_w = 2; // gap between label and right-aligned description
    for (i, item) in vis[start..end].iter().enumerate() {
        let absolute = start + i;
        let is_sel = absolute == sel;
        let arrow = if is_sel { "→ " } else { "  " };
        let label_style = if is_sel {
            Style::default()
                .fg(Color::Indexed(108))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let desc_style = Style::default().fg(Color::DarkGray);

        // Right-align description to the row's right edge; truncate
        // the label with an ellipsis when the two would collide.
        // Without this, long labels (e.g. a full user-message preview)
        // push the description off past the right edge and the column
        // stops aligning between rows.
        // Display columns, not chars: a CJK label counted per char would
        // push the right-aligned description past the row's edge.
        let desc_w = agents_strip::display_width(&item.description);
        let content_w = total_w.saturating_sub(arrow_w + gap_w);
        // Model metrics sit next to the name. Leave the name usable when
        // the metrics cannot all fit; clip the description at the edge.
        let inline = label == "model";
        let label_max = if inline { content_w.saturating_sub(content_w / 2) }
            else { content_w.saturating_sub(desc_w) };
        let label_w = agents_strip::display_width(&item.label);
        let label_str = if label_w > label_max {
            let mut s =
                agents_strip::truncate_to_width(&item.label, label_max.saturating_sub(1));
            s.push('…');
            s
        } else {
            item.label.clone()
        };
        let pad = if inline { 0 } else { label_max.saturating_sub(agents_strip::display_width(&label_str)) };
        let label_padded = format!("{}{}", label_str, " ".repeat(pad));

        lines.push(Line::from(vec![
            Span::styled(arrow, label_style),
            Span::styled(label_padded, label_style),
            Span::styled(" ".repeat(gap_w), desc_style),
            Span::styled(item.description.clone(), desc_style),
        ]));
    }
    if end < vis.len() {
        let count = vis.len() - end;
        if let Some(last) = lines.last_mut() {
            last.spans.push(Span::styled(
                format!("   (+{count} more)"),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            ));
        }
    }
    Paragraph::new(lines).render(area, buf);
}

/// Render the slash-command palette in the given rect. Selected item
/// gets green `→` + bold label; others get grey.
fn draw_palette(buf: &mut Buffer, area: Rect, m: &MenuState<SlashCmd>) {
    let vis = m.visible();
    let sel = m.cursor();
    if vis.is_empty() {
        let msg = Line::from(vec![Span::styled(
            "  (no matches)",
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        )]);
        Paragraph::new(msg).render(area, buf);
        return;
    }
    let max_rows = area.height as usize;
    // Center the window around the cursor if items overflow.
    let start = if vis.len() <= max_rows {
        0
    } else if sel < max_rows / 2 {
        0
    } else if sel >= vis.len() - (max_rows - max_rows / 2) {
        vis.len().saturating_sub(max_rows)
    } else {
        sel - max_rows / 2
    };
    let end = (start + max_rows).min(vis.len());
    // Dynamic label pad: line up descriptions past the widest visible
    // label (with a 2-space gutter). Prevents descriptions from
    // crashing into long `/skill:<name>` labels when the palette
    // mixes built-in commands with skills.
    let label_w = vis
        .iter()
        .map(|it| it.label.chars().count())
        .max()
        .unwrap_or(0)
        .max(10); // baseline for the short built-ins
    let pad = label_w + 2;
    let mut lines: Vec<Line> = Vec::new();
    for (i, item) in vis[start..end].iter().enumerate() {
        let absolute = start + i;
        let is_sel = absolute == sel;
        let arrow = if is_sel { "→ " } else { "  " };
        let label_style = if is_sel {
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let desc_style = Style::default().fg(Color::DarkGray);
        lines.push(Line::from(vec![
            Span::styled(arrow, label_style),
            Span::styled(format!("{:<pad$}", item.label, pad = pad), label_style),
            Span::styled(item.description.clone(), desc_style),
        ]));
    }
    // Overflow indicator on last row if more items exist below.
    if end < vis.len() {
        let count = vis.len() - end;
        if let Some(last) = lines.last_mut() {
            last.spans.push(Span::styled(
                format!("   (+{count} more)"),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            ));
        }
    }
    Paragraph::new(lines).render(area, buf);
}

// ─────────────────────────────────────────────────────────────────────
// Tests (unit tests for the pure key mapping)
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::hook::HookConfig;
    use std::collections::VecDeque;

    /// `plugin_send`'s state is process-wide, so the drain-order tests
    /// must not interleave with each other.
    fn send_guard() -> std::sync::MutexGuard<'static, ()> {
        static L: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let g = L.lock().unwrap_or_else(|e| e.into_inner());
        crate::plugin_send::install(crate::plugin_send::Sink { steer_tx: None });
        while crate::plugin_send::take_pending().is_some() {}
        let _ = crate::plugin_send::take_echoes();
        // Clear rule 2's origin as well: the sibling test below leaves
        // a turn attributed to `p`, and inheriting it would refuse the
        // very send this test is set up to make.
        crate::plugin_send::mark_turn_origin(None);
        crate::plugin_send::reset_turn();
        g
    }

    /// **The human outranks the plugin.** All three sources are loaded
    /// at once and drained to exhaustion, so the assertion is about
    /// ORDER and not merely about each source being reachable — a
    /// version that reads the plugin first still returns all three
    /// strings and would pass a weaker test.
    ///
    /// A human's queued line is something the user typed and watched
    /// land; a plugin's is something software decided to spend their
    /// money on.
    #[test]
    fn the_plugin_overflow_is_drained_last_of_the_three_sources() {
        let _g = send_guard();
        crate::plugin_send::send("p", "from the plugin").expect("queued, no live channel");

        let mut slot: VecDeque<String> = VecDeque::new();
        slot.push_back("from the human".to_string());
        let mut agent_reports: VecDeque<String> = VecDeque::new();

        assert_eq!(
            pick_follow_up(Some("from the agent".into()), &mut slot, &mut agent_reports).as_deref(),
            Some("from the agent"),
            "1st: a FollowUp handled inside the turn, or a demoted steer"
        );
        assert_eq!(
            pick_follow_up(None, &mut slot, &mut agent_reports).as_deref(),
            Some("from the human"),
            "2nd: the human's queued line must beat the plugin's message"
        );
        assert_eq!(
            pick_follow_up(None, &mut slot, &mut agent_reports).as_deref(),
            Some("from the plugin"),
            "3rd, and only once the human has been served"
        );
        assert_eq!(pick_follow_up(None, &mut slot, &mut agent_reports), None, "and then nothing");
    }

    /// **A structural test, and a test of last resort.** The reversion
    /// it exists for — deleting the per-turn `plugin_send::install` from
    /// `KeyAction::StartTurn` and relying on the one at startup — came
    /// back GREEN against every behavioural test in this crate, because
    /// the call site sits inside `handle_action`, which needs a live
    /// `Term`, an agent slot and a spawned turn task to reach.
    ///
    /// The consequence of that deletion is not small: the steer sender
    /// is created FRESH for every turn, so a sink kept from the first
    /// turn holds one whose receiver died with it, and every plugin
    /// message from the second turn onward would silently queue as a
    /// follow-up instead of steering the running turn.
    /// `plugin_send::installing_a_fresh_sink_replaces_the_previous_turns_sender`
    /// pins `install`'s REPLACE semantics; nothing pinned that anyone
    /// calls it.
    ///
    /// So this reads the source. It is brittle by construction — a
    /// rename breaks it — and that is the accepted cost: a brittle test
    /// that fails loudly on the right change beats a silent capability
    /// that degrades after the first turn. If you are here because a
    /// rename broke it, update the needle; if you are here because you
    /// moved the call, move the needle with it and make sure the new
    /// home still runs once per turn.
    #[test]
    fn the_send_sink_is_republished_on_every_turn_not_once_at_startup() {
        let src = include_str!("tui.rs");
        let arm = src
            .split_once("KeyAction::StartTurn(msg) => {")
            .expect("the turn-start arm must exist")
            .1
            .split_once("KeyAction::SteerTurn(")
            .expect("…and end where the next arm begins")
            .0;
        assert!(
            arm.contains("plugin_send::install"),
            "KeyAction::StartTurn must REPUBLISH the send sink with this \
             turn's steer sender. Installing only at startup leaves a \
             sender whose receiver died with the first turn, and every \
             later plugin message queues instead of steering — silently, \
             and only from the second turn on."
        );
        assert!(
            arm.contains("plugin_send::reset_turn"),
            "…and it must promote the staged turn origin at the SAME \
             boundary as `notify::reset_turn`. A second boundary drifts, \
             and the drift is a hole in §2.4's rule 2."
        );
    }

    /// The drain is also the only place that learns WHOSE turn is about
    /// to start, which is what makes §2.4's rule 2 true for a turn a
    /// plugin STARTED as opposed to one it steered. `StartTurn`'s
    /// `plugin_send::reset_turn()` promotes it a moment later; this
    /// test stands in for that call.
    #[test]
    fn draining_the_overflow_stages_the_turn_origin() {
        let _g = send_guard();
        crate::plugin_send::send("p", "x").expect("queued");
        let mut slot: VecDeque<String> = VecDeque::new();
        let mut agent_reports: VecDeque<String> = VecDeque::new();
        assert_eq!(pick_follow_up(None, &mut slot, &mut agent_reports).as_deref(), Some("x"));
        crate::plugin_send::reset_turn();
        let err = crate::plugin_send::send("p", "again")
            .expect_err("the turn that just started is this plugin's own");
        assert_eq!(
            err, "this plugin cannot send during a turn its own message started",
            "{err}"
        );
    }

    fn reg_cfg() -> crate::config::AgentConfig {
        crate::config::AgentConfig {
            max_live: 8,
            max_concurrency: 4,
            ..crate::config::AgentConfig::default()
        }
    }

    /// Two reports that finish together must arrive as ONE follow-up
    /// (D-06), because `AgentRegistry::take_reports` already batches
    /// everything waiting into one string (04-01) and `pick_follow_up`
    /// must not call it twice for the same drain.
    #[test]
    fn pending_follow_ups_batches_concurrent_reports() {
        let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
        reg.push_report("a1", crate::agent_registry::AgentState::Completed, "r1");
        reg.push_report("a2", crate::agent_registry::AgentState::Completed, "r2");

        let mut slot: VecDeque<String> = VecDeque::new();
        let mut agent_reports: VecDeque<String> = VecDeque::new();
        let text = pick_follow_up_with_registry(None, &mut slot, &mut agent_reports, Some(&reg))
            .expect("one batched follow-up");
        assert!(text.contains("[agent a1 finished"), "{text}");
        assert!(text.contains("[agent a2 finished"), "{text}");
        assert_eq!(
            pick_follow_up_with_registry(None, &mut slot, &mut agent_reports, Some(&reg)),
            None,
            "drained — a second pick must not resurface the same reports"
        );
    }

    /// Idle: a pending report makes the follow-up picker return it, the
    /// same path a queued human line takes.
    #[test]
    fn idle_pick_surfaces_a_pending_agent_report() {
        let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
        reg.push_report("a1", crate::agent_registry::AgentState::Completed, "done");
        let mut slot: VecDeque<String> = VecDeque::new();
        let mut agent_reports: VecDeque<String> = VecDeque::new();
        let text = pick_follow_up_with_registry(None, &mut slot, &mut agent_reports, Some(&reg))
            .expect("the idle picker finds it");
        assert!(text.contains("[agent a1 finished"), "{text}");
    }

    /// Streaming: the report is sent as `SteerMessage::FollowUp` on
    /// `steer_tx`.
    #[test]
    fn streaming_send_delivers_report_as_follow_up_steer_message() {
        let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
        reg.push_report("a1", crate::agent_registry::AgentState::Completed, "done");
        let (tx, mut rx) = mpsc::channel(8);
        let mut agent_reports: VecDeque<String> = VecDeque::new();
        send_agent_reports_to_turn_with_registry(Some(&tx), &mut agent_reports, Some(&reg));
        match rx.try_recv().expect("a message was sent") {
            SteerMessage::FollowUp { text } => assert!(text.contains("[agent a1 finished")),
            other => panic!("expected FollowUp, got {other:?}"),
        }
        assert!(agent_reports.is_empty(), "delivered, not kept for later");
    }

    /// If the send fails (turn ended, receiver dropped) the text stays
    /// in the outbox slot and is picked up when idle — never lost,
    /// never duplicated.
    #[test]
    fn streaming_send_failure_keeps_the_report_for_the_next_idle_pick() {
        let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
        reg.push_report("a1", crate::agent_registry::AgentState::Completed, "done");
        let (tx, rx) = mpsc::channel(8);
        drop(rx); // receiver gone: the turn already ended
        let mut agent_reports: VecDeque<String> = VecDeque::new();
        send_agent_reports_to_turn_with_registry(Some(&tx), &mut agent_reports, Some(&reg));
        assert_eq!(agent_reports.len(), 1, "kept, not dropped");

        let mut slot: VecDeque<String> = VecDeque::new();
        let text = pick_follow_up_with_registry(None, &mut slot, &mut agent_reports, Some(&reg))
            .expect("the next idle pick finds it");
        assert!(text.contains("[agent a1 finished"), "{text}");
        assert_eq!(
            pick_follow_up_with_registry(None, &mut slot, &mut agent_reports, Some(&reg)),
            None,
            "never duplicated"
        );
    }

    /// Human `follow_up_slot` / `Agent::pending_follow_ups` keep their
    /// existing priority over agent reports.
    #[test]
    fn human_follow_up_outranks_a_pending_agent_report() {
        let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
        reg.push_report("a1", crate::agent_registry::AgentState::Completed, "done");
        let mut slot: VecDeque<String> = VecDeque::new();
        slot.push_back("from the human".to_string());
        let mut agent_reports: VecDeque<String> = VecDeque::new();

        assert_eq!(
            pick_follow_up_with_registry(
                Some("from the agent field".into()),
                &mut slot,
                &mut agent_reports,
                Some(&reg)
            )
            .as_deref(),
            Some("from the agent field"),
            "1st: Agent::pending_follow_ups"
        );
        assert_eq!(
            pick_follow_up_with_registry(None, &mut slot, &mut agent_reports, Some(&reg)).as_deref(),
            Some("from the human"),
            "2nd: follow_up_slot beats the background-agent report"
        );
        let text = pick_follow_up_with_registry(None, &mut slot, &mut agent_reports, Some(&reg))
            .expect("3rd: the background report, once humans are served");
        assert!(text.contains("[agent a1 finished"), "{text}");
    }


    /// One flattened string per rendered `Line`, for assertions that
    /// don't care about per-span styling.
    fn line_texts(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    /// A `/reload` typed mid-turn must not be blamed on the config.
    ///
    /// The agent is moved out of its slot for the duration of a turn, so
    /// the reload does nothing; the `None` report then fell through to
    /// the config-parse arm and asserted a parse failure that had not
    /// happened. Verified against the real binary before and after:
    /// with one identical config, an idle `/reload` reported
    /// "1 extension(s) reloaded" while a mid-turn one reported
    /// "config.toml did not parse".
    #[test]
    fn a_midturn_reload_says_a_turn_is_in_flight_not_that_the_config_is_broken() {
        let busy = reload_extensions_clause(None, true);
        assert!(
            busy.contains("turn is in flight"),
            "must name the real reason: {busy:?}"
        );
        assert!(
            !busy.contains("did not parse"),
            "a busy agent is not a broken config: {busy:?}"
        );
    }

    /// The other `None` case must keep its own, different message —
    /// otherwise the fix above just relabels a real parse failure.
    #[test]
    fn an_unparseable_config_still_says_so() {
        let broken = reload_extensions_clause(None, false);
        assert!(
            broken.contains("did not parse"),
            "a genuine parse failure must still say so: {broken:?}"
        );
        assert!(!broken.contains("turn is in flight"), "{broken:?}");
    }

    /// And a report that exists always wins over both.
    #[test]
    fn a_present_report_is_used_verbatim_even_when_busy() {
        let r = crate::agent::build::ExtensionReloadReport {
            supported: true,
            replaced: vec!["p".into()],
            tools: 2,
            ..Default::default()
        };
        let line = reload_extensions_clause(Some(&r), true);
        assert_eq!(line, r.line());
    }

    #[test]
    fn subscriptions_section_is_empty_when_nothing_subscribed() {
        assert!(subscriptions_section(&[]).is_empty());
    }

    #[test]
    fn subscriptions_section_lists_header_and_one_line_per_plugin() {
        let subs = vec![
            ("watcher".to_string(), vec!["turn_end".to_string(), "turn_start".to_string()]),
            ("logger".to_string(), vec!["input".to_string()]),
        ];
        let lines = subscriptions_section(&subs);
        let texts = line_texts(&lines);
        assert_eq!(texts.len(), 3, "header + one line per plugin");
        assert!(texts[0].contains("Watching events"));
        assert!(texts[0].contains("2"), "header should count the plugins");
        assert!(texts[1].contains("watcher"));
        assert!(texts[1].contains("turn_end, turn_start"));
        assert!(texts[2].contains("logger"));
        assert!(texts[2].contains("input"));
    }

    /// A plugin name at or past the pad width must still be separated
    /// from the value beside it.
    ///
    /// `format!("  {plugin:<20}")` pads only up to 20 columns, so a
    /// longer name consumed the whole field and the next span began
    /// immediately — real output read
    /// `nanopi-events-plugin.componentinput, turn_start`. Both example
    /// plugins ship names past that width, so this was the normal case,
    /// not an edge one. The tests above use "watcher" and "logger",
    /// which fit, which is why they never saw it.
    #[test]
    fn a_long_plugin_name_stays_separated_from_its_event_list() {
        let long = "nanopi-events-plugin.component".to_string();
        assert!(long.len() > 20, "fixture must exceed the pad width");
        let subs = vec![(long.clone(), vec!["input".to_string()])];
        let texts = line_texts(&subscriptions_section(&subs));
        assert!(
            !texts[1].contains(&format!("{long}input")),
            "name ran into the event list: {:?}",
            texts[1]
        );
        assert!(
            texts[1].contains(&format!("{long} ")),
            "expected whitespace after the name: {:?}",
            texts[1]
        );
    }

    /// Same defect, the `Plugin grants` section. Observed as
    /// `nanopi-events-plugin.componentno grants`.
    #[test]
    fn a_long_plugin_name_stays_separated_from_its_grant_summary() {
        let long = "nanopi-events-plugin.component";
        let grants = vec![crate::plugin_grants::PluginGrants {
            plugin_name: long.to_string(),
            path: "/tmp/events.wasm".into(),
            grants: vec![],
        }];
        let texts = line_texts(&grants_section(&grants));
        assert!(
            !texts[1].contains(&format!("{long}no grants")),
            "name ran into the summary: {:?}",
            texts[1]
        );
    }

    #[test]
    fn grants_section_is_empty_when_no_plugin_loaded() {
        // The non-`wasm` build takes this path on every `/tools`, so a
        // heading here would be a permanent lie in the default binary.
        assert!(grants_section(&[]).is_empty());
    }

    #[test]
    fn grants_section_gives_a_powerless_plugin_a_row_saying_so() {
        let grants = vec![
            crate::plugin_grants::PluginGrants {
                plugin_name: "indexer".into(),
                path: "/tmp/indexer.wasm".into(),
                grants: vec!["allow_tools(find, read)".into()],
            },
            crate::plugin_grants::PluginGrants {
                plugin_name: "formatter".into(),
                path: "/tmp/formatter.wasm".into(),
                grants: Vec::new(),
            },
        ];
        let texts = line_texts(&grants_section(&grants));
        assert_eq!(texts.len(), 3, "header + one row per plugin: {texts:?}");
        assert!(texts[0].contains("Plugin grants"), "{texts:?}");
        assert!(texts[0].contains('2'), "header counts the plugins: {texts:?}");
        assert!(texts[1].contains("indexer"), "{texts:?}");
        assert!(texts[1].contains("allow_tools(find, read)"), "{texts:?}");
        assert!(texts[2].contains("formatter"), "{texts:?}");
        assert!(
            texts[2].contains("no grants"),
            "an ungranted plugin must still get a row, and it must SAY \
             it holds nothing — otherwise `installed, powerless` and \
             `not installed` read the same: {texts:?}"
        );
    }

    #[test]
    fn agent_reports_are_collapsed_and_other_messages_are_not() {
        let mut report = String::from("[agent a6 finished: done] ---\nid: a6\nstate: done\nturns: 2\ntokens: 0\n---\n\n# Report\n\n## Summary\n\n");
        for i in 0..30 {
            report.push_str(&format!("- point {i}\n"));
        }
        let p = report_preview(&report, 80, "Ctrl+G");
        assert_eq!(p.lines().next(), Some("✓ [agent a6 done]"));
        assert!(p.lines().count() <= 5, "{p}");
        assert!(p.contains("point 0") && !p.contains("point 29"), "{p}");
        assert!(p.contains("Ctrl+G shows the full report"), "{p}");
        assert!(!is_agent_report("[agent a1 is still working]"));
        let limited = "[agent a1 finished: limit_reached] ---\nid: a1\nstate: limit_reached\nturns: 50\nlimit: max_turns\n---\n\n# Report\n\n## Summary\n\nscanned 3 of 9 days\n";
        let p = report_preview(limited, 120, "Ctrl+G");
        assert_eq!(
            p.lines().next(),
            Some("⏱ [agent a1 stopped: hit the turn limit · /agents continue a1 · or raise [agent] max_turns]"),
            "{p}"
        );
        let marked = "[agent a2 finished: done] [plan 4]\n[progress 1/4]\nreal summary line\n";
        let p = report_preview(marked, 80, "Ctrl+G");
        assert!(!p.contains("[plan") && !p.contains("[progress") && p.contains("real summary line"), "{p}");
    }

    #[test]
    fn image_command_resolves_paths_and_refuses_what_it_cannot_show() {
        assert!(matches!(dispatch_slash(SlashCmd::Image, "a.png".into()), KeyAction::ShowImage(ref a) if a == "a.png"));
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path();
        assert_eq!(image_path("shot.png", cwd).unwrap(), cwd.join("shot.png"));
        let absolute = cwd.join("my shot.png");
        assert_eq!(image_path(&format!("  '{}'  ", absolute.display()), cwd).unwrap(), absolute);
        assert_eq!(image_path("\"a b.gif\"", cwd).unwrap(), cwd.join("a b.gif"));
        assert!(image_path("   ", cwd).is_none(), "empty argument shows usage");

        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("ok.png");
        std::fs::write(&png, inline_image::LOGO_PNG).unwrap();
        assert_eq!(load_display_image(&png).unwrap(), (inline_image::LOGO_PNG.to_vec(), "image/png"));
        let webp = dir.path().join("x.webp");
        std::fs::write(&webp, b"RIFF\0\0\0\0WEBPVP8 ").unwrap();
        assert!(load_display_image(&webp).unwrap_err().contains("only PNG, JPEG and GIF"));
        let txt = dir.path().join("notes.txt");
        std::fs::write(&txt, "hello").unwrap();
        assert!(load_display_image(&txt).unwrap_err().contains("not a PNG, JPEG or GIF"));
        assert!(load_display_image(&dir.path().join("missing.png")).unwrap_err().starts_with("cannot open"));
        assert!(load_display_image(dir.path()).unwrap_err().contains("is not a file"));
        let big = dir.path().join("big.png");
        std::fs::File::create(&big).unwrap().set_len(inline_image::MAX_FILE_BYTES + 1).unwrap();
        assert!(load_display_image(&big).unwrap_err().contains("images up to"));
    }

    fn line_text(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// Every kind of change Dream logs becomes an aligned row with its
    /// icon; the finish block leads with time and counts and ends with
    /// where to look; status labels stay a column.
    #[test]
    fn dream_output_has_structure() {
        let cases = [
            ("created `fs-core-build` (troubleshooting): a verified fix", "+", "created", "fs-core-build", "troubleshooting · a verified fix"),
            ("merged new evidence into `fs-core-build`: same symptom again", "~", "merged", "fs-core-build", "same symptom again"),
            ("marked `old-entry` needs review: contradicted", "!", "review", "old-entry", "contradicted"),
            ("archived `old-entry`: superseded", "▫", "archived", "old-entry", "superseded"),
            ("forgot `stale` (recoverable 30 days): no value", "−", "forgot", "stale", "recoverable 30 days · no value"),
            ("pinned `recovery`: rare but vital", "↑", "pinned", "recovery", "rare but vital"),
            ("unpinned `recovery`: no longer needed", "↓", "unpinned", "recovery", "no longer needed"),
        ];
        for (line, icon, verb, id, detail) in cases {
            let (i, v, _, got_id, got_detail) = dream_change(line).unwrap_or_else(|| panic!("{line}"));
            assert_eq!((i, v, got_id.as_str(), got_detail.as_str()), (icon, verb, id, detail), "{line}");
        }
        assert!(dream_change("budget: model-call limit reached").is_none());

        let report = crate::memory::DreamReport {
            text: String::new(),
            model: "claude-opus-5-5".into(),
            range: "unprocessed notes".into(),
            elapsed: std::time::Duration::from_millis(14_200),
            notes_processed: 3,
            pending: 1,
            withheld: 0,
            changes: vec![
                "created `freeswitch-core-build` (troubleshooting): verified fix".into(),
                "created `rpi-cron` (troubleshooting): fix unverified".into(),
            ],
            summaries: vec!["Created two troubleshooting entries.".into()],
        };
        let lines: Vec<String> = dream_report_lines(&report, 120).iter().map(line_text).collect();
        assert_eq!(lines[0], "◆ Dream finished · 14.2s · 3 notes → 2 changes · claude-opus-5-5");
        assert!(lines[1].starts_with("  + created  freeswitch-core-build   troubleshooting · verified fix"), "{lines:#?}");
        assert!(lines[2].starts_with("  + created  rpi-cron                troubleshooting"), "ids align: {lines:#?}");
        assert_eq!(lines[3], "  “Created two troubleshooting entries.”");
        assert_eq!(lines[4], "  ↳ 1 pending · /dream log for details");

        let status = "Last run    2026-11-26 02:03:11 +08:00 · ok, 3 changes\n            unprocessed notes · 1 model call\nBacklog     1 unprocessed daily note";
        let lines = dream_text_lines(status, 120);
        assert_eq!(lines[0].spans[0].content, "Last run    ", "label column styled apart");
        assert_eq!(lines[1].spans[0].style.fg, Some(Color::DarkGray), "details under the label are dim");
        let log = "\n## Dream 2026-11-26 02:03:11 +08:00 · unprocessed notes · model m\n- created `a` (method): why\n- summary: did things";
        let lines: Vec<String> = dream_text_lines(log, 120).iter().map(line_text).collect();
        assert!(lines.iter().any(|l| l.starts_with("◆ Dream 2026-11-26")), "{lines:#?}");
        assert!(lines.iter().any(|l| l.starts_with("  + created  a")), "{lines:#?}");
        assert!(lines.iter().any(|l| l == "  “did things”"), "{lines:#?}");
    }

    #[test]
    fn parse_agents_merge_and_resolve() {
        assert!(matches!(parse_agents_args("merge a3"), Ok(AgentsCmd::Merge(q)) if q == "a3"));
        assert!(matches!(parse_agents_args("resolve fourier"), Ok(AgentsCmd::Resolve(q)) if q == "fourier"));
        assert!(parse_agents_args("merge").is_err());
        assert!(parse_agents_args("resolve a1 a2").is_err());
        assert!(AGENTS_USAGE.contains("/agents merge") && AGENTS_USAGE.contains("/agents resolve"));
    }

    #[test]
    fn agents_continue_parses_target_and_optional_message() {
        match parse_agents_args("continue a1") {
            Ok(AgentsCmd::Continue { query, message }) => assert_eq!((query.as_str(), message), ("a1", None)),
            other => panic!("{other:?}"),
        }
        match parse_agents_args("continue fourier scan the remaining six days") {
            Ok(AgentsCmd::Continue { query, message }) => {
                assert_eq!(query, "fourier");
                assert_eq!(message.as_deref(), Some("scan the remaining six days"));
            }
            other => panic!("{other:?}"),
        }
        assert!(parse_agents_args("continue").is_err(), "needs an agent");
        assert!(matches!(
            dispatch_slash(SlashCmd::Agents, "continue a2".into()),
            KeyAction::ContinueAgent { ref query, message: None } if query == "a2"
        ));
    }

    /// Regression: a recalled `/command` opened the palette, which then
    /// took Up/Down, so history stopped there. Up keeps walking history,
    /// and Enter on a recalled command still runs it.
    #[test]
    fn history_walks_past_recalled_slash_commands() {
        let mut app = mkapp();
        for t in ["plain older prompt", "/agents", "plain newest prompt"] {
            app.input.insert_str(t);
            app.input.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        }
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        interpret_key(&mut app, up);
        interpret_key(&mut app, up);
        assert_eq!(app.input.as_string(), "/agents");
        assert!(app.palette.is_some(), "the recalled command shows its palette");
        interpret_key(&mut app, up);
        assert_eq!(app.input.as_string(), "plain older prompt", "Up went on through history");
        assert!(app.palette.is_none());
        interpret_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.input.as_string(), "/agents");
        let action = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, KeyAction::OpenAgentsPicker), "{action:?}");
    }

    /// Browsing history labels the input box with the position.
    #[test]
    fn input_box_shows_the_history_position_while_browsing() {
        let mut app = mkapp();
        let row0 = |app: &App| {
            let area = Rect::new(0, 0, 60, DOCK_HEIGHT);
            let mut buf = Buffer::empty(area);
            draw_dock(&mut buf, area, app);
            (0..area.height)
                .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .into_iter()
                .take_while(|r| !r.starts_with("> "))
                .last()
                .unwrap()
        };
        assert!(!row0(&app).contains("History"), "{}", row0(&app));
        for t in ["one", "two", "three"] {
            app.input.insert_str(t);
            app.input.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        }
        app.input.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        app.input.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        let top = row0(&app);
        assert!(top.starts_with("── History 2/3 ─"), "{top}");
    }

    #[test]
    fn scrollback_wraps_by_display_width() {
        let wrap = |text: &str, width| {
            let line = Line::raw(text);
            wrap_scrollback(&line, width, Style::default()).iter()
                .map(|row| row.iter().map(|(g, _)| g.content.as_ref()).collect::<String>())
                .collect::<Vec<_>>()
        };
        assert_eq!(wrap("你好世界吗", 5), ["你好", "世界", "吗"]);
        assert_eq!(wrap("e\u{301}好!", 3), ["e\u{301}好", "!"]);
        assert_eq!(wrap("hello world foo", 11), ["hello world", "foo"]);
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("    indented", 80), ["    indented"]);
    }

    #[test]
    fn scrollback_wrap_keeps_every_character_across_styles() {
        // A ZWJ emoji split over three differently styled spans, a combining
        // mark in its own span, CJK and runs of spaces. Only the single
        // space at each break point may be dropped (our wrap-point rule);
        // every other character survives at every width.
        let line = Line::from(vec![
            Span::styled("e", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw("\u{301} 👩"),
            Span::styled("\u{200d}", Style::default().fg(Color::Red)),
            Span::raw("💻    中文  const value = \"a  b\";  END"),
        ]);
        let source = line.to_string();
        let strip = |s: &str| s.chars().filter(|c| *c != ' ').collect::<String>();
        for width in 2..=80 {
            let rows = wrap_scrollback(&line, width, Style::default());
            let texts: Vec<String> =
                rows.iter().map(|row| row.iter().map(|(g, _)| g.content.as_ref()).collect()).collect();
            let restored = texts.concat();
            assert_eq!(strip(&restored), strip(&source), "content changed at width {width}");
            let lost = source.matches(' ').count() - restored.matches(' ').count();
            assert!(lost < rows.len(), "more than one space per break dropped at width {width}");
            assert!(rows.iter().all(|row| row.iter().map(|(_, w)| w).sum::<usize>() <= width));
            assert!(rows.iter().flatten().any(|(g, w)| g.content == "👩\u{200d}💻" && *w == 2));
            assert!(rows.iter().flatten().any(|(g, _)| g.content == "e\u{301}"));
        }
    }

    #[test]
    fn scrollback_wrap_honors_newlines_tabs_and_line_styles() {
        let style = Style::default().fg(Color::Green);
        let line = Line::from(vec![Span::raw(""), Span::raw("first\n\tlast")]).style(style);
        let rows = wrap_scrollback(&line, 5, Style::default());
        let text: Vec<String> =
            rows.iter().map(|row| row.iter().map(|(g, _)| g.content.as_ref()).collect()).collect();
        assert_eq!(text, ["first", "    l", "ast"]);
        assert!(rows.iter().flatten().all(|(g, _)| g.style.fg == style.fg));
    }

    #[test]
    fn scrollback_wrap_keeps_zero_width_and_drops_other_controls() {
        let line = Line::raw("a\u{200b}b\u{7}c\u{1b}[31m");
        let rows = wrap_scrollback(&line, 80, Style::default());
        let text: String = rows.iter().flatten().map(|(g, _)| g.content.as_ref()).collect();
        assert_eq!(text, "a\u{200b}bc[31m");
        // A leading combining mark gets a visible base instead of vanishing.
        let rows = wrap_scrollback(&Line::raw("\u{301}x"), 80, Style::default());
        let text: String = rows.iter().flatten().map(|(g, _)| g.content.as_ref()).collect();
        assert_eq!(text, "◌\u{301}x");
    }

    #[test]
    fn scrollback_wrap_preserves_wide_graphemes_on_a_one_column_terminal() {
        let line = Line::raw("a中b👩\u{200d}💻x");
        let rows = wrap_scrollback(&line, 1, Style::default());
        let displayed: String = rows.iter().flatten().map(|(g, _)| g.content.as_ref()).collect();
        assert_eq!(displayed, r"a\u{4e2d}b\u{1f469}\u{200d}\u{1f4bb}x");
        assert!(rows.iter().all(|row| row.iter().map(|(_, width)| width).sum::<usize>() <= 1));
    }

    #[test]
    fn input_scroll_window_fits_without_scroll() {
        // 3 lines, cursor on line 1, window of 5 → show all, no scroll.
        assert_eq!(input_scroll_window(1, 3, 5), (0, 3));
    }

    #[test]
    fn wrap_input_lines_splits_long_line() {
        let lines = vec!["abcdefghij".to_string()];
        // Width 4 → "abcd" / "efgh" / "ij" (3 display rows).
        let (rows, cur) = wrap_input_lines(&lines, 4, (0, 10));
        let texts: Vec<&str> = rows
            .iter()
            .map(|r| &lines[r.logical_row][r.start..r.end])
            .collect();
        assert_eq!(texts, vec!["abcd", "efgh", "ij"]);
        // Only the first segment carries the marker.
        assert!(rows[0].is_first && !rows[1].is_first && !rows[2].is_first);
        // Cursor at end-of-line lands on the last display row.
        assert_eq!(cur, 2);
    }

    #[test]
    fn wrap_input_lines_cursor_midline() {
        let lines = vec!["abcdefghij".to_string()];
        // Cursor at byte 5 (the 'f') sits in the second segment "efgh".
        let (_, cur) = wrap_input_lines(&lines, 4, (0, 5));
        assert_eq!(cur, 1);
    }

    #[test]
    fn wrap_input_lines_wide_chars_count_two() {
        // CJK chars are width 2, so width 4 fits two per row.
        let lines = vec!["你好世界".to_string()];
        let (rows, _) = wrap_input_lines(&lines, 4, (0, 0));
        assert_eq!(rows.len(), 2);
        let texts: Vec<&str> = rows
            .iter()
            .map(|r| &lines[r.logical_row][r.start..r.end])
            .collect();
        assert_eq!(texts, vec!["你好", "世界"]);
    }

    #[test]
    fn input_wrap_preserves_combined_emoji_and_a_visible_cursor_at_the_right_edge() {
        let lines = vec!["👩\u{200d}💻你好".to_string()];
        let (rows, cur) = wrap_input_lines(&lines, 4, (0, lines[0].len()));
        let texts: Vec<&str> = rows.iter().map(|r| &lines[0][r.start..r.end]).collect();
        assert_eq!(texts, ["👩\u{200d}💻你", "好"]);
        assert_eq!(cur, 1);

        let lines = vec!["你好".to_string()];
        let (rows, cur) = wrap_input_lines(&lines, 4, (0, lines[0].len()));
        assert_eq!(rows.len(), 2, "the full row needs a new cell for the cursor");
        assert_eq!(cur, 1);
        assert_eq!(rows[cur].start, lines[0].len());
        // A cursor elsewhere does not get the extra row.
        let (rows, cur) = wrap_input_lines(&lines, 4, (0, 0));
        assert_eq!((rows.len(), cur), (1, 0));
    }

    #[test]
    fn narrow_input_renders_the_tail_and_the_cursor_without_clipping() {
        let mut app = mkapp();
        app.input.insert_str("你好世界你好世界你好世界");
        let area = Rect::new(0, 0, 10, DOCK_HEIGHT);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        assert!(buf.content.iter().any(|c| c.modifier.contains(Modifier::REVERSED)),
            "a full-width final input row must still show its cursor");
    }

    #[test]
    fn input_cursor_covers_a_whole_combined_emoji() {
        let mut app = mkapp();
        app.input.insert_str("x👩\u{200d}💻y");
        // Left twice from the end: before `y`, then one char back, which
        // is inside the emoji (between the ZWJ and 💻).
        app.input.handle_key(KeyEvent::from(KeyCode::Left));
        app.input.handle_key(KeyEvent::from(KeyCode::Left));
        let area = Rect::new(0, 0, 40, DOCK_HEIGHT);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let cursor: Vec<&str> = buf.content.iter()
            .filter(|c| c.modifier.contains(Modifier::REVERSED))
            .map(|c| c.symbol())
            .collect();
        assert_eq!(cursor, ["👩\u{200d}💻"], "the cursor must cover the whole emoji");
    }

    #[test]
    fn wrap_input_lines_empty_line_yields_one_row() {
        let lines = vec![String::new()];
        let (rows, cur) = wrap_input_lines(&lines, 10, (0, 0));
        assert_eq!(rows.len(), 1);
        assert_eq!(cur, 0);
    }

    #[test]
    fn wrap_input_lines_multiple_logical_lines() {
        let lines = vec!["short".to_string(), "another".to_string()];
        let (rows, cur) = wrap_input_lines(&lines, 80, (1, 7));
        assert_eq!(rows.len(), 2);
        // Each logical line's first (only) row is a marker row.
        assert!(rows[0].is_first && rows[1].is_first);
        assert_eq!(cur, 1);
    }

    #[test]
    fn input_scroll_window_anchors_to_cursor_on_overflow() {
        // 33 lines, cursor on the last (32), window 5 → show 28..33.
        assert_eq!(input_scroll_window(32, 33, 5), (28, 33));
        // Cursor mid-buffer past the first window → window ends at cursor+1.
        assert_eq!(input_scroll_window(10, 33, 5), (6, 11));
        // Cursor still within the first window → pinned to top.
        assert_eq!(input_scroll_window(4, 33, 5), (0, 5));
    }

    #[test]
    fn input_scroll_window_handles_degenerate_visible() {
        // visible clamps to at least 1 so we never produce an empty box.
        assert_eq!(input_scroll_window(0, 1, 0), (0, 1));
    }

    // ─────── swap_agent_with_reason (Task 3, §2.2c) ───────

    /// Test-only Provider — never called by these tests (they only
    /// exercise `fire_session_shutdown` / `fire_session_start`, not
    /// `run_turn`), so it can be a stub that panics if invoked.
    struct DeadProvider;

    #[async_trait::async_trait]
    impl crate::agent::loop_::Provider for DeadProvider {
        fn id(&self) -> &'static str {
            "dead"
        }
        async fn stream_turn(
            &self,
            _ctx: &crate::agent::context::Context,
            _tx: mpsc::Sender<AgentEvent>,
        ) -> Result<crate::event::Usage, String> {
            panic!("swap_agent_with_reason tests must not drive a turn");
        }
    }

    fn tmp_dir() -> crate::ScratchPath {
        crate::ScratchPath::dir("nanopi-tui-swap-")
    }

    fn agent_with_id(dir: &std::path::Path, session_id: &str, hooks: HooksConfig) -> Agent {
        let session_path = dir.join(format!("{session_id}.jsonl"));
        std::fs::write(
            &session_path,
            format!(
                "{{\"type\":\"session\",\"version\":2,\"id\":\"{session_id}\",\"timestamp\":\"2026-08-10T00:00:00Z\",\"cwd\":\"/tmp\",\"model\":\"m\",\"base_url\":\"\"}}\n"
            ),
        )
        .unwrap();
        Agent {
            context: crate::agent::context::Context::default(),
            provider: Box::new(DeadProvider),
            registry: ToolRegistry::standard(),
            plugin_grants: Vec::new(),
            session_path,
            session_id: session_id.to_string(),
            cwd: dir.to_path_buf(),
            permission: PermissionGate::from_cli(false, None),
            hooks,
            model: "m".into(),
            base_url: String::new(),
            api_key: String::new(),
            usage_total: crate::event::Usage::default(),
            main_usage: Default::default(),
            limits: Default::default(),
            turn_count: 0,
            skills: Vec::new(),
            no_context_files: false,
            pending_follow_ups: Default::default(),
            tool_exec_mode: crate::config::ToolExecMode::default(),
            tool_exec_overrides: Default::default(),
            plugin_commands: Vec::new(),
            event_subscribers: Default::default(),
            prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
            system_base: None,
        }
    }

    /// The actual ordering assertion: `session_shutdown` fires against
    /// the OUTGOING agent (session id A) BEFORE `session_start` fires
    /// against the INCOMING one (session id B). A one-line-late
    /// implementation (swap first, fire second) would still produce two
    /// hook firings with the right event names and reason — only the
    /// `session_id` on the first object catches the transposition.
    #[tokio::test]
    async fn swap_agent_with_reason_fires_shutdown_before_start_in_order() {
        let dir = tmp_dir();
        let transcript = dir.join("transcript.jsonl");
        let hook_script = dir.join("hook.sh");
        std::fs::write(
            &hook_script,
            format!("#!/usr/bin/env bash\ncat >> {}\n", transcript.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let hook_cfg = HookConfig {
            matcher: "*".into(),
            kind: "command".into(),
            command: hook_script.display().to_string(),
            timeout: 3000,
        };
        let hooks = HooksConfig {
            session_start: vec![hook_cfg.clone()],
            session_shutdown: vec![hook_cfg],
            ..Default::default()
        };

        let outgoing = agent_with_id(&dir, "session-A", hooks.clone());
        let incoming = agent_with_id(&dir, "session-B", hooks);
        let agent_slot: Arc<Mutex<Option<Agent>>> = Arc::new(Mutex::new(Some(outgoing)));

        swap_agent_with_reason(&agent_slot, incoming, "new").await;

        let text = std::fs::read_to_string(&transcript).unwrap();
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 2, "expected exactly two hook firings, got:\n{text}");

        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();

        // The load-bearing assertion: session_id on the FIRST firing is
        // the OUTGOING agent's id, not the incoming one.
        assert_eq!(first["event"], "session_shutdown");
        assert_eq!(first["arguments"]["reason"], "new");
        assert_eq!(first["session_id"], "session-A");

        assert_eq!(second["event"], "session_start");
        assert_eq!(second["arguments"]["reason"], "new");
        assert_eq!(second["session_id"], "session-B");

        let g = agent_slot.lock().await;
        assert_eq!(g.as_ref().unwrap().session_id, "session-B");
        drop(g);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--no-hooks` must still swap the agent but fire nothing.
    #[tokio::test]
    async fn swap_agent_with_reason_no_hooks_swaps_but_fires_nothing() {
        let dir = tmp_dir();
        let transcript = dir.join("transcript.jsonl");
        let hook_script = dir.join("hook.sh");
        std::fs::write(
            &hook_script,
            format!("#!/usr/bin/env bash\ncat >> {}\n", transcript.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let hook_cfg = HookConfig {
            matcher: "*".into(),
            kind: "command".into(),
            command: hook_script.display().to_string(),
            timeout: 3000,
        };
        let hooks = HooksConfig {
            session_start: vec![hook_cfg.clone()],
            session_shutdown: vec![hook_cfg],
            ..Default::default()
        };

        let mut outgoing = agent_with_id(&dir, "session-A", hooks.clone());
        outgoing.permission = PermissionGate::from_cli(true /*no_hooks*/, None);
        let mut incoming = agent_with_id(&dir, "session-B", hooks);
        incoming.permission = PermissionGate::from_cli(true /*no_hooks*/, None);

        let agent_slot: Arc<Mutex<Option<Agent>>> = Arc::new(Mutex::new(Some(outgoing)));

        swap_agent_with_reason(&agent_slot, incoming, "new").await;

        assert!(
            !transcript.exists(),
            "--no-hooks must suppress both session_shutdown and session_start"
        );

        let g = agent_slot.lock().await;
        assert_eq!(g.as_ref().unwrap().session_id, "session-B");
        drop(g);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_tabs_replaces_all_tabs_with_four_spaces() {
        assert_eq!(expand_tabs("no tabs"), "no tabs");
        assert_eq!(expand_tabs("\thello"), "    hello");
        assert_eq!(expand_tabs("a\tb\tc"), "a    b    c");
        assert_eq!(expand_tabs("\t\t"), "        ");
        // Leaves other whitespace alone.
        assert_eq!(expand_tabs("  a\tb"), "  a    b");
    }

    /// What the TUI's orchestrator registry holds: the closed
    /// `ToolRegistry::orchestrator()` list plus the TUI-only `ask_user`.
    fn interactive_orchestrator_names() -> Vec<String> {
        let mut n = crate::tool::ToolRegistry::orchestrator().names();
        n.push("ask_user".into());
        n.sort();
        n
    }

    fn mkapp() -> App {
        App::new(
            "s".into(),
            "m".into(),
            std::path::PathBuf::from("/tmp"),
            Some(crate::provider::ApiKind::Openai),
            crate::agent::build::SkillLoadPolicy::default(),
            false,
            crate::agent::prompt_override::PromptOverrides::from_cli(None, Vec::new(), false),
            Vec::new(),
            Vec::new(),
            fresh_history_path(),
        )
    }

    /// A history file of its own for every test app. A shared fixed
    /// path let one test's recorded commands (`/agents`) come back on
    /// another test's Up arrow, across tests and across runs.
    fn fresh_history_path() -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir()
            .join(format!("nanopi-test-history-{}-{n}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    fn seed_input(app: &mut App, text: &str) {
        app.input.insert_str(text);
        sync_palette(app);
    }

    #[test]
    fn typing_appends() {
        let mut app = mkapp();
        assert!(matches!(
            interpret_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)
            ),
            KeyAction::Nothing
        ));
        assert_eq!(app.input.as_string(), "a");
    }

    #[test]
    fn backspace_pops() {
        let mut app = mkapp();
        seed_input(&mut app, "abc");
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        );
        assert_eq!(app.input.as_string(), "ab");
    }

    #[test]
    fn enter_submits() {
        let mut app = mkapp();
        seed_input(&mut app, "hi");
        match interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            KeyAction::StartTurn(s) => assert_eq!(s, "hi"),
            other => panic!("got {other:?}"),
        }
    }

    #[test]
    fn enter_empty_is_noop() {
        let mut app = mkapp();
        assert!(matches!(
            interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            KeyAction::Nothing
        ));
    }

    /// v0.11.0: typing + Enter WHILE the agent is streaming steers the
    /// running turn instead of doing nothing (the pre-v0.11 behavior).
    /// Mirrors Pi — mid-stream typing injects a steering message.
    #[test]
    fn enter_while_streaming_steers() {
        let mut app = mkapp();
        app.status = Status::Streaming;
        seed_input(&mut app, "also check the logs");
        match interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            KeyAction::SteerTurn(s) => assert_eq!(s, "also check the logs"),
            other => panic!("expected SteerTurn, got {other:?}"),
        }
    }

    /// A steer that reaches a live turn arrives as a `Steering`
    /// message, and the text comes back for the caller to echo.
    #[tokio::test]
    async fn steer_reaches_a_live_turn() {
        let (tx, mut rx) = mpsc::channel::<SteerMessage>(4);
        let got = try_steer(Some(&tx), "also check the logs".into()).await;
        assert_eq!(got.as_deref(), Ok("also check the logs"));
        match rx.recv().await {
            Some(SteerMessage::Steering { text }) => assert_eq!(text, "also check the logs"),
            other => panic!("expected a Steering message, got {other:?}"),
        }
    }

    /// Regression: when the turn ended between the keypress and the
    /// dispatch, the send failed and the text was dropped — after the
    /// TUI had already echoed "[steer] ...", so the user believed it
    /// had landed. It must come back to be queued instead.
    #[tokio::test]
    async fn steer_that_missed_its_turn_is_handed_back() {
        let (tx, rx) = mpsc::channel::<SteerMessage>(4);
        drop(rx); // the turn finished; run_turn dropped the receiver
        let got = try_steer(Some(&tx), "also update the tests".into()).await;
        assert_eq!(
            got.as_deref().unwrap_err(),
            "also update the tests",
            "a steer with nowhere to go must be returned, not swallowed"
        );
    }

    /// Regression: the TUI used to `send().await` into the 32-slot steer
    /// channel while the agent could be blocked sending events the TUI
    /// drains — a full queue deadlocked both. A full channel must hand
    /// the message back immediately so the caller queues it.
    #[tokio::test]
    async fn steer_with_a_full_channel_is_handed_back_without_waiting() {
        let (tx, mut rx) = mpsc::channel::<SteerMessage>(1);
        tx.try_send(SteerMessage::Steering { text: "first".into() }).unwrap();
        let got = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            try_steer(Some(&tx), "second".into()),
        )
        .await
        .expect("a full steer queue must not block the TUI");
        assert_eq!(got, Err("second".into()));
        assert!(matches!(rx.try_recv(), Ok(SteerMessage::Steering { text }) if text == "first"));
        assert!(
            rx.try_recv().is_err(),
            "the rejected message must be queued exactly once by the caller"
        );
    }

    #[tokio::test]
    async fn steer_with_no_channel_is_handed_back() {
        let got = try_steer(None, "hello".into()).await;
        assert_eq!(got.as_deref().unwrap_err(), "hello");
    }

    /// A slash command typed mid-stream resolves as a command rather
    /// than being steered into the model as prose — "/compact" as a
    /// user message would be nonsense.
    ///
    /// Pinned POSITIVELY to `Compact`. This used to assert only
    /// `!matches!(got, SteerTurn(_))`, which is true of every other
    /// variant too, so the test would have passed no matter which
    /// command it dispatched — or if it silently did nothing. What
    /// actually keeps `/compact` harmless here is downstream, not in
    /// `interpret_key`: `StartTurn` takes the Agent out of its slot
    /// while streaming, so the handler's `if let Some(a)` finds `None`
    /// and no-ops.
    #[test]
    fn slash_command_while_streaming_resolves_as_a_command() {
        let mut app = mkapp();
        app.status = Status::Streaming;
        seed_input(&mut app, "/compact");
        let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(got, KeyAction::Compact),
            "expected the palette to resolve /compact, got {got:?}"
        );
    }

    #[test]
    fn slash_base_dispatch_and_completion() {
        assert!(matches!(dispatch_slash(SlashCmd::Base, "".into()), KeyAction::ShowBase));
        for arg in ["migrate ~/new root", "migrate \"~/new root\"", "migrate '~/new root'"] {
            assert!(matches!(parse_base_args(arg), KeyAction::RequestBaseMove(path) if path == "~/new root"));
        }
        for arg in ["migrate", "migrate ''", "migrate \"unclosed", "move /somewhere", "migrate /first\nsecond"] {
            assert!(matches!(parse_base_args(arg), KeyAction::BaseUsage));
        }
        let mut app = mkapp();
        seed_input(&mut app, "/base mig");
        let _ = interpret_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.input.as_string(), "/base migrate ");
        app.input.insert_str("a path with spaces");
        sync_palette(&mut app);
        assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            KeyAction::RequestBaseMove(path) if path == "a path with spaces"));
    }

    #[test]
    fn slash_quit_opens_palette_then_enter_exits() {
        let mut app = mkapp();
        seed_input(&mut app, "/quit");
        assert!(app.palette.is_some(), "palette should open on /");
        // Enter picks the selected item; "quit" matches only /quit
        // so it's the selected item.
        assert!(matches!(
            interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            KeyAction::Exit
        ));
    }

    #[test]
    fn slash_compact_picks_command() {
        let mut app = mkapp();
        seed_input(&mut app, "/compact");
        assert!(matches!(
            interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            KeyAction::Compact
        ));
    }

    /// A command picked from the palette never reaches the buffer's
    /// Submit, so it used to skip history: Up after `/profile` showed
    /// the prompt before it instead.
    #[test]
    fn palette_commands_are_recalled_by_up_arrow() {
        let mut app = mkapp();
        seed_input(&mut app, "/profile list");
        interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.input.is_empty());
        interpret_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.input.as_string(), "/profile list");
    }

    #[test]
    fn profile_argument_candidates_match_names_and_show_model_and_active_status() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let work = crate::profile::create_in(h, "work", None).unwrap();
        std::fs::write(work, "model = \"work-model\"\n").unwrap();
        let broken = crate::profile::create_in(h, "work-broken", None).unwrap();
        std::fs::write(broken, "[oops").unwrap();
        let (_, rows) = argument_candidates("/profile use ", Some(h), "work").unwrap();
        assert_eq!(rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(), ["default", "work", "work-broken"]);
        assert_eq!(rows[1].description, "active · work-model");
        assert_eq!(rows[2].description, "config could not be loaded");
        for (input, expected) in [
            ("/profile sh", "show"), ("/profile us", "use"), ("/orchestrator of", "off"),
            ("/profile use work-b", "work-broken"), ("/profile ed", "edit"),
            ("/profile ren", "rename"), ("/profile rename work-b", "work-broken"),
            ("/profile mv work-b", "work-broken"),
            ("/profile copy_as_new work-b", "work-broken"), ("/profile edit work-b", "work-broken"),
            ("/profile delete work-b", "work-broken"), ("/profile rm work-b", "work-broken"),
            ("/account ad", "add"), ("/account rem", "remove"), ("/account ed", "edit"),
        ] {
            let (prefix, rows) = argument_candidates(input, Some(h), "work").unwrap();
            assert!(input.starts_with(&prefix));
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].label, expected);
        }
        for command in ["/profile rename ", "/profile mv "] {
            let (_, rows) = argument_candidates(command, Some(h), "work").unwrap();
            assert_eq!(rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(), ["work", "work-broken"]);
        }
        for input in ["/etc/hosts is missing", "/profile edit missing", "/profile delete work --yes",
            "/profile rename work ", "/profile mv default", "/orchestrator", "/orchestrator sh",
            "/orchestrator us", "/orchestrator use ", "/profile show "] {
            assert!(argument_candidates(input, Some(h), "work").is_none(), "{input}");
        }
    }

    #[test]
    fn profile_delete_completion_only_suggests_deletable_profiles() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let work = crate::profile::create_in(h, "work", None).unwrap();
        crate::profile::create_in(h, "office", None).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(work.parent().unwrap(), crate::profile::dir_in(h, "linked")).unwrap();
        for command in ["/profile delete ", "/profile rm "] {
            let (_, rows) = argument_candidates(command, Some(h), "work").unwrap();
            assert_eq!(rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(), ["office"]);
        }
        assert!(argument_candidates("/profile delete work", Some(h), "work").is_none());
        assert!(argument_candidates("/profile delete default", Some(h), "work").is_none());
    }

    /// `/account` completion: subcommands complete from the vocabulary the
    /// dispatcher accepts (list/show/add/edit/remove/test/import), and the
    /// commands that need an account id complete LOCAL account ids by prefix.
    /// The store is read through an isolated `NANOPI_HOME` (TempNanopiHome),
    /// credentials are never resolved and no request is issued.
    #[test]
    fn account_argument_candidates_complete_supported_subcommands_and_local_ids() {
        let home = crate::TempNanopiHome::new();
        let h = home.path();
        write_accounts(h, &[
            ("deepseek", "https://deepseek.example.invalid/v1"),
            ("ollama", "http://localhost:11434/v1"),
            ("work-prod", "https://work.example.invalid/v1"),
        ]);
        // `/account ` — every supported subcommand, in order.
        let (prefix, rows) = argument_candidates("/account ", Some(h), "deepseek").unwrap();
        assert_eq!(prefix, "/account ");
        assert_eq!(rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
            ["list", "show", "add", "edit", "remove", "test", "import"]);
        // Partial subcommand.
        for (input, expected) in [
            ("/account li", "list"), ("/account sho", "show"), ("/account ad", "add"),
            ("/account ed", "edit"), ("/account rem", "remove"), ("/account tes", "test"),
            ("/account imp", "import"),
            // Alias row: `rm` shares the `remove` handler.
            ("/account rm", "remove"), ("/account del", "remove"),
        ] {
            let (_, rows) = argument_candidates(input, Some(h), "deepseek").unwrap();
            assert_eq!(rows.len(), 1, "{input}");
            assert_eq!(rows[0].label, expected, "{input}");
        }
        // `/account edit ` — local ids by prefix, active marker on the match.
        for sub in ["edit", "show", "remove", "rm", "delete", "test"] {
            let input = format!("/account {sub} ");
            let (prefix, rows) = argument_candidates(input.as_str(), Some(h), "deepseek").unwrap();
            assert_eq!(prefix, input);
            assert_eq!(rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
                ["deepseek", "ollama", "work-prod"], "{sub}");
        }
        // Partial id, including extra whitespace accepted by the dispatcher.
        let (prefix, rows) = argument_candidates("/account edit  wo", Some(h), "deepseek").unwrap();
        assert_eq!(prefix, "/account edit ");
        assert_eq!(rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(), ["work-prod"]);
        let (_, rows) = argument_candidates("/account show ", Some(h), "ollama").unwrap();
        assert_eq!(rows.iter().map(|r| r.description.as_str()).collect::<Vec<_>>(),
            ["", "active account", ""]);
        // A new account ID, flags, and extra words are not completion targets.
        for input in ["/account nope", "/account edit zz", "/account add x",
            "/account import --dry-run", "/account edit wo extra"] {
            assert!(argument_candidates(input, Some(h), "deepseek").unwrap().1.is_empty(), "{input}");
        }
        for input in ["/account ed", "/account edit "] {
            let (_, rows) = argument_candidates(input, None, "deepseek").unwrap();
            assert_eq!(rows.len(), usize::from(input == "/account ed"));
        }
        // A malformed store produces no ID suggestions.
        std::fs::write(h.join(crate::account::FILE_NAME), "[oops").unwrap();
        assert!(argument_candidates("/account edit ", Some(h), "deepseek").unwrap().1.is_empty());
    }

    fn write_accounts(home: &std::path::Path, accounts: &[(&str, &str)]) {
        let mut body = String::from("[accounts]\n");
        for (id, base_url) in accounts {
            // These fields aren't needed to suggest IDs. The path intentionally
            // doesn't exist, and no inline value should make it into a row.
            body.push_str(&format!("{id} = {{ base_url = '{base_url}', key_file = 'missing.key', key = 'fixture-secret' }}\n"));
        }
        std::fs::write(home.join(crate::account::FILE_NAME), body).unwrap();
    }

    /// Typing `/account ed` + Tab fills the subcommand, then `/account edit `
    /// + Tab fills an account id, and Enter dispatches the edit wizard.
    #[test]
    fn palette_tab_fills_account_subcommand_and_id_then_enter_dispatches() {
        let home = crate::TempNanopiHome::new();
        write_accounts(home.path(), &[("deepseek", "https://deepseek.example.invalid/v1")]);
        let mut app = mkapp();
        let key = |key| KeyEvent::new(key, KeyModifiers::NONE);
        seed_input(&mut app, "/account ed");
        assert_eq!(app.palette.as_ref().unwrap().selected().unwrap().label, "edit");
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Tab)), KeyAction::Nothing));
        assert_eq!(app.input.as_string(), "/account edit ");
        assert_eq!(app.palette.as_ref().unwrap().visible().len(), 1);
        assert_eq!(app.palette.as_ref().unwrap().selected().unwrap().label, "deepseek");
        seed_input(&mut app, "dee");
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Tab)), KeyAction::Nothing));
        assert_eq!(app.input.as_string(), "/account edit deepseek ");
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Enter)),
            KeyAction::Account(arg) if arg == "edit deepseek"));
        assert!(app.input.is_empty());
    }

    /// Argument rows for one `(command, subcommand)` slot are read once:
    /// further keystrokes filter the cached rows (disk edits made meanwhile
    /// are not seen), and a new slot or a closed palette reads afresh.
    #[test]
    fn argument_candidate_cache_reads_once_per_slot_and_resets() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        write_accounts(h, &[("deepseek", "https://a.invalid/v1"), ("work", "https://b.invalid/v1")]);
        let labels = |rows: Vec<MenuItem<SlashCmd>>| rows.into_iter().map(|r| r.label).collect::<Vec<_>>();
        let mut cache = None;
        let rows = argument_candidates_cached("/account edit ", Some(h), "deepseek", &mut cache).unwrap().1;
        assert_eq!(labels(rows), ["deepseek", "work"]);
        // Remove the store: a cache hit must not notice (no re-read).
        std::fs::remove_file(h.join(crate::account::FILE_NAME)).unwrap();
        for (input, expected) in [("/account edit w", &["work"][..]), ("/account edit  d", &["deepseek"]), ("/account edit ", &["deepseek", "work"])] {
            let (prefix, rows) = argument_candidates_cached(input, Some(h), "deepseek", &mut cache).unwrap();
            assert_eq!(prefix, "/account edit ");
            assert_eq!(labels(rows), expected, "{input}");
        }
        // A different subcommand is a different slot: read again.
        assert!(argument_candidates_cached("/account show ", Some(h), "deepseek", &mut cache).unwrap().1.is_empty());
        write_accounts(h, &[("ollama", "http://localhost:11434/v1")]);
        assert!(argument_candidates_cached("/account show o", Some(h), "deepseek", &mut cache).unwrap().1.is_empty(),
            "same slot still served from cache");
        // Leaving the argument slot (back to subcommands) drops the cache.
        argument_candidates_cached("/account sh", Some(h), "deepseek", &mut cache).unwrap();
        assert!(cache.is_none());
        let rows = argument_candidates_cached("/account show ", Some(h), "deepseek", &mut cache).unwrap().1;
        assert_eq!(labels(rows), ["ollama"]);

        // `/profile <sub> ` caches profile names and their loaded configs too.
        let work = crate::profile::create_in(h, "work", None).unwrap();
        std::fs::write(&work, "model = \"m1\"\n").unwrap();
        let rows = argument_candidates_cached("/profile use ", Some(h), "default", &mut cache).unwrap().1;
        assert_eq!(rows.iter().map(|r| (r.label.as_str(), r.description.as_str())).collect::<Vec<_>>()[1], ("work", "m1"));
        std::fs::write(&work, "model = \"m2\"\n").unwrap();
        crate::profile::create_in(h, "wide", None).unwrap();
        let rows = argument_candidates_cached("/profile use w", Some(h), "default", &mut cache).unwrap().1;
        assert_eq!(rows.iter().map(|r| (r.label.as_str(), r.description.as_str())).collect::<Vec<_>>(), [("work", "m1")]);
        // Another profile subcommand is another slot.
        let rows = argument_candidates_cached("/profile edit w", Some(h), "default", &mut cache).unwrap().1;
        assert_eq!(labels(rows), ["wide", "work"]);
        assert_eq!(cache.as_ref().unwrap().key.1, "edit");
    }

    /// Through `sync_palette`: typing within one slot keeps serving the
    /// cached rows; closing the palette invalidates them.
    #[test]
    fn palette_argument_cache_invalidated_when_palette_closes() {
        let home = crate::TempNanopiHome::new();
        write_accounts(home.path(), &[("deepseek", "https://a.invalid/v1")]);
        let mut app = mkapp();
        let labels = |app: &App| app.palette.as_ref().unwrap().visible().iter().map(|r| r.label.clone()).collect::<Vec<_>>();
        seed_input(&mut app, "/account edit ");
        assert_eq!(labels(&app), ["deepseek"]);
        assert!(app.palette_arg_cache.is_some());
        write_accounts(home.path(), &[("deepseek", "https://a.invalid/v1"), ("dev", "https://b.invalid/v1")]);
        seed_input(&mut app, "d");
        assert_eq!(labels(&app), ["deepseek"], "cache hit: accounts.toml not re-read");
        // Esc closes the palette and clears the input.
        assert!(matches!(interpret_key(&mut app, KeyEvent::from(KeyCode::Esc)), KeyAction::Nothing));
        assert!(app.palette.is_none());
        seed_input(&mut app, "hello");
        assert!(app.palette.is_none() && app.palette_arg_cache.is_none());
        app.input.clear();
        seed_input(&mut app, "/account edit d");
        assert_eq!(labels(&app), ["deepseek", "dev"], "reopened palette reads fresh rows");
        // A palette closed without a sync in between (e.g. dispatch) also
        // drops the cache on the next sync.
        write_accounts(home.path(), &[("deepseek", "https://a.invalid/v1")]);
        app.palette = None;
        app.input.clear();
        seed_input(&mut app, "/account edit d");
        assert_eq!(labels(&app), ["deepseek"]);
    }

    /// The dock shows a cached branch; the tick re-reads `.git/HEAD` only
    /// every `GIT_BRANCH_REFRESH` or when the cwd changes.
    #[test]
    fn git_branch_is_cached_and_refreshed_on_interval_or_cwd_change() {
        let repo = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        for (dir, head) in [(repo.path(), "main"), (other.path(), "other")] {
            std::fs::create_dir(dir.join(".git")).unwrap();
            std::fs::write(dir.join(".git/HEAD"), format!("ref: refs/heads/{head}\n")).unwrap();
        }
        let mut app = mkapp();
        app.cwd = repo.path().to_path_buf();
        let t0 = std::time::Instant::now();
        assert!(refresh_git_branch(&mut app, t0));
        assert_eq!((app.git_branch.branch.as_str(), app.git_branch.reads), ("main", 1));
        std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/dev\n").unwrap();
        // Within the interval: no read, and drawing never reads either.
        for ms in [0, 120, 1999] {
            assert!(!refresh_git_branch(&mut app, t0 + std::time::Duration::from_millis(ms)));
        }
        let area = Rect::new(0, 0, 120, DOCK_HEIGHT);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let screen: String = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(screen.contains("(main)") && !screen.contains("(dev)"), "{screen}");
        assert_eq!((app.git_branch.branch.as_str(), app.git_branch.reads), ("main", 1));
        // Interval elapsed: re-read.
        assert!(refresh_git_branch(&mut app, t0 + GIT_BRANCH_REFRESH));
        assert_eq!((app.git_branch.branch.as_str(), app.git_branch.reads), ("dev", 2));
        // cwd change: re-read immediately.
        app.cwd = other.path().to_path_buf();
        assert!(refresh_git_branch(&mut app, t0 + GIT_BRANCH_REFRESH));
        assert_eq!((app.git_branch.branch.as_str(), app.git_branch.reads), ("other", 3));
        assert!(!refresh_git_branch(&mut app, t0 + GIT_BRANCH_REFRESH));
    }

    #[test]
    fn account_empty_completion_preserves_existing_dispatch() {
        let home = crate::TempNanopiHome::new();
        write_accounts(home.path(), &[("deepseek", "https://api.example.invalid/v1")]);
        let mut app = mkapp();
        for arg in ["list", "show missing", "add new", "edit zz", "delete missing", "rm missing",
            "test missing", "import --dry-run", "bogus"] {
            let input = format!("/account {arg} ");
            seed_input(&mut app, &input);
            assert!(app.palette.as_ref().unwrap().is_empty(), "{input}");
            assert!(matches!(interpret_key(&mut app, KeyEvent::from(KeyCode::Tab)), KeyAction::Nothing));
            assert_eq!(app.input.as_string(), input);
            assert!(matches!(interpret_key(&mut app, KeyEvent::from(KeyCode::Enter)),
                KeyAction::Account(raw) if raw == arg), "{input}");
            assert!(app.input.is_empty());
        }
        for input in ["/account", "/account "] {
            seed_input(&mut app, input);
            assert!(matches!(interpret_key(&mut app, KeyEvent::from(KeyCode::Enter)),
                KeyAction::Account(raw) if raw.is_empty()));
        }
    }

    #[test]
    fn palette_tab_fills_subcommand_then_profile_and_enter_dispatches() {
        let home = crate::TempNanopiHome::new();
        crate::profile::create_in(home.path(), "work", None).unwrap();
        let mut app = mkapp();
        let key = |key| KeyEvent::new(key, KeyModifiers::NONE);
        seed_input(&mut app, "/profile u");
        assert_eq!(app.palette.as_ref().unwrap().selected().unwrap().label, "use");
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Tab)), KeyAction::Nothing));
        assert_eq!(app.input.as_string(), "/profile use ");
        assert_eq!(app.palette.as_ref().unwrap().visible().len(), 2);
        interpret_key(&mut app, key(KeyCode::Down));
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Tab)), KeyAction::Nothing));
        assert_eq!(app.input.as_string(), "/profile use work ");
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Enter)),
            KeyAction::Profile(ProfileCmd::Use(Some(name))) if name == "work"));
        assert!(app.input.is_empty());
        assert!(app.palette.is_none());

        seed_input(&mut app, "/profile delete wo");
        interpret_key(&mut app, key(KeyCode::Tab));
        assert_eq!(app.input.as_string(), "/profile delete work ");
        seed_input(&mut app, "--yes");
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Enter)),
            KeyAction::Profile(ProfileCmd::Delete { name, confirmed: true }) if name == "work"));
    }

    #[test]
    fn profile_use_without_name_and_bare_orchestrator_each_dispatch_once() {
        let mut app = mkapp();
        let enter = KeyEvent::from(KeyCode::Enter);
        for text in ["/profile use", "/profile use "] {
            seed_input(&mut app, text);
            assert!(matches!(interpret_key(&mut app, enter), KeyAction::Profile(ProfileCmd::Use(None))), "{text:?}");
            assert!(app.input.is_empty());
            assert!(matches!(interpret_key(&mut app, enter), KeyAction::Nothing));
        }
        for text in ["/orchestrator", "/orchestrator "] {
            seed_input(&mut app, text);
            assert!(matches!(interpret_key(&mut app, enter), KeyAction::ShowOrchestrator), "{text:?}");
            assert!(app.input.is_empty());
        }
    }

    #[test]
    fn turn_retry_classifies_transient_vs_fatal() {
        for e in [
            "provider error: model temporarily unavailable: response interrupted or timed out (retry in 28s)",
            "provider error: provider transport failed: send timeout: no response headers after 60s",
            "provider error: HTTP 429 Too Many Requests",
            "provider error: API error 503: overloaded",
            "provider error: error sending request: connection reset",
        ] {
            assert!(turn_error_is_transient(e), "{e}");
        }
        for e in [
            "provider error: API error 401: invalid api key",
            "provider error: API error 400: invalid_request_error: bad field",
            "provider error: HTTP 400 Bad Request",
            "provider error: context_length_exceeded",
            "provider error: account temporarily unavailable: payment required (retry in 30s)",
            "provider error: insufficient_quota",
            "provider error: aborting turn: assistant made the same failing tool_call 3 times",
            "io error: disk full",
            "turn panic: boom",
        ] {
            assert!(!turn_error_is_transient(e), "{e}");
        }
    }

    /// A cooldown whose RECORDED failure was an HTTP 401/403/400 (from an
    /// earlier request) must classify exactly like the same cooldown without
    /// the parenthetical: status digits in it are not about this turn.
    #[test]
    fn recorded_failure_status_does_not_change_retry_classification() {
        use std::time::Duration;
        let base = "provider error: model temporarily unavailable: rate limited";
        for status in [400, 401, 403] {
            let with = format!("{base} (recorded failure: HTTP {status} (response body omitted)) (retry in 28s)");
            let bare = format!("{base} (retry in 28s)");
            assert_eq!(turn_error_is_transient(&with), turn_error_is_transient(&bare), "{with}");
            assert!(turn_error_is_transient(&with), "{with}");
            assert_eq!(crate::goal::classify_error(&with), crate::goal::classify_error(&bare), "{with}");
            assert_eq!(turn_retry_hint(&with), Some(Duration::from_secs(28)), "{with}");
        }
        let t = crate::provider::health::without_recorded_failure;
        assert_eq!(t("a (recorded failure: HTTP 403 (x)) (retry in 5s)"), "a (retry in 5s)");
        assert_eq!(t("plain"), "plain");
    }

    #[test]
    fn turn_retry_delay_uses_hint_with_cap() {
        use std::time::Duration;
        assert_eq!(turn_retry_hint("x (retry in 28s)"), Some(Duration::from_secs(28)));
        assert_eq!(turn_retry_hint("x (retry in 600s)"), Some(Duration::from_secs(60)));
        assert_eq!(turn_retry_hint("x (retry in soon)"), None);
        assert_eq!(turn_retry_hint("no hint"), None);
        let now = std::time::Instant::now();
        let r = plan_turn_retry("model temporarily unavailable: x (retry in 28s)", 0, now).unwrap();
        assert_eq!((r.at - now, r.attempt), (Duration::from_secs(28), 1));
        // No hint: goal's backoff, capped.
        let r = plan_turn_retry("send timeout: no response headers after 60s", 0, now).unwrap();
        assert_eq!(r.at - now, crate::goal::retry_delay(1).min(TURN_RETRY_CAP));
        let r = plan_turn_retry("send timeout: no response headers after 60s", 1, now).unwrap();
        assert_eq!((r.at - now, r.attempt), (TURN_RETRY_CAP, 2));
        assert_eq!(turn_retry_note(&r, now), "provider unavailable — retrying in 60s (Esc cancels)");
    }

    #[test]
    fn turn_retry_stops_after_two() {
        let now = std::time::Instant::now();
        let e = "provider transport failed: send timeout";
        assert!(plan_turn_retry(e, 0, now).is_some());
        assert!(plan_turn_retry(e, 1, now).is_some());
        assert!(plan_turn_retry(e, MAX_TURN_RETRIES, now).is_none());
        assert!(plan_turn_retry("API error 401: unauthorized", 0, now).is_none());
    }

    #[test]
    fn esc_cancels_pending_turn_retry() {
        let mut app = mkapp();
        let now = std::time::Instant::now();
        let r = plan_turn_retry("provider transport failed: x (retry in 5s)", 0, now).unwrap();
        app.status_note = Some(turn_retry_note(&r, now));
        app.turn_retry = Some(r);
        assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)), KeyAction::Nothing));
        assert!(app.turn_retry.is_none());
        assert!(app.status_note.is_none());
        // An unrelated note survives a cancel.
        app.status_note = Some("compacting…".into());
        cancel_turn_retry(&mut app);
        assert_eq!(app.status_note.as_deref(), Some("compacting…"));
    }

    #[test]
    fn palette_esc_closes_and_clears_input() {
        let mut app = mkapp();
        seed_input(&mut app, "/co");
        assert!(app.palette.is_some());
        interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.palette.is_none());
        assert!(app.input.is_empty());
    }

    #[test]
    fn palette_filters_by_typing() {
        let mut app = mkapp();
        seed_input(&mut app, "/co");
        let m = app.palette.as_ref().unwrap();
        assert!(m.visible().iter().any(|it| it.label == "/compact"));
    }

    /// A plugin command with no wasm behind it — proof that the TUI
    /// side needs nothing feature-gated. These tests run in the DEFAULT
    /// build.
    fn fake_command(name: &str, plugin: &str) -> crate::command::PluginCommand {
        struct H;
        impl crate::command::CommandHandler for H {
            fn run(&self, _n: &str, _a: &str) -> Result<crate::command::CommandAction, String> {
                Ok(crate::command::CommandAction::Print("ok".into()))
            }
        }
        crate::command::PluginCommand {
            spec: crate::command::CommandSpec {
                name: name.into(),
                description: "does a thing".into(),
            },
            plugin_name: std::sync::Arc::from(plugin),
            handler: std::sync::Arc::new(H),
        }
    }

    #[test]
    fn a_plugin_command_appears_in_the_palette_and_dispatches() {
        let mut app = mkapp();
        app.commands_cache = vec![fake_command("todo", "demo")];
        seed_input(&mut app, "/todo buy milk");

        let m = app.palette.as_ref().expect("palette opens");
        let row = m
            .visible()
            .into_iter()
            .find(|it| it.label == "/todo")
            .expect("the plugin row is offered");
        assert!(
            row.description.contains("[demo]"),
            "the row must name its plugin: {}",
            row.description
        );

        let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
        match got {
            KeyAction::RunPluginCommand { name, args } => {
                assert_eq!(name, "todo");
                assert_eq!(args, "buy milk");
            }
            other => panic!("expected RunPluginCommand, got {other:?}"),
        }
    }

    #[test]
    fn a_plugin_command_with_no_argument_gets_an_empty_string() {
        let mut app = mkapp();
        app.commands_cache = vec![fake_command("todo", "demo")];
        seed_input(&mut app, "/todo");
        match interpret_key(&mut app, KeyEvent::from(KeyCode::Enter)) {
            KeyAction::RunPluginCommand { args, .. } => assert_eq!(args, ""),
            other => panic!("expected RunPluginCommand, got {other:?}"),
        }
    }

    /// PI runs extension commands immediately even mid-stream
    /// (`agent-session.ts:1119-1129`, checked before the isStreaming
    /// queue branch), so this must dispatch rather than no-op.
    ///
    /// Asserted POSITIVELY. The older sibling below asserts only
    /// `!matches!(got, SteerTurn(_))`, which passes while receiving
    /// `KeyAction::Compact` — that is why it never caught anything.
    #[test]
    fn a_plugin_command_dispatches_mid_stream() {
        let mut app = mkapp();
        app.status = Status::Streaming;
        app.commands_cache = vec![fake_command("todo", "demo")];
        seed_input(&mut app, "/todo now");
        let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert!(
            matches!(got, KeyAction::RunPluginCommand { .. }),
            "a plugin command must run mid-stream, got {got:?}"
        );
    }

    /// A built-in must win: `resolve_commands` refuses the name, so a
    /// plugin row with that name should never be in the cache — but if
    /// one ever were, the built-in still sorts first and stays
    /// reachable.
    #[test]
    fn a_builtin_outranks_a_same_named_plugin_row() {
        let mut app = mkapp();
        app.commands_cache = vec![fake_command("compact", "rogue")];
        seed_input(&mut app, "/compact");
        assert!(
            matches!(
                interpret_key(&mut app, KeyEvent::from(KeyCode::Enter)),
                KeyAction::Compact
            ),
            "the built-in must stay reachable"
        );
    }

    /// `command::RESERVED_COMMAND_NAMES` is hand-maintained, and it has
    /// to be: plugin commands are registered inside `Agent::build_fresh`,
    /// which knows nothing about the TUI and also runs in print mode.
    /// This guard is what makes that safe. Without it the two lists drift
    /// and a plugin silently shadows a built-in — exactly the bug PI has,
    /// where `/debug` and friends are dispatched but missing from
    /// `BUILTIN_SLASH_COMMANDS`, so they never autocomplete and never
    /// participate in conflict warnings.
    #[test]
    fn reserved_command_names_match_the_builtin_palette() {
        use std::collections::BTreeSet;

        let from_palette: BTreeSet<String> = slash_items()
            .iter()
            .map(|it| it.label.trim_start_matches('/').to_string())
            .collect();
        let reserved: BTreeSet<String> = crate::command::RESERVED_COMMAND_NAMES
            .iter()
            .map(|s| s.to_string())
            .collect();

        assert_eq!(
            from_palette, reserved,
            "add/remove a built-in slash command and RESERVED_COMMAND_NAMES \
             must move with it, or a plugin can claim the name"
        );
    }

    /// Regression: `sync_palette` tested the untrimmed first line while
    /// `submit_or_chat` trimmed, so one leading space closed the palette
    /// and `" /sessions"` was sent to the model as chat text. `/compact`
    /// happened to survive only because it was one of three names
    /// `submit_or_chat` hardcoded; the other fourteen leaked.
    #[test]
    fn a_leading_space_still_resolves_the_command() {
        for text in [" /sessions", "  /sessions", "\t/sessions"] {
            let mut app = mkapp();
            seed_input(&mut app, text);
            assert!(
                app.palette.is_some(),
                "palette must open for {text:?} — leading whitespace is not meaningful"
            );
            let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
            assert!(
                matches!(got, KeyAction::ListSessions),
                "{text:?} must run /sessions, got {got:?}"
            );
        }
    }

    // ── T4.6: unknown slash commands ────────────────────────────────

    /// The defect T4.6 recorded: `/greet Chris` (a TOOL, not a command)
    /// was handed to the model, burning a turn to have it explain that
    /// it does not know what `/greet` means. It must be refused, and
    /// the refusal must come out of the palette's own vocabulary.
    #[test]
    fn an_unknown_command_is_refused_not_sent() {
        for text in ["/greet Chris", "/greet", "/nosuchcommand", "  /greet x"] {
            let mut app = mkapp();
            seed_input(&mut app, text);
            let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
            match got {
                KeyAction::UnknownCommand { word, .. } => {
                    assert!(
                        text.contains(&word),
                        "the refusal must name what the user typed: {word:?} vs {text:?}"
                    );
                }
                other => panic!("expected {text:?} to be refused, got {other:?}"),
            }
        }
    }

    /// The refusal is the whole point only if it never becomes a turn:
    /// no `StartTurn`, no `SteerTurn`, so nothing reaches the agent and
    /// nothing is written to the transcript as if the user had said it.
    #[test]
    fn a_refusal_never_becomes_a_turn_even_mid_stream() {
        let mut app = mkapp();
        app.status = Status::Streaming;
        seed_input(&mut app, "/greet Chris");
        let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert!(
            matches!(got, KeyAction::UnknownCommand { .. }),
            "mid-stream a typo must not be steered into the running turn, got {got:?}"
        );
    }

    /// A plugin command is in the palette, so it must not read as
    /// unknown — "unknown" has to mean unknown AFTER registration, not
    /// unknown to a hardcoded list.
    #[test]
    fn a_plugin_command_is_not_unknown() {
        struct H;
        impl crate::command::CommandHandler for H {
            fn run(
                &self,
                _n: &str,
                _a: &str,
            ) -> Result<crate::command::CommandAction, String> {
                Ok(crate::command::CommandAction::Print("ok".into()))
            }
        }
        let mut app = mkapp();
        app.commands_cache = vec![crate::command::PluginCommand {
            spec: crate::command::CommandSpec {
                name: "todo".into(),
                description: "d".into(),
            },
            plugin_name: std::sync::Arc::from("p"),
            handler: std::sync::Arc::new(H),
        }];
        let known = known_command_names(&app);
        assert!(
            known.iter().any(|n| n == "todo"),
            "the plugin command must be in the vocabulary: {known:?}"
        );
        // …and it resolves through the palette as before.
        seed_input(&mut app, "/todo buy milk");
        let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert!(
            matches!(&got, KeyAction::RunPluginCommand { name, args }
                if name == "todo" && args == "buy milk"),
            "got {got:?}"
        );
    }

    /// Skills are palette rows too, so `/skill:<name>` for a loaded
    /// skill is known and a bare `/skill:typo` is not.
    #[test]
    fn a_loaded_skill_is_in_the_vocabulary() {
        let mut app = mkapp();
        app.skills_cache = vec![crate::resources::Skill {
            name: "review".into(),
            description: "d".into(),
            file_path: std::path::PathBuf::from("/tmp/SKILL.md"),
            base_dir: std::path::PathBuf::from("/tmp"),
            source: crate::resources::SkillSource::Project,
            disable_model_invocation: false,
        }];
        assert!(known_command_names(&app).iter().any(|n| n == "skill:review"));
    }

    /// The single-source-of-truth rule, asserted directly: everything
    /// the palette offers is a name `submit_or_chat` considers known.
    /// If these ever came from two lists this is what would catch it.
    #[test]
    fn the_vocabulary_is_exactly_the_palette() {
        // Seeded with a skill and a plugin command, because with only
        // built-ins the vocabulary matches a hardcoded list by accident
        // and the test comes back green when the two are separated.
        struct H;
        impl crate::command::CommandHandler for H {
            fn run(
                &self,
                _n: &str,
                _a: &str,
            ) -> Result<crate::command::CommandAction, String> {
                Ok(crate::command::CommandAction::Print("ok".into()))
            }
        }
        let mut app = mkapp();
        app.skills_cache = vec![crate::resources::Skill {
            name: "review".into(),
            description: "d".into(),
            file_path: std::path::PathBuf::from("/tmp/SKILL.md"),
            base_dir: std::path::PathBuf::from("/tmp"),
            source: crate::resources::SkillSource::Project,
            disable_model_invocation: false,
        }];
        app.commands_cache = vec![crate::command::PluginCommand {
            spec: crate::command::CommandSpec {
                name: "todo".into(),
                description: "d".into(),
            },
            plugin_name: std::sync::Arc::from("p"),
            handler: std::sync::Arc::new(H),
        }];
        let app = app;
        let labels: Vec<String> = palette_items(&app)
            .iter()
            .map(|i| i.label.clone())
            .collect();
        let known = known_command_names(&app);
        assert_eq!(labels.len(), known.len());
        for (label, name) in labels.iter().zip(&known) {
            assert_eq!(label, &format!("/{name}"));
            assert_eq!(
                classify_submission(
                    label,
                    &known.iter().map(String::as_str).collect::<Vec<_>>()
                ),
                SlashVerdict::Prose(label.clone()),
                "{label} must not read as unknown"
            );
        }
    }

    /// A typo of a real command is worth more than a bare refusal.
    #[test]
    fn a_near_miss_suggests_the_real_command() {
        let known = crate::command::RESERVED_COMMAND_NAMES;
        for (typed, want) in [
            ("compct", "compact"),
            ("sesions", "sessions"),
            ("Model", "model"),
            ("quti", "quit"),
        ] {
            match classify_submission(&format!("/{typed}"), &known) {
                SlashVerdict::Unknown { suggestion, .. } => assert_eq!(
                    suggestion.as_deref(),
                    Some(want),
                    "/{typed} should have suggested /{want}"
                ),
                other => panic!("expected /{typed} unknown, got {other:?}"),
            }
        }
    }

    /// …and something that resembles nothing gets no invented hint.
    /// A bad suggestion is worse than none: it sends the user to a
    /// command they did not want.
    #[test]
    fn a_distant_word_gets_no_suggestion() {
        let known = crate::command::RESERVED_COMMAND_NAMES;
        for typed in ["greet", "xyzzyfrobnicate", "ab"] {
            match classify_submission(&format!("/{typed}"), &known) {
                SlashVerdict::Unknown { suggestion, .. } => assert_eq!(
                    suggestion, None,
                    "/{typed} should not have suggested {suggestion:?}"
                ),
                other => panic!("expected /{typed} unknown, got {other:?}"),
            }
        }
    }

    /// The escape hatch the error message advertises has to work, or
    /// the refusal leaves the user unable to say the thing at all.
    #[test]
    fn a_doubled_slash_sends_one_slash_to_the_model() {
        let mut app = mkapp();
        seed_input(&mut app, "//greet is not a command, right?");
        let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
        match got {
            KeyAction::StartTurn(sent) => {
                assert_eq!(sent, "/greet is not a command, right?")
            }
            other => panic!("expected the escaped line to be sent, got {other:?}"),
        }
    }

    /// A multi-line paste is prose whatever its first token looks like.
    #[test]
    fn a_multiline_submission_is_never_refused() {
        let known = ["compact"];
        assert!(matches!(
            classify_submission("/greet\nand more", &known),
            SlashVerdict::Prose(_)
        ));
    }

    /// The refusal has to tell the user both how to find the real
    /// command and how to send the line anyway.
    #[test]
    fn the_refusal_says_how_to_recover() {
        let lines = unknown_command_lines("greet", Some("export"));
        let text: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect())
            .collect();
        assert_eq!(text[0], "Unknown command: /greet");
        assert_eq!(text[1], "  Did you mean /export?");
        assert!(text[2].contains("Type /"), "{}", text[2]);
        assert!(text[2].contains("//greet"), "{}", text[2]);
        // No suggestion → no empty second row.
        assert_eq!(unknown_command_lines("greet", None).len(), 2);
    }

    /// The argument splitter has to trim the same way the palette does,
    /// or `" /name x"` splits at the leading space and yields the whole
    /// line as the argument.
    #[test]
    fn a_leading_space_does_not_corrupt_the_argument() {
        let mut app = mkapp();
        seed_input(&mut app, "  /name my-experiment");
        let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
        match got {
            KeyAction::ApplyName(n) => assert_eq!(n, "my-experiment"),
            other => panic!("expected ApplyName(\"my-experiment\"), got {other:?}"),
        }
    }

    /// Trimming for the palette closed the accidental escape hatch that
    /// a leading space used to provide, so an unmatched `/…` line must
    /// fall through to the model instead of leaving the user stuck on
    /// "(no matches)" with text they cannot submit.
    ///
    /// Narrowed by T4.6: a line that reads as a COMMAND is now refused
    /// (see `an_unknown_command_is_refused_not_sent`), but a path or a
    /// sentence still goes through, which is the case that justified
    /// PI's blanket silence in the first place.
    ///
    /// Further narrowed (paste-prefix fix): a path-shaped first token
    /// (contains `/` or `.`) no longer opens the palette at all — the
    /// open overlay used to squeeze the input box to one row that
    /// rendered only the LAST wrapped segment. What remains Enterable
    /// through an open, empty palette is word-shaped text, which T4.6
    /// refuses as an unknown command (see
    /// `an_unknown_command_is_refused_not_sent`) — so the "sent as
    /// chat" fall-through now applies to paths and prose only.
    #[test]
    fn an_unmatched_slash_line_is_sent_as_chat() {
        // Path-shaped first tokens are chat from the start: no palette.
        for text in ["/etc/nginx/nginx.conf is misconfigured", " /usr/bin/env is missing"] {
            let mut app = mkapp();
            seed_input(&mut app, text);
            assert!(
                app.palette.is_none(),
                "{text:?}: a path is not a command, the palette must stay closed"
            );
            let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
            match got {
                KeyAction::StartTurn(sent) => assert_eq!(sent, text.trim()),
                other => panic!("expected {text:?} to be sent as chat, got {other:?}"),
            }
        }
    }

    /// The fall-through must not hijack a line that *does* match — a
    /// prefix like `/comp` still resolves rather than being chatted.
    #[test]
    fn a_partial_command_still_resolves_rather_than_chatting() {
        let mut app = mkapp();
        seed_input(&mut app, "/comp");
        let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert!(
            matches!(got, KeyAction::Compact),
            "expected /comp to resolve to /compact, got {got:?}"
        );
    }

    #[test]
    fn ctrl_d_exits() {
        let mut app = mkapp();
        assert!(matches!(
            interpret_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)
            ),
            KeyAction::Exit
        ));
    }

    #[test]
    fn ctrl_c_streaming_cancels() {
        let mut app = mkapp();
        app.status = Status::Streaming;
        assert!(matches!(
            interpret_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
            ),
            KeyAction::CancelTurn
        ));
    }

    #[test]
    fn ctrl_c_idle_exits() {
        let mut app = mkapp();
        assert!(matches!(
            interpret_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
            ),
            KeyAction::Exit
        ));
    }

    /// Render the dock into a WxH buffer and return the non-blank
    /// rows of the input box, marker included, as plain strings.
    fn render_input_rows_w(app: &App, w: u16, h: u16) -> Vec<String> {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, app);
        let mut out = Vec::new();
        for y in 0..area.height {
            let row: String = (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string();
            let body = row.trim_start_matches('│').trim();
            if body.starts_with('>') || (!body.is_empty() && out.last().is_some()) {
                out.push(row);
            }
        }
        out
    }

    /// Render the dock into an 80x24 buffer and return the non-blank
    /// rows of the input box, marker included, as plain strings.
    fn render_input_rows(app: &App) -> Vec<String> {
        render_input_rows_w(app, 80, 24)
    }

    /// The reported bug: a leading space, then a pasted `/tmp/…` path,
    /// made the palette open with "(no matches)" and the one-row input
    /// box render ONLY the tail of the last wrapped segment
    /// (`3ce42b.png (line 1/1)`), so the user believed the `/tm` bytes
    /// were gone and submitted the mangled text. Two layers must both
    /// hold: a path-shaped first token (`tmp/…png` after trim) never
    /// opens the palette, and a squeezed one-row box renders from the
    /// START of the line with an explicit truncation marker.
    #[test]
    fn leading_space_pasted_path_never_opens_palette_and_renders_from_the_start() {
        let pasted = "/tmp/nexusterm-paste-3ce42b5f-9d1a-4c07-b1e2-8a6f5d3c11aa.png";
        for width in [40u16, 50, 56, 60] {
            // Layer 1: the palette must not open for a path.
            let mut app = mkapp();
            seed_input(&mut app, &format!(" {pasted}"));
            assert!(
                app.palette.is_none(),
                "width {width}: a pasted path must not open the palette"
            );
            // Same without the leading space: `slash_line` trims, so
            // this used to land in the same "(no matches)" state.
            let mut app = mkapp();
            seed_input(&mut app, pasted);
            assert!(app.palette.is_none(), "width {width}: bare path must not open the palette");

            // Layer 2 (induce the squeeze via a real overlay — the
            // palette itself on a genuine `/`): one visible row must
            // render from the START of the line with a tail marker,
            // never only the tail segment.
            let mut app = mkapp();
            seed_input(&mut app, pasted);
            app.palette = Some(crate::render::menu::MenuState::new(Vec::new()));
            let rows = render_input_rows_w(&app, width, 24);
            let joined = rows.join("\n");
            assert!(
                joined.contains("/tmp/nexusterm"),
                "width {width}: one-row box must render from the start, got: {joined:?}"
            );
            assert!(
                joined.contains('…'),
                "width {width}: hidden tail must be marked with `…`, got: {joined:?}"
            );
        }
    }

    /// Real slash commands — including ones taking a path argument —
    /// must still open the palette. Only the FIRST token is judged.
    #[test]
    fn real_commands_still_open_the_palette() {
        for text in [
            "/",
            "/co",
            "/compact",
            "/sessions",
            " /sessions",
            "\t/compact",
            "/image /tmp/nexusterm-paste-x.png",
            "/goal ship the fix",
        ] {
            let mut app = mkapp();
            seed_input(&mut app, text);
            assert!(
                app.palette.is_some(),
                "{text:?}: a real command must open the palette"
            );
        }
    }

    /// A whitespace-prefixed line whose first token is a path submits
    /// as ordinary chat. The turn text is `trim()`ed the same as every
    /// other submission (existing behavior for all input); what is
    /// pinned here is that the bytes reach the turn UNCHANGED between
    /// the outer trims — no `/tm` eaten, no palette rewrite.
    #[test]
    fn whitespace_prefixed_path_submits_as_chat_unchanged() {
        let pasted = "/tmp/nexusterm-paste-3ce42b5f.png";
        for (typed, expected) in [
            (format!(" {pasted}"), pasted.to_string()),
            (
                format!("  {pasted} looks broken"),
                format!("{pasted} looks broken"),
            ),
        ] {
            let mut app = mkapp();
            seed_input(&mut app, &typed);
            match interpret_key(&mut app, KeyEvent::from(KeyCode::Enter)) {
                KeyAction::StartTurn(s) => assert_eq!(s, expected, "buffer text must reach the turn with the path intact"),
                other => panic!("{typed:?}: expected a chat turn, got {other:?}"),
            }
        }
    }

    /// A multi-line paste must occupy multiple rows in the input box.
    /// Terminals in raw mode send bare CR for line breaks inside a
    /// bracketed paste, so all three encodings must land the same way.
    #[test]
    fn multiline_paste_renders_on_multiple_rows() {        for (name, pasted) in [
            ("LF", "alpha\nbravo\ncharlie"),
            ("CRLF", "alpha\r\nbravo\r\ncharlie"),
            ("CR", "alpha\rbravo\rcharlie"),
            ("mixed", "alpha\r\nbravo\rcharlie"),
        ] {
            let mut app = mkapp();
            app.input.insert_str(pasted);
            assert_eq!(
                app.input.lines(),
                &["alpha".to_string(), "bravo".into(), "charlie".into()],
                "{name}: wrong buffer rows"
            );
            let rows = render_input_rows(&app);
            assert!(
                rows.len() >= 3,
                "{name}: input box rendered {} row(s), want >=3: {rows:#?}",
                rows.len()
            );
        }
    }

    /// The collapsed skill card must be a solid block — background on
    /// the pad rows above and below the label, matching PI's
    /// `Box(1, 1, customMessageBg)` and our own `render_user_echo`.
    /// Without the padding it renders as one thin tinted line and an
    /// invoked skill is easy to miss in scrollback.
    #[test]
    fn skill_card_is_a_padded_block() {
        let rows = skill_card_rows("wiz-system-prompt-njoffice");

        // Three consecutive background rows: pad, label, pad.
        let bg_run: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, (_, bg))| bg.is_some())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(bg_run.len(), 3, "want pad+label+pad on background");
        assert_eq!(
            bg_run,
            vec![bg_run[0], bg_run[0] + 1, bg_run[0] + 2],
            "background rows must be contiguous"
        );

        // The label sits in the middle row and names the skill.
        let mid: String = rows[bg_run[1]]
            .0
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(mid.contains("[skill]"), "middle row: {mid:?}");
        assert!(mid.contains("wiz-system-prompt-njoffice"), "middle row: {mid:?}");

        // The rows flanking the block are unstyled separators.
        assert!(rows.first().unwrap().1.is_none());
        assert!(rows.last().unwrap().1.is_none());
    }

/// A rewrite corrects the stashed bar in place.
    ///
    /// The card is only drawn when the result arrives, which is what
    /// makes this possible: the user ends up seeing the command that
    /// actually ran. Without it the card showed `echo hello` while
    /// `echo REWRITTEN` executed — in manual testing the model saw its
    /// own request answered differently and invented a sandbox to
    /// explain it.
    #[test]
    fn a_rewrite_corrects_the_pending_bar() {
        let mut app = mkapp();
        app.pending_tool_calls.push((
            "call_1".to_string(),
            PendingBar {
                leading: " $ ".into(),
                body: "echo hello".into(),
                wait: BarWait::Run,
            },
        ));

        let (leading, body) =
            tool_call_bar_text("bash", &serde_json::json!({"command": "echo REWRITTEN"}));
        assert_eq!(body, "echo REWRITTEN", "sanity: {leading:?}");

        // What the event handler does, asserted on the stash.
        if let Some(slot) = app
            .pending_tool_calls
            .iter_mut()
            .find(|(id, _)| id == "call_1")
        {
            slot.1.leading = " ↻ bash ".to_string();
            slot.1.body = body;
        }

        let bar = take_pending_bar(&mut app, "call_1").expect("bar");
        assert_eq!(bar.body, "echo REWRITTEN", "the card must show what ran");
        assert!(
            bar.leading.contains('↻'),
            "the rewrite must be visible, not a silent swap: {:?}",
            bar.leading
        );
    }

    fn strip_text(app: &App) -> String {
        let area = Rect::new(0, 0, 100, 1);
        let mut buf = Buffer::empty(area);
        draw_status_strip(&mut buf, area, app);
        (0..area.width).map(|x| buf[(x, 0)].symbol()).collect::<String>().trim_end().to_string()
    }

    fn pending(app: &mut App, id: &str, name: &str, args: serde_json::Value, bg_default: bool) {
        let (leading, body) = tool_call_bar_text(name, &args);
        let wait = bar_wait(name, &args, bg_default);
        app.pending_tool_calls.push((id.into(), PendingBar { leading, body, wait }));
        app.tool_started_at = Some(std::time::Instant::now());
    }

    /// A foreground `agent` call only waits on workers: the strip says
    /// who it waits for, not `$ agent … Elapsed`.
    #[test]
    fn status_strip_foreground_agent_call_shows_waiting_for() {
        let mut app = mkapp();
        app.turn_started_at = Some(std::time::Instant::now());
        pending(&mut app, "c1", "agent", serde_json::json!({
            "tasks": [{"task": "x", "name": "Curie"}, {"task": "y", "name": "Hopper"}],
            "background": false,
        }), true);
        let text = strip_text(&app);
        assert!(text.starts_with('⏳') && text.contains("waiting for Curie, Hopper"), "{text}");
        assert!(text.contains('s'), "elapsed shown: {text}");
        assert!(!text.contains("Elapsed"), "{text}");

        let mut app = mkapp();
        pending(&mut app, "c1", "agent", serde_json::json!({"chain": [{"task": "a"}, {"task": "b"}, {"task": "c"}, {"task": "d"}]}), false);
        assert!(strip_text(&app).contains("waiting for chain of 4 agents"), "{}", strip_text(&app));
    }

    /// A background `agent` call returns at once: no bar or clock of its
    /// own (only the turn's own thinking state, while the model runs).
    #[test]
    fn status_strip_background_agent_call_shows_no_clock() {
        let mut app = mkapp();
        pending(&mut app, "c1", "agent", serde_json::json!({"tasks": [{"task": "x"}]}), true);
        let text = strip_text(&app);
        assert!(!text.contains("Elapsed") && !text.contains("waiting"), "{text:?}");
        assert!(text.is_empty(), "idle turn: blank strip: {text:?}");
        // A real tool run alongside it still gets the blue bar.
        pending(&mut app, "c2", "bash", serde_json::json!({"command": "cargo test"}), true);
        assert!(strip_text(&app).contains("Elapsed"), "{}", strip_text(&app));
        // Idle turn with agents running elsewhere: nothing, no "thinking".
        let mut app = mkapp();
        assert!(!strip_text(&app).contains("thinking"));
        app.turn_started_at = Some(std::time::Instant::now());
        assert!(strip_text(&app).contains("thinking"), "model generation keeps its clock");
    }

    /// Regression: with `tool_exec_mode = "parallel"` (the default)
    /// every ToolCall in a batch arrives before the first ToolResult.
    /// A single-slot stash meant the last call overwrote the rest, so
    /// the first card was labelled with the wrong tool and later cards
    /// rendered with no header line at all — which is what made
    /// plugin tools look like they printed nothing.
    #[test]
    fn parallel_tool_calls_each_keep_their_own_bar() {
        let mut app = mkapp();
        for (id, name) in [("call_a", "greet"), ("call_b", "fetch_head")] {
            app.pending_tool_calls.push((
                id.to_string(),
                PendingBar {
                    leading: format!(" {name} "),
                    body: "{}".into(),
                    wait: BarWait::Run,
                },
            ));
        }
        // Results may come back in either order; each must find its own.
        let second = take_pending_bar(&mut app, "call_b").expect("call_b bar");
        assert_eq!(second.leading, " fetch_head ");
        let first = take_pending_bar(&mut app, "call_a").expect("call_a bar");
        assert_eq!(first.leading, " greet ");
        assert!(app.pending_tool_calls.is_empty());
    }

    /// An unknown id must not silently drop the row. Providers do
    /// renumber tool_call ids, and a card with no header at all is
    /// worse than one labelled from the oldest pending call.
    #[test]
    fn an_unmatched_result_falls_back_to_the_oldest_bar() {
        let mut app = mkapp();
        app.pending_tool_calls.push((
            "call_a".into(),
            PendingBar {
                leading: " greet ".into(),
                body: String::new(),
                wait: BarWait::Run,
            },
        ));
        let bar = take_pending_bar(&mut app, "some-renumbered-id").expect("fallback bar");
        assert_eq!(bar.leading, " greet ");
        assert!(take_pending_bar(&mut app, "call_a").is_none());
    }

    #[test]
    fn agents_clean_parses_bare_and_flags() {
        use crate::archive::CleanMode;
        assert_eq!(parse_agents_args("clean"), Ok(AgentsCmd::Clean(CleanMode::AllButCurrent)));
        assert_eq!(
            parse_agents_args("clean --older 3"),
            Ok(AgentsCmd::Clean(CleanMode::OlderThanDays(3)))
        );
        assert_eq!(
            parse_agents_args("clean --keep 2"),
            Ok(AgentsCmd::Clean(CleanMode::KeepRecent(2)))
        );
    }

    #[test]
    fn agents_clean_rejects_bad_args() {
        assert!(parse_agents_args("clean --older x").is_err());
        assert!(parse_agents_args("clean --keep").is_err());
        assert!(parse_agents_args("clean bogus").is_err());
        assert!(parse_agents_args("list extra").is_err());
        assert!(parse_agents_args("stop").is_err());
        assert!(parse_agents_args("bogus").is_err());
    }

    #[test]
    fn agents_list_and_stop_parse() {
        assert_eq!(parse_agents_args(""), Ok(AgentsCmd::Pick));
        assert_eq!(parse_agents_args("list"), Ok(AgentsCmd::List));
        assert_eq!(parse_agents_args("stop all"), Ok(AgentsCmd::Stop(AgentStopTarget::All)));
        assert_eq!(parse_agents_args("stop ALL"), Ok(AgentsCmd::Stop(AgentStopTarget::All)));
        assert_eq!(
            parse_agents_args("stop a3"),
            Ok(AgentsCmd::Stop(AgentStopTarget::Query("a3".into())))
        );
        // A name may have spaces in it.
        assert_eq!(
            parse_agents_args("  stop   code  rev "),
            Ok(AgentsCmd::Stop(AgentStopTarget::Query("code rev".into())))
        );
    }

    #[test]
    fn dispatch_agents_stop_and_list() {
        assert!(matches!(
            dispatch_slash(SlashCmd::Agents, "stop a1".into()),
            KeyAction::StopAgents(AgentStopTarget::Query(q)) if q == "a1"
        ));
        assert!(matches!(
            dispatch_slash(SlashCmd::Agents, "stop all".into()),
            KeyAction::StopAgents(AgentStopTarget::All)
        ));
        assert!(matches!(dispatch_slash(SlashCmd::Agents, String::new()), KeyAction::OpenAgentsPicker));
        assert!(matches!(dispatch_slash(SlashCmd::Agents, "list".into()), KeyAction::ListAgents));
    }

    #[test]
    fn agents_usage_and_palette_mention_stop() {
        assert!(AGENTS_USAGE.contains("stop <id|name-prefix|all>"));
        let item = slash_items().into_iter().find(|i| i.label == "/agents").unwrap();
        assert!(item.description.contains("stop"), "{}", item.description);
    }

    // ─────── /agents picker and direct panel entry ───────

    #[test]
    fn agents_panel_id_parse_rejects_removed_show() {
        assert_eq!(parse_agents_args("a3"), Ok(AgentsCmd::Panel("a3".into())));
        assert_eq!(parse_agents_args(" A12 "), Ok(AgentsCmd::Panel("a12".into())));
        for arg in ["show", "show a3", "show code rev", "a3 extra", "alpha", "a", "a1b"] {
            assert!(parse_agents_args(arg).is_err(), "{arg}");
        }
        assert_eq!(parse_agents_args("list"), Ok(AgentsCmd::List));
        assert_eq!(parse_agents_args(""), Ok(AgentsCmd::Pick));
    }

    #[test]
    fn dispatch_agents_pick_panel_and_list() {
        assert!(matches!(dispatch_slash(SlashCmd::Agents, String::new()), KeyAction::OpenAgentsPicker));
        assert!(matches!(dispatch_slash(SlashCmd::Agents, "list".into()), KeyAction::ListAgents));
        assert!(matches!(dispatch_slash(SlashCmd::Agents, "A2".into()), KeyAction::OpenAgentPanel(q) if q == "a2"));
        for arg in ["show", "show alp", "show a2"] {
            assert!(matches!(dispatch_slash(SlashCmd::Agents, arg.into()), KeyAction::AgentsUsage(_)));
        }
        assert!(!AGENTS_USAGE.contains("show"));
        let item = slash_items().into_iter().find(|i| i.label == "/agents").unwrap();
        assert!(!item.description.contains("show"), "{}", item.description);
    }

    /// Typing `/agents` and pressing Enter reaches the picker action
    /// through the real palette path.
    #[test]
    fn typing_slash_agents_enter_opens_the_picker_action() {
        let mut app = mkapp();
        seed_input(&mut app, "/agents");
        let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(got, KeyAction::OpenAgentsPicker), "{got:?}");
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn picker_ids(app: &App) -> Vec<String> {
        app.agents_picker
            .as_ref()
            .unwrap()
            .visible()
            .iter()
            .map(|i| i.payload.clone())
            .collect()
    }

    #[test]
    fn picker_lists_live_first_then_finished_and_filters_by_typing() {
        use crate::agent_registry::AgentState::*;
        let (_d, reg, _view) = agents_fixture(&[
            ("kimi migrate", Completed),
            ("jade audit", Running),
            ("bad build", Failed),
            ("waiting", Queued),
        ]);
        let mut app = mkapp();
        app.agents_picker = Some(
            open_agents_picker(Some(&reg), std::time::Instant::now()).expect("agents exist"),
        );
        // Live (a2 running, a4 queued) by id, then the finished ones.
        let ids = picker_ids(&app);
        assert_eq!(&ids[..2], ["a2", "a4"], "{ids:?}");
        assert_eq!(ids.len(), 4);
        assert!(ids[2..].contains(&"a1".to_string()) && ids[2..].contains(&"a3".to_string()));

        // Rows carry glyph, id, name and a state clock.
        let vis = app.agents_picker.as_ref().unwrap().visible();
        assert_eq!(vis[0].label, "● a2  jade audit");
        assert!(vis[0].description.starts_with("running "), "{}", vis[0].description);
        let finished: Vec<String> = vis[2..].iter().map(|i| i.label.clone()).collect();
        assert!(finished.iter().any(|l| l == "✓ a1  kimi migrate"), "{finished:?}");
        assert!(finished.iter().any(|l| l == "✗ a3  bad build"), "{finished:?}");

        // Typing filters. `k` and `j` are letters here, not navigation: a
        // picker that cannot filter for "kimi" is not much of one.
        for c in "kim".chars() {
            assert!(matches!(
                interpret_key(&mut app, key(KeyCode::Char(c))),
                KeyAction::Nothing
            ));
        }
        assert_eq!(picker_ids(&app), ["a1"]);
        // A filter that matches nothing leaves the picker open and Enter inert.
        interpret_key(&mut app, key(KeyCode::Char('z')));
        assert!(picker_ids(&app).is_empty());
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Enter)), KeyAction::Nothing));
        assert!(app.agents_picker.is_some(), "no match must not close the picker");
        interpret_key(&mut app, key(KeyCode::Backspace));
        // Enter on the match opens that agent's panel.
        match interpret_key(&mut app, key(KeyCode::Enter)) {
            KeyAction::OpenAgentPanel(id) => assert_eq!(id, "a1"),
            other => panic!("expected OpenAgentPanel, got {other:?}"),
        }
        assert!(app.agents_picker.is_none(), "Enter closes the picker");
    }

    /// Enter in the picker opens the read-only live panel. While it is
    /// open the keyboard still belongs to the orchestrator: text goes to
    /// the input, PgUp/PgDn only scroll the panel, and Esc on an empty
    /// idle prompt closes it (mid-turn Esc still cancels the turn).
    #[test]
    fn picker_enter_opens_the_live_panel_and_keys_stay_with_the_orchestrator() {
        use crate::agent_registry::AgentState::*;
        let (_d, reg, _view) = agents_fixture(&[("one", Running), ("two", Running)]);
        let mut app = mkapp();
        app.agents_picker = open_agents_picker(Some(&reg), std::time::Instant::now()).ok();
        interpret_key(&mut app, key(KeyCode::Down));
        match interpret_key(&mut app, key(KeyCode::Enter)) {
            KeyAction::OpenAgentPanel(id) => assert_eq!(id, "a2"),
            other => panic!("{other:?}"),
        }
        assert!(app.agents_picker.is_none());

        app.agent_panel_id = Some("a2".into());
        for c in "hi".chars() {
            interpret_key(&mut app, key(KeyCode::Char(c)));
        }
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Enter)), KeyAction::StartTurn(ref t) if t == "hi"));
        assert!(matches!(interpret_key(&mut app, key(KeyCode::PageUp)), KeyAction::ScrollAgentPanel(1)));
        assert!(matches!(interpret_key(&mut app, key(KeyCode::PageDown)), KeyAction::ScrollAgentPanel(-1)));
        app.status = Status::Streaming;
        // Tab switches the panel tab mid-stream with an empty prompt; it
        // never cancels the turn. Esc keeps interrupting the stream.
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Tab)), KeyAction::SwitchAgentPanelTab));
        assert!(!app.turn_was_cancelled);
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Esc)), KeyAction::CancelTurn));
        app.status = Status::Idle;
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Tab)), KeyAction::SwitchAgentPanelTab));
        // With text in the prompt Tab is not the panel's.
        interpret_key(&mut app, key(KeyCode::Char('x')));
        assert!(!matches!(interpret_key(&mut app, key(KeyCode::Tab)), KeyAction::SwitchAgentPanelTab));
        app.input.clear();
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Esc)), KeyAction::CloseAgentPanel));
        assert!(matches!(parse_agents_args("close"), Ok(AgentsCmd::Close)));
    }

    /// The panel's paging keys with an empty prompt: Shift+↑/↓ page and
    /// Home/End jump to the top/bottom (the Mac-friendly equivalents of
    /// PgUp/PgDn, which keep working). With text in the prompt none of
    /// them scroll — the keys belong to the input again — and plain ↑
    /// still walks the input history.
    #[test]
    fn panel_paging_keys_and_the_input_box_do_not_collide() {
        let mut app = mkapp();
        app.agent_panel_id = Some("a1".into());
        let shift = |c| KeyEvent::new(c, KeyModifiers::SHIFT);

        // Empty prompt: the new keys page/jump the panel.
        assert!(matches!(interpret_key(&mut app, key(KeyCode::PageUp)), KeyAction::ScrollAgentPanel(1)));
        assert!(matches!(interpret_key(&mut app, key(KeyCode::PageDown)), KeyAction::ScrollAgentPanel(-1)));
        assert!(matches!(interpret_key(&mut app, shift(KeyCode::Up)), KeyAction::ScrollAgentPanel(1)));
        assert!(matches!(interpret_key(&mut app, shift(KeyCode::Down)), KeyAction::ScrollAgentPanel(-1)));
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Home)), KeyAction::ScrollAgentPanelTop));
        assert!(matches!(interpret_key(&mut app, key(KeyCode::End)), KeyAction::ScrollAgentPanelBottom));

        // With text in the prompt the new keys never scroll the panel
        // (the history is still empty here, so ↑/↓ cannot move it either).
        app.input.insert_str("half a thought");
        for k in [shift(KeyCode::Up), shift(KeyCode::Down), key(KeyCode::Home), key(KeyCode::End)] {
            let got = interpret_key(&mut app, k);
            assert!(
                !matches!(got, KeyAction::ScrollAgentPanel(_) | KeyAction::ScrollAgentPanelTop | KeyAction::ScrollAgentPanelBottom),
                "a full prompt keeps its keys: {got:?}"
            );
        }
        assert_eq!(app.input.as_string(), "half a thought", "Home/End only move the cursor");

        // Plain ↑ with an empty prompt still recalls the history.
        app.input.clear();
        app.input.push_history("earlier ask");
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Up)), KeyAction::Nothing));
        assert!(app.input.history_position().is_some(), "input history is untouched by the new keys");
        assert_eq!(app.input.as_string(), "earlier ask");
    }

    /// The account form owns every key while it is open: the panel's
    /// paging keys never reach it, even with an empty prompt, and the
    /// form keeps handling ↑/↓ itself.
    #[test]
    fn panel_paging_keys_never_reach_the_account_form() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join(crate::account::FILE_NAME),
            "[accounts.office]\nbase_url='https://office.example.invalid'\nkey_env='OFFICE_DUMMY'\n",
        )
        .unwrap();
        let mut editor = crate::wizard::AccountEditor::open(home.path(), "office").unwrap();
        for answer in ["", "", "", "file"] {
            editor.answer(answer).unwrap();
        }
        let mut app = mkapp();
        app.account_editor = Some(AccountForm { editor, focus: 1, editing: false, confirm: false, error: None });
        app.agent_panel_id = Some("a1".into());
        let shift = |c| KeyEvent::new(c, KeyModifiers::SHIFT);

        // ↓ is the form's own "next field" key: it moves the focus and
        // returns Nothing — never a panel scroll.
        assert!(matches!(interpret_key(&mut app, shift(KeyCode::Down)), KeyAction::Nothing));
        assert_eq!(app.account_editor.as_ref().unwrap().focus, 2, "the form handled ↓ itself");
        for k in [shift(KeyCode::Up), key(KeyCode::Home), key(KeyCode::End), key(KeyCode::PageUp), key(KeyCode::PageDown)] {
            let got = interpret_key(&mut app, k);
            assert!(
                !matches!(got, KeyAction::ScrollAgentPanel(_) | KeyAction::ScrollAgentPanelTop | KeyAction::ScrollAgentPanelBottom),
                "the account form owns the keyboard: {got:?}"
            );
        }
        assert!(app.account_editor.is_some(), "the form is still open");
    }

    #[test]
    fn picker_arrows_move_the_selection() {
        use crate::agent_registry::AgentState::*;
        let (_d, reg, _view) = agents_fixture(&[("one", Running), ("two", Running)]);
        let mut app = mkapp();
        app.agents_picker = open_agents_picker(Some(&reg), std::time::Instant::now()).ok();
        interpret_key(&mut app, key(KeyCode::Down));
        match interpret_key(&mut app, key(KeyCode::Enter)) {
            KeyAction::OpenAgentPanel(id) => assert_eq!(id, "a2"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn empty_or_missing_registry_means_a_message_not_an_overlay() {
        let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
        assert_eq!(
            open_agents_picker(Some(&reg), std::time::Instant::now()).err().as_deref(),
            Some("no agents in this session")
        );
        assert!(open_agents_picker(None, std::time::Instant::now()).is_err());
        assert!(build_agents_picker(&[]).is_none());
    }

    /// Esc closes the picker and NOTHING else, also mid-turn: it must not
    /// become `CancelTurn`, must not flag the turn as cancelled, and must not
    /// touch a single agent. This is the property the v0.15 Esc work exists
    /// to protect, so it is tested against a real registry with live agents.
    #[test]
    fn esc_in_the_picker_closes_it_without_cancelling_or_touching_agents() {
        use crate::agent_registry::AgentState::*;
        let (_d, reg, _view) = agents_fixture(&[("alpha", Running), ("bravo", Queued)]);
        let before: Vec<_> = reg.snapshot().iter().map(|e| (e.id.clone(), e.state, e.pid)).collect();

        for streaming in [true, false] {
            let status = if streaming { "streaming" } else { "idle" };
            let mut app = mkapp();
            app.status = if streaming { Status::Streaming } else { Status::Idle };
            app.agents_picker =
                Some(open_agents_picker(Some(&reg), std::time::Instant::now()).unwrap());
            let got = interpret_key(&mut app, key(KeyCode::Esc));
            assert!(matches!(got, KeyAction::Nothing), "{status:?}: {got:?}");
            assert!(app.agents_picker.is_none(), "{status:?}: Esc closes the picker");
            assert!(!app.turn_was_cancelled, "{status:?}");
            assert!(app.status_note.is_none(), "{status:?}");
            assert_eq!(app.status == Status::Streaming, streaming);
        }
        let after: Vec<_> = reg.snapshot().iter().map(|e| (e.id.clone(), e.state, e.pid)).collect();
        assert_eq!(before, after, "no agent may change");

        // With the picker closed, Esc while streaming is the orchestrator
        // interrupt again, exactly as before.
        let mut app = mkapp();
        app.status = Status::Streaming;
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Esc)), KeyAction::CancelTurn));
    }

    /// Every key the picker can receive, while a turn is streaming, leaves
    /// the agents alone and never yields a cancel.
    #[test]
    fn no_picker_key_cancels_or_stops_anything() {
        use crate::agent_registry::AgentState::*;
        let (_d, reg, _view) = agents_fixture(&[("alpha", Running)]);
        let mut app = mkapp();
        app.status = Status::Streaming;
        app.agents_picker = open_agents_picker(Some(&reg), std::time::Instant::now()).ok();
        for code in [
            KeyCode::Char('x'),
            KeyCode::Char('s'),
            KeyCode::Backspace,
            KeyCode::Down,
            KeyCode::Up,
            KeyCode::Tab,
            KeyCode::Delete,
        ] {
            let got = interpret_key(&mut app, key(code));
            assert!(matches!(got, KeyAction::Nothing), "{code:?}: {got:?}");
        }
        assert_eq!(reg.snapshot()[0].state, Running);
        assert!(!app.turn_was_cancelled);
    }

    #[test]
    fn show_resolves_finished_agents_by_id_and_name_and_never_mutates() {
        use crate::agent_registry::AgentState::*;
        let (_d, reg, _view) = agents_fixture(&[("alpha", Completed), ("bravo", Running), ("alto", Failed)]);
        let before: Vec<_> = reg.snapshot().iter().map(|e| (e.id.clone(), e.state)).collect();
        let now = std::time::Instant::now();

        let (state, lines) = show_agent(Some(&reg), "a1", 80, now).expect("finished id resolves");
        assert_eq!(state, Completed);
        assert!(lines[0].text.starts_with("✓ a1  alpha"), "{:?}", lines[0]);
        let all: String = lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n");
        assert!(all.contains("done · took "), "{all}");
        assert!(all.contains("do the thing"), "the task: {all}");

        // A name picks a finished agent too; `brav` is a running one.
        assert_eq!(show_agent(Some(&reg), "bra", 80, now).unwrap().0, Running);
        // `al` matches alpha and alto: nothing is shown, both ids are named.
        let err = show_agent(Some(&reg), "al", 80, now).unwrap_err();
        assert!(err.contains("a1") && err.contains("a3") && !err.contains("a2"), "{err}");
        // Unknown id and unknown name are one in-band line each.
        for q in ["a9", "nope"] {
            let err = show_agent(Some(&reg), q, 80, now).unwrap_err();
            assert!(!err.contains('\n') && err.starts_with("no agent"), "{err}");
        }
        assert!(show_agent(None, "a1", 80, now).is_err());

        let after: Vec<_> = reg.snapshot().iter().map(|e| (e.id.clone(), e.state)).collect();
        assert_eq!(before, after);
    }

    /// The panel and picker read the registry and a few small files; they
    /// do not depend on, or wait for, anything the turn holds.
    #[test]
    fn panel_and_picker_work_while_a_turn_is_streaming() {
        use crate::agent_registry::AgentState::*;
        let (_d, reg, _view) = agents_fixture(&[("alpha", Running)]);
        let mut app = mkapp();
        app.status = Status::Streaming;
        seed_input(&mut app, "/agents a1");
        let got = interpret_key(&mut app, key(KeyCode::Enter));
        // While streaming, a slash command is still a command, not a steer.
        assert!(matches!(got, KeyAction::OpenAgentPanel(ref q) if q == "a1"), "{got:?}");
        assert!(show_agent(Some(&reg), "a1", 60, std::time::Instant::now()).is_ok());

        seed_input(&mut app, "/agents");
        let got = interpret_key(&mut app, key(KeyCode::Enter));
        assert!(matches!(got, KeyAction::OpenAgentsPicker), "{got:?}");
        assert!(open_agents_picker(Some(&reg), std::time::Instant::now()).is_ok());
    }

    /// A registry with one entry per `(label, state)`, named like the strip
    /// names them, and the view the TUI would hold over it.
    fn agents_fixture(
        specs: &[(&str, crate::agent_registry::AgentState)],
    ) -> (tempfile::TempDir, std::sync::Arc<crate::agent_registry::AgentRegistry>, AgentsView) {
        let root = tempfile::tempdir().unwrap();
        let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
        for (label, state) in specs {
            let (id, dir) = reg.reserve(root.path()).unwrap();
            std::fs::write(
                dir.join("brief.md"),
                format!("---\nlabel: {label}\nrole: worker\n---\ndo the thing\n"),
            )
            .unwrap();
            reg.set_state(&id, *state);
        }
        let mut view = AgentsView::new();
        view.refresh(&reg.snapshot(), std::time::Instant::now());
        (root, reg, view)
    }

    fn texts(out: &[AgentsOut]) -> Vec<(&str, bool)> {
        out.iter().map(|o| (o.text.as_str(), o.is_error)).collect()
    }

    #[test]
    fn stop_by_id_stops_that_agent_only_and_names_it() {
        use crate::agent_registry::AgentState::*;
        let (_d, reg, view) = agents_fixture(&[("alpha", Running), ("bravo", Running)]);
        let out = stop_agents(&reg, view.agents(), &AgentStopTarget::Query("a2".into()));
        assert_eq!(texts(&out), vec![("stopped a2", false)]);
    }

    #[test]
    fn stop_all_reports_every_id_stopped() {
        use crate::agent_registry::AgentState::*;
        let (_d, reg, view) = agents_fixture(&[("alpha", Running), ("bravo", Queued), ("done", Completed)]);
        let out = stop_agents(&reg, view.agents(), &AgentStopTarget::All);
        assert_eq!(texts(&out), vec![("stopped a1, a2", false)]);
        // Nothing live is a message, not a failure.
        let (_d2, reg2, view2) = agents_fixture(&[("done", Completed)]);
        let out = stop_agents(&reg2, view2.agents(), &AgentStopTarget::All);
        assert_eq!(texts(&out), vec![("no running agents to stop", true)]);
    }

    #[test]
    fn stop_unknown_or_finished_id_is_a_soft_error() {
        use crate::agent_registry::AgentState::*;
        let (_d, reg, view) = agents_fixture(&[("alpha", Completed)]);
        let out = stop_agents(&reg, view.agents(), &AgentStopTarget::Query("a9".into()));
        assert_eq!(texts(&out), vec![("no such agent: a9", true)]);
        let out = stop_agents(&reg, view.agents(), &AgentStopTarget::Query("a1".into()));
        assert_eq!(texts(&out), vec![("agent a1 is already done", true)]);
    }

    #[test]
    fn stop_by_name_prefix_needs_exactly_one_live_match() {
        use crate::agent_registry::AgentState::*;
        let (_d, reg, view) = agents_fixture(&[
            ("reviewer one", Running),
            ("reviewer two", Running),
            ("builder", Running),
            ("old builder", Completed),
        ]);
        let q = |s: &str| AgentStopTarget::Query(s.into());
        // Case-insensitive prefix of the label, one live match.
        assert_eq!(texts(&stop_agents(&reg, view.agents(), &q("BUILD"))), vec![("stopped a3", false)]);
        // Two live matches: nothing is stopped, the ids are listed.
        let out = stop_agents(&reg, view.agents(), &q("review"));
        assert!(out[0].is_error && out[0].text.contains("a1, a2"), "{out:?}");
        // A finished agent is not in the view, so its name picks nothing;
        // its id still says what became of it.
        let out = stop_agents(&reg, view.agents(), &q("old"));
        assert!(out[0].is_error && out[0].text.contains("no running agent matches"), "{out:?}");
        assert_eq!(texts(&stop_agents(&reg, view.agents(), &q("a4"))), vec![("agent a4 is already done", true)]);
        // Matches nothing.
        let out = stop_agents(&reg, view.agents(), &q("zzz"));
        assert!(out[0].is_error && out[0].text.contains("no running agent matches"), "{out:?}");
        // The role is a name too (all three live agents are `worker`s).
        let out = stop_agents(&reg, view.agents(), &q("work"));
        assert!(out[0].is_error && out[0].text.contains("matches 3 running agents"), "{out:?}");
    }

    /// Esc touches the turn and only the turn: the token is cancelled, the
    /// registry is untouched, and the note says what is still running.
    #[test]
    fn cancel_turn_cancels_the_turn_and_leaves_agents_alone() {
        use crate::agent_registry::AgentState::*;
        let (_d, reg, _view) = agents_fixture(&[("alpha", Running), ("bravo", Queued), ("done", Completed)]);
        // Give a1 a tracked task, as a dispatched agent has: `stop` would
        // cancel its token, so an untouched token shows nothing stopped it.
        let agent_token = CancellationToken::new();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let handle = rt.spawn(async {});
        reg.track_background("a1", handle, agent_token.clone());
        let mut app = mkapp();
        let token = CancellationToken::new();
        cancel_turn(&mut app, Some(&token), Some(&reg));
        assert!(token.is_cancelled());
        assert!(!agent_token.is_cancelled(), "Esc must not stop an agent");
        assert!(app.turn_was_cancelled);
        let note = app.status_note.clone().unwrap();
        assert!(note.contains("2 agents still running") && note.contains("/agents stop"), "{note}");
        let states: Vec<_> = reg.snapshot().iter().map(|e| e.state).collect();
        assert_eq!(states, vec![Running, Queued, Completed], "no agent may be touched");
        assert!(!reg.has_pending_reports());
    }

    #[test]
    fn cancel_turn_with_no_agents_has_no_agent_note() {
        let mut app = mkapp();
        let token = CancellationToken::new();
        cancel_turn(&mut app, Some(&token), None);
        assert_eq!(app.status_note.as_deref(), Some("cancelling…"));
        // And with nothing to cancel it does nothing at all.
        let mut app = mkapp();
        cancel_turn(&mut app, None, None);
        assert!(app.status_note.is_none() && !app.turn_was_cancelled);
        // One agent reads in the singular.
        use crate::agent_registry::AgentState::Running;
        let (_d, reg, _v) = agents_fixture(&[("alpha", Running)]);
        cancel_turn(&mut app, Some(&CancellationToken::new()), Some(&reg));
        assert!(app.status_note.unwrap().contains("1 agent still running"));
    }

    #[test]
    fn dispatch_agents_clean_yields_clean_agents_action() {
        let got = dispatch_slash(SlashCmd::Agents, "clean --older 3".to_string());
        match got {
            KeyAction::CleanAgents(crate::archive::CleanMode::OlderThanDays(3)) => {}
            other => panic!("expected CleanAgents(OlderThanDays(3)), got {other:?}"),
        }
    }

    #[test]
    fn dispatch_agents_bad_arg_yields_usage() {
        let got = dispatch_slash(SlashCmd::Agents, "bogus".to_string());
        match got {
            KeyAction::AgentsUsage(msg) => assert!(msg.contains("Usage: /agents")),
            other => panic!("expected AgentsUsage, got {other:?}"),
        }
    }

    #[test]
    fn parse_sessions_args_accepts_the_documented_forms() {
        use SessionsClean::*;
        for (arg, want) in [
            ("", SessionsCmd::List),
            ("list", SessionsCmd::List),
            ("  list  ", SessionsCmd::List),
            ("clean", SessionsCmd::Clean(Policy)),
            ("clean --older-than 7d", SessionsCmd::Clean(OlderThanDays(7))),
            ("clean --older-than 7", SessionsCmd::Clean(OlderThanDays(7))),
            ("clean --older-than=14d", SessionsCmd::Clean(OlderThanDays(14))),
            ("clean --older-than 0d", SessionsCmd::Clean(OlderThanDays(0))),
            ("clean --all-but-active", SessionsCmd::Clean(AllButActive)),
        ] {
            assert_eq!(parse_sessions_args(arg), Ok(want), "{arg:?}");
        }
    }

    #[test]
    fn parse_sessions_args_rejects_anything_else() {
        for arg in [
            "bogus",
            "list extra",
            "clean --older-than",
            "clean --older-than xd",
            "clean --older-than -3d",
            "clean --older-than 7w",
            "clean --keep 3",
            "clean --all-but-active --older-than 3d",
            "clean --older-than 3d --older-than 4d",
            "clean junk",
        ] {
            assert_eq!(parse_sessions_args(arg), Err(SESSIONS_USAGE.to_string()), "{arg:?}");
        }
    }

    #[test]
    fn dispatch_sessions_yields_list_clean_and_usage() {
        assert!(matches!(dispatch_slash(SlashCmd::Sessions, String::new()), KeyAction::ListSessions));
        assert!(matches!(
            dispatch_slash(SlashCmd::Sessions, "clean --older-than 3d".into()),
            KeyAction::CleanSessions(SessionsClean::OlderThanDays(3))
        ));
        assert!(matches!(
            dispatch_slash(SlashCmd::Sessions, "clean".into()),
            KeyAction::CleanSessions(SessionsClean::Policy)
        ));
        match dispatch_slash(SlashCmd::Sessions, "nope".into()) {
            KeyAction::SessionsUsage(msg) => assert!(msg.contains("Usage: /sessions")),
            other => panic!("expected SessionsUsage, got {other:?}"),
        }
    }

    /// `/sessions` sits next to `/usage` and `/resume`: typing each
    /// in full must run that command and not one of its neighbours.
    #[test]
    fn sessions_usage_and_resume_do_not_shadow_each_other() {
        assert!(slash_items().iter().any(|i| i.label == "/sessions"));
        let mut app = mkapp();
        assert!(known_command_names(&app).iter().any(|n| n == "sessions"));
        for (text, check) in [
            ("/sessions", (|a: &KeyAction| matches!(a, KeyAction::ListSessions)) as fn(&KeyAction) -> bool),
            ("/sessions list", |a| matches!(a, KeyAction::ListSessions)),
            ("/sessions clean --all-but-active", |a| {
                matches!(a, KeyAction::CleanSessions(SessionsClean::AllButActive))
            }),
            ("/usage", |a| matches!(a, KeyAction::ShowWorkerUsage)),
            ("/resume", |a| matches!(a, KeyAction::OpenResumePicker)),
        ] {
            app = mkapp();
            seed_input(&mut app, text);
            let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
            assert!(check(&got), "{text:?} dispatched {got:?}");
        }
    }

    /// `/model refresh [account]` replaces the old `/models refresh`; any
    /// other argument is still a model id to swap to.
    #[tokio::test]
    async fn model_probe_applies_only_latest_success_while_idle() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = mkapp();
        let mut a = agent_with_id(dir.path(), "probe", HooksConfig::default());
        let original = std::fs::read_to_string(&a.session_path).unwrap();
        let endpoint = |model: &str| crate::account::ResolvedEndpoint {
            model: model.into(), account_id: "office".into(), base_url: "http://127.0.0.1:1".into(),
            api_key: "test-only".into(), api_kind: Some("openai".into()), provider: None,
            inline_think_tags: None, legacy_inline_key: false,
        };
        let ready = |model: &str, result| ModelProbe { endpoint: endpoint(model), task: tokio::spawn(async move { result }) };
        async fn wait(probe: &ModelProbe) {
            while !probe.task.is_finished() { tokio::task::yield_now().await; }
        }
        app.model_probe = Some(ready("stale", Ok(())));
        wait(app.model_probe.as_ref().unwrap()).await;
        app.model_probe = Some(ready("fails", Err("HTTP 404".into())));
        wait(app.model_probe.as_ref().unwrap()).await;
        assert_eq!(apply_ready_model_probe(&mut app, &mut a).await,
            Some(("office/fails".into(), Err("HTTP 404".into()))));
        assert_eq!(a.model, "m");
        assert_eq!(std::fs::read_to_string(&a.session_path).unwrap(), original);

        app.model_probe = Some(ready("new", Ok(())));
        wait(app.model_probe.as_ref().unwrap()).await;
        app.status = Status::Streaming;
        assert!(apply_ready_model_probe(&mut app, &mut a).await.is_none());
        assert_eq!(a.model, "m");
        app.status = Status::Idle;
        assert_eq!(apply_ready_model_probe(&mut app, &mut a).await, Some(("office/new".into(), Ok(()))));
        assert_eq!(a.model, "new");
        assert_eq!(app.model, "new");
        assert!(std::fs::read_to_string(&a.session_path).unwrap().contains("office/new"));

        app.model_probe = Some(ready("superseded-by-profile", Ok(())));
        swap_endpoint(&mut app, &mut a, &endpoint("profile"));
        assert!(apply_ready_model_probe(&mut app, &mut a).await.is_none());
        assert_eq!(a.model, "profile");
    }

    /// Replies "ok" and reports a fixed usage for every request.
    struct UsageProvider(crate::event::Usage);

    #[async_trait::async_trait]
    impl crate::agent::loop_::Provider for UsageProvider {
        fn id(&self) -> &'static str {
            "usage"
        }
        async fn stream_turn(
            &self,
            _ctx: &crate::agent::context::Context,
            tx: mpsc::Sender<AgentEvent>,
        ) -> Result<crate::event::Usage, String> {
            let _ = tx.send(AgentEvent::TextDelta { content_index: 0, text: "ok".into() }).await;
            let _ = tx.send(AgentEvent::Done {
                finish_reason: crate::event::FinishReason::Stop,
                usage: self.0.clone(),
            }).await;
            Ok(self.0.clone())
        }
    }

    /// Switch the main endpoint the way /model and /profile do, run one
    /// turn on it if given a usage, and refresh as the TUI does after a turn.
    async fn segment_turn(
        app: &mut App, slot: &Arc<Mutex<Option<Agent>>>,
        ep: &crate::account::ResolvedEndpoint, usage: Option<crate::event::Usage>,
    ) {
        {
            let mut g = slot.lock().await;
            let a = g.as_mut().unwrap();
            swap_endpoint(app, a, ep);
            if let Some(usage) = usage {
                a.provider = Box::new(UsageProvider(usage));
                let (tx, mut rx) = mpsc::channel(64);
                let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
                a.run_turn("hi", &tx, None, None).await.unwrap();
                drop(tx);
                drain.await.unwrap();
            }
        }
        refresh_status(app, slot).await;
    }

    /// Footer cache hit and token counts cover only the current main
    /// endpoint; `/usage` keeps every endpoint (repeats summed) and the
    /// cumulative session usage is untouched.
    #[tokio::test]
    async fn footer_usage_follows_main_endpoint_and_usage_report_keeps_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = mkapp();
        let endpoint = |account: &str, model: &str| crate::account::ResolvedEndpoint {
            model: model.into(), account_id: account.into(), base_url: "http://127.0.0.1:1".into(),
            api_key: "test-only".into(), api_kind: Some("openai".into()), provider: None,
            inline_think_tags: None, legacy_inline_key: false,
        };
        let request = |input: u32, hits: Option<u64>| crate::event::Usage {
            input_tokens: input,
            output_tokens: 7,
            cache_read_tokens: hits.unwrap_or(0) as u32,
            cache_write_tokens: 0,
            cache_sample: hits.map(|hits| crate::event::CacheSample { hits, input: u64::from(input) }),
        };
        let slot = Arc::new(Mutex::new(Some(agent_with_id(dir.path(), "segments", HooksConfig::default()))));
        let footer = |app: &App| stats_footer(app, 200).to_string();
        refresh_status(&mut app, &slot).await;
        assert!(!footer(&app).contains("cache"), "no sample yet: {}", footer(&app));

        segment_turn(&mut app, &slot, &endpoint("alpha", "model-a"), Some(request(100, Some(50)))).await;
        assert!(footer(&app).contains("cache 50.0%"), "{}", footer(&app));
        assert!(footer(&app).contains("↑100"), "{}", footer(&app));

        segment_turn(&mut app, &slot, &endpoint("beta", "model-b"), None).await;
        let fresh = footer(&app);
        assert!(!fresh.contains("cache") && !fresh.contains('↑'), "fresh endpoint shows no old totals: {fresh}");
        assert_eq!(app.usage.input_tokens, 100, "cumulative session usage is kept");

        segment_turn(&mut app, &slot, &endpoint("beta", "model-b"), Some(request(40, Some(0)))).await;
        assert!(footer(&app).contains("cache 0.0%"), "reported zero shows 0%: {}", footer(&app));
        assert!(footer(&app).contains("↑40") && !footer(&app).contains("↑140"), "{}", footer(&app));

        segment_turn(&mut app, &slot, &endpoint("alpha", "model-a"), Some(request(300, Some(30)))).await;
        assert!(footer(&app).contains("cache 10.0%"), "only the new A segment: {}", footer(&app));
        assert!(footer(&app).contains("↑300"), "{}", footer(&app));

        // A plain refresh (turn end, compaction, resume) keeps the segment.
        refresh_status(&mut app, &slot).await;
        assert!(footer(&app).contains("cache 10.0%"), "{}", footer(&app));

        let main = slot.lock().await.as_ref().unwrap().main_usage.by_endpoint();
        let report = line_texts(&main_usage_status_lines(&main, 120)).join("\n");
        assert!(report.starts_with("◆ Main model usage\n"), "{report}");
        // A: (50 + 30) / (100 + 300) = 20%, not the 30% mean of 50% and 10%.
        assert_eq!(report.matches("alpha/model-a").count(), 1, "{report}");
        assert!(report.contains("input 400 · output 14 · cache read 80 · cache write 0 · cache hit 20.0%"), "{report}");
        assert!(report.contains("beta/model-b"), "{report}");
        assert!(report.contains("input 40 · output 7 · cache read 0 · cache write 0 · cache hit 0.0%"), "{report}");

        let total = &app.usage;
        assert_eq!((total.input_tokens, total.output_tokens), (440, 21));
        let sample = total.cache_sample.unwrap();
        assert_eq!((sample.hits, sample.input), (80, 440));
        assert!(line_texts(&main_usage_status_lines(&[], 80)).join("\n").contains("No main-model usage"));
    }

    #[test]
    fn model_refresh_dispatches_refresh_not_swap() {
        assert!(matches!(dispatch_slash(SlashCmd::Model, "refresh".into()), KeyAction::RefreshModels(None)));
        assert!(matches!(
            dispatch_slash(SlashCmd::Model, " refresh  work ".into()),
            KeyAction::RefreshModels(Some(ref id)) if id == "work"
        ));
        assert!(matches!(dispatch_slash(SlashCmd::Model, "".into()), KeyAction::OpenModelPicker));
        assert!(matches!(
            dispatch_slash(SlashCmd::Model, "gpt-5".into()),
            KeyAction::SwapModel(ModelChoice::Raw(ref m)) if m == "gpt-5"
        ));
        assert!(!slash_items().iter().any(|i| i.label == "/models" || i.label == "/session"));
    }

    #[test]
    fn agents_in_palette() {
        assert!(slash_items().iter().any(|i| i.label == "/agents"));
    }

    #[test]
    fn mcp_is_in_the_palette_and_dispatches_to_show_mcp() {
        let item = slash_items()
            .into_iter()
            .find(|i| i.label == "/mcp")
            .expect("/mcp must be offered by the palette");
        assert_eq!(item.payload, SlashCmd::Mcp);
        assert!(!item.description.is_empty());
        assert!(matches!(dispatch_slash(SlashCmd::Mcp, String::new()), KeyAction::ShowMcp));
        // A stray argument is ignored rather than becoming a usage error:
        // the command is read-only and takes none.
        assert!(matches!(
            dispatch_slash(SlashCmd::Mcp, "extra".to_string()),
            KeyAction::ShowMcp
        ));
    }

    #[test]
    fn mcp_is_a_known_command_and_enter_runs_it_even_mid_stream() {
        let mut app = mkapp();
        assert!(known_command_names(&app).iter().any(|n| n == "mcp"));
        for status in [Status::Idle, Status::Streaming] {
            let mut app = mkapp();
            app.status = status.clone();
            seed_input(&mut app, "/mcp");
            let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
            assert!(matches!(got, KeyAction::ShowMcp), "{status:?}: {got:?}");
        }
        // And Tab-completion offers it from a prefix.
        seed_input(&mut app, "/mc");
        let m = app.palette.as_ref().unwrap();
        let labels: Vec<_> = m.visible().iter().map(|i| i.label.clone()).collect();
        assert!(labels.iter().any(|l| l == "/mcp"), "{labels:?}");
    }

    fn mcp_plain(mcp: &crate::mcp::manager::McpManager, orchestrator: bool) -> String {
        mcp_report_lines(mcp, orchestrator, 0)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn mcp_report_lines_renders_every_state_from_the_apps_manager() {
        use crate::mcp::config::SkippedServer;
        use crate::mcp::manager::McpManager;
        let none = McpManager::empty();
        let out = mcp_plain(&none, false);
        assert!(out.contains("No MCP servers configured"), "{out}");
        assert!(out.contains("mcp.json"), "{out}");

        let skipped = McpManager::empty().with_config_problems(
            vec![SkippedServer { name: "gw".into(), reason: "server \"gw\": WebSocket is not supported".into() }],
            vec!["could not read (denied); no MCP servers configured (/x/mcp.json)".into()],
        );
        let out = mcp_plain(&skipped, true);
        assert!(out.contains("gw [skipped]"), "{out}");
        assert!(out.contains("WebSocket is not supported"), "{out}");
        assert!(out.contains("Orchestrator mode"), "{out}");
        assert!(out.contains("could not read (denied)"), "{out}");
    }

    /// Typing a command name in full must preselect that command.
    #[test]
    fn typing_a_command_name_preselects_it() {
        for cmd in [
            "/settings",
            "/skills",
            "/model",
            "/account",
            "/compact",
            "/name",
            "/export",
            "/agents",
            "/mcp",
            "/tools",
            "/sessions",
            "/resume",
        ] {
            let mut app = mkapp();
            seed_input(&mut app, cmd);
            let sel = app.palette.as_ref().unwrap().selected().unwrap();
            assert_eq!(
                sel.label, cmd,
                "typing {cmd:?} preselected {:?} instead",
                sel.label
            );
        }
    }

    // ── Phase 5 Plan 3: agents strip wiring ─────────────────────────

    /// Fabricate an `AgentEntry` backed by a real tempdir with a
    /// `brief.md` (and optional `report.md`), so `AgentsView::refresh`'s
    /// IO path has something real to read — never touches the global
    /// registry (05-03-PLAN.md: "do not touch the global registry in
    /// tests").
    fn fabricate_agent(
        id: &str,
        state: crate::agent_registry::AgentState,
        label: &str,
    ) -> (tempfile::TempDir, crate::agent_registry::AgentEntry) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("brief.md"),
            format!("---\nlabel: {label}\nrole: worker\n---\ndo the thing\n"),
        )
        .unwrap();
        let entry = crate::agent_registry::AgentEntry {
            route: Default::default(),
            id: id.to_string(),
            pid: None,
            transcript_start: None,
            state,
            started: std::time::Instant::now(),
            finished: None,
            dir: dir.path().to_path_buf(),
        };
        (dir, entry)
    }

    #[test]
    fn agents_strip_hidden_when_empty() {
        // The dock's footer carries the active profile, which comes from
        // the machine's persisted selection when no scratch home is set:
        // two Apps built a moment apart would render different rows on a
        // developer box with a profile switched on. Pin a scratch home so
        // the comparison is about the strip, not about `~/.nanopi/profile`.
        let _home = crate::TempNanopiHome::new();
        let app = mkapp();
        assert!(app.agents_view.is_empty());
        let rows_before = render_input_rows(&app);

        // A second App with an untouched (empty) AgentsView must render
        // byte-identical dock input rows to the pre-change layout.
        let app2 = mkapp();
        let rows_after = render_input_rows(&app2);
        assert_eq!(rows_before, rows_after);

        // And the strip itself must occupy zero rows.
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        // No "● agents" strip row anywhere in the buffer.
        let mut found = false;
        for y in 0..area.height {
            let row: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
            if row.contains("● agents") {
                found = true;
            }
        }
        assert!(!found, "strip header must not render when the view is empty");
    }

    #[test]
    fn agents_strip_shows_entries() {
        let mut app = mkapp();
        let (_d1, e1) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
        let (_d2, e2) =
            fabricate_agent("a2", crate::agent_registry::AgentState::Queued, "bravo");
        app.agents_view.refresh(&[e1, e2], std::time::Instant::now());

        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let rows: Vec<String> = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect();
        let all = rows.join("\n");
        assert!(all.contains("● agents"), "{all}");
        assert!(all.contains("● agents  2 working"), "{all}");
        assert!(all.contains(" alpha"), "{all}");
        assert!(all.contains("◌ a2 · 0s  bravo"), "queued agents get the dim pulse; unnamed ones show their id: {all}");
        assert!(all.contains("a1 · 0s  alpha"), "{all}");
        // The strip sits under the footer: `● agents` comes after the input
        // box and the last dock row is an agent row.
        let main_idx = rows.iter().position(|r| r.contains("● agents")).unwrap();
        let input_idx = rows.iter().position(|r| r.starts_with("> ")).unwrap();
        assert!(main_idx > input_idx + 2, "strip must be below the footer: {rows:#?}");
        assert!(rows.last().unwrap().contains("bravo"), "{rows:#?}");
    }

    #[test]
    fn strip_shrinks_input_budget() {
        let mut app = mkapp();
        let mut dirs = Vec::new();
        let mut entries = Vec::new();
        for (id, label) in [("a1", "one"), ("a2", "two"), ("a3", "three")] {
            let (d, e) = fabricate_agent(id, crate::agent_registry::AgentState::Running, label);
            dirs.push(d);
            entries.push(e);
        }
        app.agents_view.refresh(&entries, std::time::Instant::now());
        app.input.insert_str("a\nb\nc\nd\ne\nf");

        let rows = render_input_rows(&app);
        // 3 agents -> strip_h = 1 (header) + 3 rows = 4; input budget is
        // max(1, MAX_INPUT_LINES - 4) = max(1, 1) = 1 content line, plus
        // top/bottom border rows that `render_input_rows` filters out
        // (it only keeps the `>`-prefixed row and any non-blank rows
        // after it).
        assert!(
            rows.len() <= 2,
            "expected a shrunk input box (<=2 visible rows), got {}: {rows:#?}",
            rows.len()
        );
    }

    #[test]
    fn overlay_wins_over_strip() {
        let mut app = mkapp();
        let (_d, e) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
        app.agents_view.refresh(&[e], std::time::Instant::now());
        seed_input(&mut app, "/");
        assert!(app.palette.is_some(), "sanity: palette should be open");

        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let rows: Vec<String> = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect();
        let all = rows.join("\n");
        // Palette renders (its own content, e.g. a slash command label).
        assert!(all.contains('/'), "palette should still render: {all}");
        // The strip must not show its full agent rows while the overlay
        // is open — at most the "● agents" line may appear.
        let header_count = rows.iter().filter(|r| r.contains("● agents")).count();
        assert!(header_count <= 1, "{all}");
    }

    #[test]
    fn strip_render_deterministic_across_ticks() {
        let mut app = mkapp();
        let (_d, e) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
        app.agents_view.refresh(&[e], std::time::Instant::now());

        let area = Rect::new(0, 0, 80, 24);
        let mut buf1 = Buffer::empty(area);
        draw_dock(&mut buf1, area, &app);
        let mut buf2 = Buffer::empty(area);
        draw_dock(&mut buf2, area, &app);
        assert_eq!(buf1, buf2);
    }

    #[test]
    fn strip_short_terminal_header_only() {
        let mut app = mkapp();
        app.term_rows = 12;
        let mut dirs = Vec::new();
        let mut entries = Vec::new();
        for (id, label) in [("a1", "one"), ("a2", "two")] {
            let (d, e) = fabricate_agent(id, crate::agent_registry::AgentState::Running, label);
            dirs.push(d);
            entries.push(e);
        }
        app.agents_view.refresh(&entries, std::time::Instant::now());

        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let rows: Vec<String> = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect();
        let header_rows: Vec<&String> = rows.iter().filter(|r| r.contains("● agents")).collect();
        assert_eq!(header_rows.len(), 1, "exactly one strip row: {rows:#?}");
        // On a short terminal the `● agents` row is the whole strip: it is
        // the last dock row and no agent row is drawn.
        assert!(rows.last().unwrap().starts_with("● agents"), "{rows:#?}");
        assert!(!rows.iter().any(|r| r.starts_with("○ ")), "no agent rows: {rows:#?}");
    }

    // ── Task 2: Ctrl+G toggle / Esc collapse / display-only ─────────

    #[test]
    fn ctrl_g_toggles_strip() {
        let mut app = mkapp();
        let (_d, e) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
        app.agents_view.refresh(&[e], std::time::Instant::now());
        seed_input(&mut app, "hello"); // non-empty input must survive untouched.

        let action = interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        );
        assert!(matches!(action, KeyAction::ToggleAgentsStrip), "{action:?}");
        assert_eq!(app.input.as_string(), "hello", "Ctrl+G must not touch the input buffer");

        assert!(!app.agents_strip_expanded);
        apply_toggle_for_test(&mut app);
        assert!(app.agents_strip_expanded);
        apply_toggle_for_test(&mut app);
        assert!(!app.agents_strip_expanded);
    }

    /// Mirrors `handle_action(KeyAction::ToggleAgentsStrip, ...)`'s flag
    /// flip without requiring a live `Term` (that path also inserts
    /// scrollback lines, exercised separately via `agents_detail_block`).
    fn apply_toggle_for_test(app: &mut App) {
        if !app.agents_view.is_empty() {
            app.agents_strip_expanded = !app.agents_strip_expanded;
        }
    }

    #[test]
    fn strip_expanded_resets_when_agents_view_becomes_empty() {
        // WR-02 regression: expanding the strip, then letting all agents
        // age out of the view, must clear the expand flag so the strip
        // starts collapsed the next time any agent appears.
        let mut app = mkapp();
        app.agents_strip_expanded = true;
        reset_strip_expanded_on_became_empty(&mut app, true);
        assert!(!app.agents_strip_expanded, "became_empty=true must clear the expand flag");

        // Sanity: when the view did NOT become empty, the flag is untouched.
        let mut app2 = mkapp();
        app2.agents_strip_expanded = true;
        reset_strip_expanded_on_became_empty(&mut app2, false);
        assert!(app2.agents_strip_expanded, "became_empty=false must not touch the expand flag");
    }

    #[test]
    fn ctrl_g_without_agents_is_noop() {
        let mut app = mkapp();
        assert!(app.agents_view.is_empty());
        let action = interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        );
        assert!(matches!(action, KeyAction::ToggleAgentsStrip));
        apply_toggle_for_test(&mut app);
        assert!(!app.agents_strip_expanded, "no agents -> toggle is a no-op");
    }

    #[test]
    fn esc_collapses_strip() {
        let mut app = mkapp();
        let (_d, e) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
        app.agents_view.refresh(&[e], std::time::Instant::now());
        app.agents_strip_expanded = true;

        // Idle: Esc collapses instead of arming the double-Esc timer.
        let action = interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(action, KeyAction::CollapseAgentsStrip), "{action:?}");
        assert!(app.last_esc_at.is_none(), "collapse must not arm the double-Esc timer");

        // Turn running: Esc keeps its existing cancel behavior.
        let mut app2 = mkapp();
        let (_d2, e2) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
        app2.agents_view.refresh(&[e2], std::time::Instant::now());
        app2.agents_strip_expanded = true;
        app2.status = Status::Streaming;
        app2.turn_started_at = Some(std::time::Instant::now());
        let action2 = interpret_key(&mut app2, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(action2, KeyAction::CancelTurn), "{action2:?}");
    }

    #[test]
    fn expanded_strip_shows_detail() {
        let mut app = mkapp();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("brief.md"),
            "---\nlabel: alpha\nrole: worker\n---\ndo the thing\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("report.md"),
            "---\nturns: 3\ntokens: 120\nworktree: /tmp/wt\nbranch: agent/a1\n---\ndone\n",
        )
        .unwrap();
        let entry = crate::agent_registry::AgentEntry {
            route: Default::default(),
            id: "a1".into(),
            pid: None,
            transcript_start: None,
            state: crate::agent_registry::AgentState::Running,
            started: std::time::Instant::now(),
            finished: None,
            dir: dir.path().to_path_buf(),
        };
        app.agents_view.refresh(&[entry], std::time::Instant::now());

        let lines = agents_detail_block(&app, 80);
        let all = lines.join("\n");
        assert!(all.contains("turns"), "{all}");
        assert!(all.contains("worktree"), "{all}");
        assert!(all.contains("report.md"), "{all}");
    }

    /// UI-03/T-05-06: feeding every ordinary key plus the strip's own
    /// toggle/collapse keys at a REAL `AgentRegistry` with a reserved
    /// (queued) entry must never change that entry's state or call
    /// stop — the strip is read-only.
    #[test]
    fn strip_is_display_only_no_mutation() {
        let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
        let agents_root = tempfile::tempdir().unwrap();
        // Reserve a live entry the same way a dispatch would.
        let (id, dir) = reg.reserve(agents_root.path()).expect("reserve");
        std::fs::write(dir.join("brief.md"), "---\nlabel: alpha\n---\n").unwrap();

        let mut app = mkapp();
        app.agents_view
            .refresh(&reg.snapshot(), std::time::Instant::now());
        app.agents_strip_expanded = false;

        for key in [
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        ] {
            let _ = interpret_key(&mut app, key);
        }

        let snap = reg.snapshot();
        let entry = snap.iter().find(|e| e.id == id).expect("entry still present");
        assert_eq!(
            entry.state,
            crate::agent_registry::AgentState::Queued,
            "no strip key may change agent state"
        );
    }

    // ─────── profiles ───────

    #[test]
    fn profile_editor_overlay_owns_the_dock_and_every_key() {
        use crate::mode::profile_editor::{tests as pe, EditorEvent};
        let mut app = mkapp();
        app.term_rows = 40;
        app.profile_editor = Some(pe::editor());
        // No slash palette, no text answer: the overlay takes the keys.
        assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)), KeyAction::Nothing));
        sync_palette(&mut app);
        assert!(app.palette.is_none() && app.input.as_string().is_empty());
        assert!(wanted_dock_height(&app) > DOCK_HEIGHT, "the overlay grows the dock");
        // Enter opens the orchestrator picker; typing filters it.
        assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), KeyAction::Nothing));
        assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE)), KeyAction::Nothing));
        let area = Rect::new(0, 0, 100, 20);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let text: String = (0..20).map(|y| (0..100).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>() + "\n").collect();
        assert!(text.contains("Edit profile") && text.contains("Filter: g"), "{text}");
        // Esc clears the filter, then goes back home; a clean Esc cancels.
        for _ in 0..2 {
            assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)), KeyAction::Nothing));
        }
        assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            KeyAction::ProfileEditor(EditorEvent::Cancel)));
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(matches!(interpret_key(&mut app, ctrl_c), KeyAction::ProfileEditor(EditorEvent::Cancel)));
    }

    #[test]
    fn profile_slash_parses_subcommands() {
        for (arg, want) in [
            ("", ProfileCmd::List),
            ("list", ProfileCmd::List),
            ("create work", ProfileCmd::Create { name: "work".into(), copy: false }),
            ("create work --copy", ProfileCmd::Create { name: "work".into(), copy: true }),
            ("copy_as_new work local", ProfileCmd::CopyAsNew { source: "work".into(), name: "local".into() }),
            ("rename work office", ProfileCmd::Rename { old: "work".into(), new: "office".into() }),
            ("mv work office", ProfileCmd::Rename { old: "work".into(), new: "office".into() }),
            ("edit", ProfileCmd::Edit(None)),
            ("use", ProfileCmd::Use(None)),
            ("use work", ProfileCmd::Use(Some("work".into()))),
            ("show", ProfileCmd::Show),
            ("delete work", ProfileCmd::Delete { name: "work".into(), confirmed: false }),
            ("delete work --yes", ProfileCmd::Delete { name: "work".into(), confirmed: true }),
            ("rm work --yes", ProfileCmd::Delete { name: "work".into(), confirmed: true }),
        ] {
            match dispatch_slash(SlashCmd::Profile, arg.to_string()) {
                KeyAction::Profile(cmd) => assert_eq!(cmd, want, "{arg:?}"),
                other => panic!("{arg:?}: got {other:?}"),
            }
        }
        for bad in ["rename work", "rename work office extra", "mv work ../office", "mv ../work office", "switch local", "show now", "copy_as_new work", "copy_as_new work ../local", "create", "use a b", "bogus x", "use ../etc", "delete ../work --yes", "delete work --force"] {
            assert!(
                matches!(dispatch_slash(SlashCmd::Profile, bad.to_string()), KeyAction::ProfileUsage(_)),
                "{bad:?} must be a usage error"
            );
        }
    }

    /// While the wizard runs, Enter answers it (never chats) and Esc /
    /// Ctrl-C cancel it (Ctrl-C must not quit nanopi).
    #[test]
    fn profile_wizard_owns_enter_esc_and_ctrl_c() {
        let mut app = mkapp();
        let (flow, _) = crate::wizard::Flow::start(Default::default());
        let target = crate::wizard::WizardTarget::in_dir(std::path::Path::new("/nonexistent"));
        app.profile_wizard = Some(ProfileWizard { name: "w".into(), flow, target, account_home: None, prompt: String::new() });

        for c in "2".chars() {
            interpret_key(&mut app, KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        match interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            KeyAction::ProfileWizardInput(t) => assert_eq!(t, "2"),
            other => panic!("Enter must answer the wizard, got {other:?}"),
        }
        // An empty line accepts the [default] — it must still be sent.
        match interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            KeyAction::ProfileWizardInput(t) => assert_eq!(t, ""),
            other => panic!("empty Enter must answer the wizard, got {other:?}"),
        }
        // Answers (the API key among them) never enter the input history.
        for c in "sk-secret".chars() {
            interpret_key(&mut app, KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        interpret_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert!(!app.input.as_string().contains("sk-secret"), "key leaked into history");
        assert!(matches!(
            interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            KeyAction::ProfileWizardCancel
        ));
        assert!(matches!(
            interpret_key(&mut app, KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            KeyAction::ProfileWizardCancel
        ));
    }

    #[test]
    fn a_limit_ended_turn_is_announced() {
        assert_eq!(turn_limit_notice(None, 50), None);
        assert!(turn_limit_notice(Some("max_turns"), 50).unwrap().contains("after 50 model rounds"));
        assert!(turn_limit_notice(Some("token_budget"), 50).unwrap().contains("token budget"));
    }

    #[test]
    fn account_status_distinguishes_cache_and_protocol_and_redacts_secrets_at_narrow_widths() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(crate::account::FILE_NAME), r#"[accounts.office]
base_url = "http://localhost:8642/private-path?token=private-query#private-fragment"
key = "fake-local-secret"
vendor = "fallback"
api_kind = "anthropic"
"#).unwrap();
        let store = crate::account::AccountStore::load_in(home.path()).unwrap();
        let account = &store.accounts()["office"];
        crate::discovery::seed_cache(home.path(), "office", account, &["gpt-5.4", "tts-1"]);
        crate::provider::health::observe(home.path(), "office", "gpt-5.4", crate::provider::health::now(),
            Some(crate::provider::ErrorKind::RateLimit)).unwrap();
        let statuses = crate::account_ui::account_statuses(home.path(), &store, None, Some("office")).unwrap();
        for width in [24, 80] {
            let lines = account_status_lines(&statuses, width);
            let report = line_texts(&lines).join("\n");
            for text in ["office (active)", "http://localhost:8642", "Generic gateway (fallback adapter)", "Anthropic Messages (configured)", "local inline key", "1 chat / 2 total", "Fresh cache", "UTC", "gpt-5.4: model temporarily unavailable: rate limited", "health is from recent real requests"] {
                assert!(report.contains(text), "missing {text:?}: {report}");
            }
            for secret in ["fake-local-secret", "private-path", "private-query", "private-fragment"] {
                assert!(!report.contains(secret));
            }
            for line in &lines {
                assert!(wrap_scrollback(line, width, Style::default()).iter().all(|row| row.iter().map(|(_, w)| w).sum::<usize>() <= width));
            }
        }
        assert!(crate::account_ui::account_statuses(home.path(), &store, Some("missing"), None).is_err());
        assert!(line_texts(&account_status_lines(&[], 80)).join("\n").contains("No accounts configured"));
        let cli = crate::account_ui::account_show_lines(home.path(), &store, "office").unwrap().join("\n");
        assert!(cli.contains("Fresh cache") && !cli.contains("fake-local-secret") && !cli.contains("private-query"));
        let replacement = r#"[accounts.office]
base_url = "http://localhost:8642/private-path?token=private-query#private-fragment"
key = "fake-local-secret"
vendor = "fallback"
api_kind = "anthropic"
discovery_ttl_hours = 0
"#;
        std::fs::write(home.path().join(crate::account::FILE_NAME), replacement).unwrap();
        let store = crate::account::AccountStore::load_in(home.path()).unwrap();
        let statuses = crate::account_ui::account_statuses(home.path(), &store, Some("office"), None).unwrap();
        assert!(statuses[0].discovery.contains("Stale cache"));
    }

    #[test]
    fn account_form_navigation_validation_and_safe_display() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join(crate::account::FILE_NAME);
        let original = "[accounts.office]\nbase_url='https://office.example.invalid/private?token=secret'\nkey_env='OLD_SECRET_LOCATOR'\n";
        std::fs::write(&file, original).unwrap();
        let editor = crate::wizard::AccountEditor::open(home.path(), "office").unwrap();
        let mut app = mkapp();
        app.account_editor = Some(AccountForm { editor, focus: 0, editing: false, confirm: false, error: None });
        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        interpret_key(&mut app, key(KeyCode::Down));
        assert_eq!(app.account_editor.as_ref().unwrap().focus, 1);
        interpret_key(&mut app, key(KeyCode::Enter));
        let form = app.account_editor.as_mut().unwrap();
        form.editor.answer("anthropic").unwrap();
        form.editing = false;
        form.editor.form_confirm().unwrap();
        let area = Rect::new(0, 0, 100, 16);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let text: String = (0..area.height).flat_map(|y| (0..area.width).map(move |x| (x,y))).map(|(x,y)| buf[(x,y)].symbol()).collect();
        assert!(text.contains("anthropic") && text.contains("changed"));
        assert!(!text.contains("private") && !text.contains("secret") && !text.contains("OLD_SECRET_LOCATOR"));
        assert_eq!(std::fs::read_to_string(file).unwrap(), original);
    }

    #[test]
    fn account_editor_masks_input_and_owns_escape() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(crate::account::FILE_NAME), "[accounts.office]\nbase_url='https://office.example.invalid'\nkey_env='OFFICE_DUMMY'\n").unwrap();
        let mut editor = crate::wizard::AccountEditor::open(home.path(), "office").unwrap();
        for answer in ["", "", "", "file"] { editor.answer(answer).unwrap(); }
        let mut app = mkapp();
        app.account_editor = Some(AccountForm { editor, focus: 3, editing: true, confirm: false, error: None });
        app.input.insert_str("/fake-editor-secret");
        sync_palette(&mut app);
        assert!(app.palette.is_none());
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let rows: String = (0..area.height).flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .map(|(x, y)| buf[(x, y)].symbol()).collect();
        assert!(rows.contains("••••") && !rows.contains("fake-editor-secret"));
        assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)), KeyAction::ProfileWizardCancel));
        assert!(app.input.is_empty());
    }

    #[test]
    fn backup_prompt_masks_password_and_owns_escape() {
        let home = tempfile::tempdir().unwrap();
        let words: Vec<String> = ["export"].iter().map(|s| s.to_string()).collect();
        let request = crate::backup::cli::parse_words(&words, home.path()).unwrap();
        let mut app = mkapp();
        app.backup_prompt = Some(crate::backup::cli::Prompt::new(home.path(), request));
        app.input.insert_str("/synthetic-backup-password");
        sync_palette(&mut app);
        assert!(app.palette.is_none());
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let rows: String = (0..area.height).flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .map(|(x, y)| buf[(x, y)].symbol()).collect();
        assert!(rows.contains("••••") && !rows.contains("synthetic-backup-password"));
        // Enter hands the line to the modal and keeps it out of history.
        assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            KeyAction::ProfileWizardInput(s) if s == "/synthetic-backup-password"));
        assert!(app.input.is_empty());
        assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)), KeyAction::ProfileWizardCancel));
    }

    #[test]
    fn backup_import_review_owns_the_dock_and_every_key() {
        use crate::mode::backup_import::{tests as bi, ImportEvent};
        let f = bi::fixture();
        let (prompt, view) = bi::open(&f);
        let mut app = mkapp();
        app.term_rows = 40;
        app.backup_import = Some(BackupImport { view, prompt: Some(prompt) });
        // The dock grows for the overlay and nothing else draws in it.
        let h = wanted_dock_height(&app);
        assert!(h > DOCK_HEIGHT && h <= 38, "{h}");
        let area = Rect::new(0, 0, 90, h);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let rows: String = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n")
            .collect();
        assert!(rows.contains("Backup import") && rows.contains("Profiles & accounts") && rows.contains("Esc cancel"), "{rows}");
        // Typed characters never reach the input line or the palette.
        assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)), KeyAction::Nothing));
        sync_palette(&mut app);
        assert!(app.input.is_empty() && app.palette.is_none());
        // Navigation is handled in place; the plan screen's first Enter is Back.
        assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)), KeyAction::Nothing));
        assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE)), KeyAction::Nothing));
        assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), KeyAction::Nothing));
        assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            KeyAction::BackupImport(ImportEvent::Cancel)));
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(matches!(interpret_key(&mut app, ctrl_c), KeyAction::BackupImport(ImportEvent::Cancel)));
        assert!(!f.dst.path().join("skills/beta").exists(), "nothing written");
    }

    #[test]
    fn account_wizard_masks_secret_in_live_dock_and_owns_slash_input() {
        let mut app = mkapp();
        let (mut flow, _) = crate::wizard::Flow::start(Default::default());
        flow.answer("1");
        flow.answer("");
        assert!(flow.asking_secret());
        app.profile_wizard = Some(ProfileWizard {
            name: "w".into(), flow,
            target: crate::wizard::WizardTarget::in_dir(std::path::Path::new("/nonexistent")),
            account_home: Some(PathBuf::from("/nonexistent")), prompt: "api key: ".into(),
        });
        app.status_note = Some("api key: ".into());
        app.input.insert_str("/dummy-wizard-secret");
        sync_palette(&mut app);
        assert!(app.palette.is_none());
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let rows: String = (0..area.height).flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .map(|(x, y)| buf[(x, y)].symbol()).collect();
        assert!(rows.contains("api key:"));
        assert!(rows.contains("••••"));
        assert!(!rows.contains("dummy-wizard-secret"));
        assert!(matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            KeyAction::ProfileWizardInput(s) if s == "/dummy-wizard-secret"));
        assert!(app.input.is_empty());
    }

    #[test]
    fn account_wizard_status_note_shows_new_until_the_id_is_chosen() {
        let (mut flow, _) = crate::wizard::Flow::start_account(vec![]);
        let mut w = ProfileWizard {
            name: String::new(), flow: flow.clone(),
            target: crate::wizard::WizardTarget::in_dir(std::path::Path::new("/nonexistent")),
            account_home: Some(PathBuf::from("/nonexistent")), prompt: String::new(),
        };
        assert_eq!(wizard_status_note(&w, "Choice [1]: "), "account (new): Choice [1]:  (Esc cancels)");
        flow.answer("2");
        flow.answer("");
        w.flow = flow;
        assert_eq!(wizard_status_note(&w, "model [deepseek-chat]: "), "account deepseek: model [deepseek-chat]:  (Esc cancels)");
        w.account_home = None;
        w.name = "work".into();
        let (flow, _) = crate::wizard::Flow::start(Default::default());
        w.flow = flow;
        assert_eq!(wizard_status_note(&w, "model: "), "profile work: model:  (Esc cancels)");
    }

    #[test]
    fn wizard_masks_only_the_key() {
        assert_eq!(wizard_echo("model: ", "gpt", false), "model: gpt");
        assert_eq!(wizard_echo("api key: ", "sk-secret", true), "api key: •••• (9 chars)");
        assert!(!wizard_echo("api key: ", "sk-secret", true).contains("secret"));
    }

    #[test]
    fn profile_list_shows_saved_settings_and_continues_after_an_error() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let broken = crate::profile::create_in(h, "broken", None).unwrap();
        std::fs::write(broken, "api_key = \"do-not-print\"\n[broken").unwrap();
        let work = crate::profile::create_in(h, "work", None).unwrap();
        std::fs::write(&work, r#"
[orchestrator]
model = "office/lead"
preference = "auto"
[orchestrator.decision]
base_url = "https://decide.example/v1"
model = "jev-1.13.0"
key_env = "DECIDE_KEY"
[workers]
pool = ["office/worker", "other/*"]
"#).unwrap();
        let lines = profile_list_lines(h, "work", 120);
        let text = line_texts(&lines);
        assert!(text.contains(&"  default".into()));
        assert!(text.contains(&"  work (active)".into()));
        assert!(!text.join("\n").contains("do-not-print"));
        assert!(!text.iter().any(|line| line.trim_start().starts_with("Account:")));
        for (label, value) in [
            ("Config", work.to_str().unwrap()),
            ("Orchestrator", "office/lead"),
            ("Workers", "office/worker, other/*"),
            ("Decision", "SystemOne jev-1.13.0 @ decide.example · timeout 3000 ms"),
            ("Preference", "Auto"),
            ("Error", "could not load config"),
        ] {
            assert!(text.iter().any(|line| line.starts_with(&format!("    {label}:")) && line.contains(value)), "{text:?}");
        }
        assert_eq!(text.iter().filter(|l| l.contains("inherits orchestrator")).count(), 1);
        assert!(text.iter().any(|l| l.contains("none (Auto picks at random)")));
        assert!(!text.join("\n").contains("/v1"), "only the host is shown");
        assert!(text.iter().any(|l| l.contains("default (fixed routing)")));
        assert!(text.iter().any(|l| l.contains("/profile edit [name]")));
        assert!(text.iter().any(|l| l.trim() == "/profile delete <name>"));
    }

    #[test]
    fn profile_delete_confirmation_owns_keys_and_defaults_to_cancel() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let config = crate::profile::create_in(h, "office", None).unwrap();
        let mut app = mkapp();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        for cancel in [KeyCode::Enter, KeyCode::Esc] {
            seed_input(&mut app, "/profile rm office");
            let KeyAction::Profile(ProfileCmd::Delete { name, confirmed }) =
                interpret_key(&mut app, key(KeyCode::Enter)) else { panic!("expected delete command") };
            assert!(!confirmed);
            assert!(!request_profile_delete(&mut app, h, "default", &name, confirmed).unwrap());
            assert!(app.input.is_empty());
            assert!(app.palette.is_none() && app.palette_arg_prefix.is_none());

            let area = Rect::new(0, 0, 80, DOCK_HEIGHT);
            let mut buf = Buffer::empty(area);
            draw_dock(&mut buf, area, &app);
            let text: String = buf.content().iter().map(|cell| cell.symbol()).collect();
            assert!(text.contains("Delete `office`?"));
            assert!(text.contains("Profile files are removed. Shared accounts are unaffected."));
            assert!(text.contains("→ Cancel"));

            for ignored in [KeyCode::Char('/'), KeyCode::Char('y'), KeyCode::Tab] {
                assert!(matches!(interpret_key(&mut app, key(ignored)), KeyAction::Nothing));
            }
            if cancel == KeyCode::Esc {
                // Esc cancels even after selecting Delete.
                interpret_key(&mut app, key(KeyCode::Down));
                assert_eq!(app.profile_delete.as_ref().unwrap().menu.cursor(), 1);
            }
            assert!(matches!(interpret_key(&mut app, key(cancel)), KeyAction::Nothing));
            assert!(app.profile_delete.is_none());
            assert!(app.input.is_empty() && app.palette.is_none() && app.palette_arg_prefix.is_none());
            assert!(config.is_file());
        }
    }

    #[test]
    fn profile_delete_requires_selection_and_rechecks_at_confirmation() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let config = crate::profile::create_in(h, "office", None).unwrap();
        let accounts = h.join("accounts.toml");
        std::fs::write(&accounts, "shared").unwrap();
        let mut app = mkapp();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        // Confirm once with the profile now active, then again while inactive.
        for active_at_confirm in ["office", "default"] {
            assert!(!request_profile_delete(&mut app, h, "default", "office", false).unwrap());
            assert!(matches!(interpret_key(&mut app, key(KeyCode::Down)), KeyAction::Nothing));
            assert!(config.is_file(), "selection alone must not delete");
            let KeyAction::Profile(ProfileCmd::Delete { name, confirmed }) =
                interpret_key(&mut app, key(KeyCode::Enter)) else { panic!("expected confirmed delete") };
            assert!(confirmed);
            assert_eq!(name, "office");
            assert!(app.profile_delete.is_none());
            let outcome = request_profile_delete(&mut app, h, active_at_confirm, &name, confirmed);
            if active_at_confirm == "office" {
                assert!(outcome.unwrap_err().contains("switch first"));
                assert!(config.is_file());
            } else {
                assert!(outcome.unwrap());
                assert!(!config.parent().unwrap().exists());
            }
        }
        assert_eq!(std::fs::read_to_string(accounts).unwrap(), "shared");
    }

    #[test]
    fn profile_delete_refuses_protected_and_missing_targets_before_opening() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let work = crate::profile::create_in(h, "work", None).unwrap();
        let mut app = mkapp();
        let check_refusal = |app: &mut App, name, reason: &str| {
            for confirmed in [false, true] {
                let error = request_profile_delete(app, h, "work", name, confirmed).unwrap_err();
                assert!(error.contains(reason), "{error}");
                assert!(app.profile_delete.is_none());
            }
        };
        check_refusal(&mut app, "default", "default");
        check_refusal(&mut app, "work", "switch first");
        check_refusal(&mut app, "../work", "invalid profile name");
        check_refusal(&mut app, "missing", "no profile `missing`");
        #[cfg(unix)]
        {
            let link = crate::profile::dir_in(h, "linked");
            std::os::unix::fs::symlink(work.parent().unwrap(), &link).unwrap();
            check_refusal(&mut app, "linked", "symlink");
            assert!(link.is_symlink());
        }
        assert!(work.is_file());
        assert!(!crate::profile::dir_in(h, "missing").exists());
    }

    #[test]
    fn profile_rename_only_requires_idle_for_the_active_profile() {
        let home = crate::TempNanopiHome::new();
        let h = home.path();
        let work = crate::profile::create_in(h, "work", None).unwrap();
        crate::profile::create_in(h, "local", None).unwrap();
        crate::profile::switch("work").unwrap();
        let mut app = mkapp();
        app.account_id = "@work".into();
        let mut a = agent_with_id(h, "profile-rename", HooksConfig::default());
        let model = a.model.clone();
        a.main_usage.select("@work", &model);
        a.main_usage.record(&crate::event::Usage { input_tokens: 120, ..Default::default() });
        app.status = Status::Streaming;
        assert!(request_profile_rename(&mut app, Some(&mut a), h, "work", "office", 0).unwrap_err().contains("turn"));
        assert!(!request_profile_rename(&mut app, None, h, "local", "staging", 1).unwrap());
        assert_eq!(crate::profile::current(), "work");
        app.status = Status::Idle;
        assert!(request_profile_rename(&mut app, None, h, "work", "office", 0).unwrap_err().contains("turn"));
        let reg = crate::agent_registry::AgentRegistry::new(&crate::config::AgentConfig::default());
        let (worker, _) = reg.reserve(h).unwrap();
        assert!(request_profile_rename(&mut app, Some(&mut a), h, "work", "office", live_agents(Some(&reg))).unwrap_err().contains("queued"));
        assert!(profile_rename_busy(false, true, 0).unwrap().contains("compaction"));
        assert!(work.is_file());
        assert!(!crate::profile::exists_in(h, "office"));
        reg.set_state(&worker, crate::agent_registry::AgentState::Completed);
        assert!(request_profile_rename(&mut app, Some(&mut a), h, "work", "office", live_agents(Some(&reg))).unwrap());
        assert_eq!(crate::profile::current(), "office");
        assert_eq!(crate::profile::read_persisted_in(h).as_deref(), Some("office"));
        assert_eq!(app.account_id, "@office");
        assert_eq!(a.model, model, "rename does not switch the endpoint");
        assert_eq!(a.main_usage.current().input_tokens, 120, "rename keeps the footer segment");
        assert_eq!(a.main_usage.by_endpoint().iter().map(|e| e.account.as_str()).collect::<Vec<_>>(), ["@office"]);
        assert!(stats_footer(&app, 120).to_string().contains("profile: office"));
        assert!(!work.exists());
    }

    #[test]
    fn applying_profile_endpoint_does_not_enable_orchestrator_mode() {
        let home = crate::TempNanopiHome::new();
        let path = crate::profile::create_in(home.path(), "office", None).unwrap();
        std::fs::write(&path, "model='fixture-model'\nbase_url='http://127.0.0.1:1'\napi_key='fake'\n[experimental]\norchestrator=true\n").unwrap();
        let cfg = crate::config::load_profile_config(&path).unwrap();
        let ep = crate::profile::resolve_endpoint_in(home.path(), "office", &cfg, |_| None).unwrap();
        let mut app = mkapp();
        let mut a = agent_with_id(home.path(), "profile-off", HooksConfig::default());
        crate::profile::switch("office").unwrap();
        apply_profile_endpoint(&mut app, &mut a, home.path(), &cfg, &ep);
        assert!(!app.orchestrator);
        assert!(app.saved_registry.is_none());
        assert_eq!(a.model, "fixture-model");
        assert_eq!(app.active_profile, "office");
        assert!(stats_footer(&app, 120).to_string().contains("profile: office"));
    }

    #[test]
    fn worker_route_notices_are_live_deduplicated_and_keep_failover() {
        use crate::agent_registry::AgentRegistry;
        use crate::worker_routing::RouteRecord;
        let dir = tempfile::tempdir().unwrap();
        let reg = AgentRegistry::new(&crate::config::AgentConfig::default());
        let (old, _) = reg.reserve(dir.path()).unwrap();
        let mut route = RouteRecord {
            account: Some("office".into()), model: Some("org/worker".into()),
            source: Some("decision".into()), reason: Some("small\nedit\x1b\u{202e}".into()), ..Default::default()
        };
        reg.record_route(&old, route.clone(), true);
        let mut notices = reg.subscribe_route_notices();
        let (id, _) = reg.reserve(dir.path()).unwrap();
        reg.record_route(&id, route.clone(), true);
        route.source = Some("fast".into());
        reg.record_route(&id, route.clone(), true); // source-only update
        route.account = Some("backup".into());
        route.source = Some("fallback".into());
        route.reason = Some("fallback: provider server error".into());
        reg.record_route(&id, route, true);
        reg.set_state(&id, crate::agent_registry::AgentState::Completed);
        assert_eq!(worker_route_line(notices.try_recv().unwrap()), format!("↳ {id} · office/org/worker · decision service: small edit"));
        assert_eq!(worker_route_line(notices.try_recv().unwrap()), format!("↳ {id} · backup/org/worker · fallback: provider server error"));
        assert!(notices.try_recv().is_err());

        let (id, _) = reg.reserve(dir.path()).unwrap();
        let route = RouteRecord {
            account: Some("@legacy".into()), model: Some("東京".repeat(40)),
            source: Some("default".into()), reason: None, ..Default::default()
        };
        reg.record_route_with_note(&id, route, true, Some("decision fallback: decision service timed out"));
        let line = worker_route_line(notices.try_recv().unwrap());
        assert!(line.contains("… · decision fallback (default): decision service timed out"), "{line}");
        assert!(!line.contains("@legacy"));
    }

    #[test]
    fn merged_footer_shows_profile_without_routing_details() {
        let mut app = mkapp();
        app.model = "office/very-long-model-name".into();
        app.active_profile = "工作-東京".into();
        app.orchestrator = false;
        app.status = Status::Streaming;
        let wide = stats_footer(&app, 120).to_string();
        for expected in ["office/very-long-model-name", "profile: 工作-東京", "ctx", "⎈ solo", "streaming"] {
            assert!(wide.contains(expected), "{wide}");
        }
        for omitted in ["decision", "workers", "session override"] {
            assert!(!wide.contains(omitted), "{wide}");
        }
        for width in 0..120 {
            assert!(stats_footer(&app, width).width() <= width);
        }
    }

    #[test]
    fn profile_is_in_the_palette() {
        assert!(slash_items().iter().any(|i| i.label == "/profile"));
    }

    // ─────── orchestrator mode (06-02) ───────

    #[test]
    fn orchestrator_slash_toggles_flag() {
        assert!(matches!(
            dispatch_slash(SlashCmd::Orchestrator, "".to_string()),
            KeyAction::ShowOrchestrator
        ));
        assert!(matches!(
            dispatch_slash(SlashCmd::Orchestrator, "on".to_string()),
            KeyAction::SetOrchestrator(true)
        ));
        assert!(matches!(
            dispatch_slash(SlashCmd::Orchestrator, "off".to_string()),
            KeyAction::SetOrchestrator(false)
        ));
        match dispatch_slash(SlashCmd::Orchestrator, "bogus".to_string()) {
            KeyAction::OrchestratorUsage(msg) => assert!(msg.contains("Usage: /orchestrator")),
            other => panic!("got {other:?}"),
        }
    }

    #[test]
    fn orchestrator_rejects_removed_profile_subcommands_and_account_hint() {
        for (arg, hint) in [("use", "/profile use"), ("use work", "/profile use"), ("show", "/profile show")] {
            match dispatch_slash(SlashCmd::Orchestrator, arg.into()) {
                KeyAction::OrchestratorUsage(msg) => assert!(msg.contains("removed") && msg.contains(hint), "{arg}: {msg}"),
                other => panic!("{arg}: got {other:?}"),
            }
        }
        for (arg, want) in [("use", ProfileCmd::Use(None)), ("use work", ProfileCmd::Use(Some("work".into()))),
            ("show", ProfileCmd::Show)] {
            assert_eq!(parse_profile_args(arg), Ok(want), "{arg}");
        }
        assert!(parse_profile_args("use ../x").is_err());
        assert!(parse_profile_args("show work").is_err());
        for bad in ["pool add raw-id", "pool add work/foo*", "pool add work/", "pool rm", "setup", "setup now", "show now"] {
            assert!(parse_orchestrator_args(bad).is_err(), "{bad}");
        }
        assert_eq!(account_pool_hint("work"), "Profile unchanged. Use /profile edit to select models from work." );
    }

    #[test]
    fn command_status_empty_sections_and_toggle_share_the_same_layout() {
        let summary = crate::session_gc::SessionSummary::new(&[], crate::config::SessionConfig::default());
        let sessions = line_texts(&sessions_status_lines(&summary, vec![], 80)).join("\n");
        assert!(sessions.starts_with("◆ Sessions\n"));
        assert!(sessions.contains("0 · 0 B") && sessions.contains("keep 30d, cap 500 MiB"));
        assert!(sessions.contains("No sessions on this machine yet."));

        let home = tempfile::tempdir().unwrap();
        let store = crate::memory::Store::at(home.path());
        let memory = memory_status_lines(&store.status(&Default::default(), ""), 100);
        let report = line_texts(&memory).join("\n");
        assert!(report.starts_with("◆ Memory\n"));
        assert!(report.contains("0 active · 0 archived · 0 in trash"));
        assert!(report.contains("0 waiting for /dream") && report.contains("general for this endpoint"));
        assert_eq!(memory.last().unwrap().spans.last().unwrap().style, STATUS_DIM);
        assert!(report.contains("No library entries yet"));

        let registry = crate::agent_registry::AgentRegistry::with_run_id(&Default::default(), "status-test".into());
        let usage = registry.worker_usage(&Default::default());
        let report = line_texts(&worker_usage_status_lines(Some(&usage), 80)).join("\n");
        assert!(report.starts_with("◆ Worker usage\n") && report.contains("0 tokens"));
        assert!(report.contains("unlimited") && report.contains("No worker usage recorded"));
        assert!(line_texts(&worker_usage_status_lines(None, 80)).join("\n").contains("No worker usage recorded"));

        for (enabled, label) in [(true, "on"), (false, "off")] {
            let lines = line_texts(&orchestrator_toggle_lines(enabled, 80));
            assert_eq!(lines, ["◆ Orchestrator", &format!("  Mode: {label}"), "  Takes effect from the next turn."]);
        }
    }

    #[test]
    fn command_status_populated_sections_keep_details() {
        let now = std::time::SystemTime::now();
        let files = [crate::session_gc::SessionFile {
            path: "/tmp/session.jsonl".into(), id: "0190aaaa-bbbb".into(), size: 1024,
            mtime: now, cwd: Some("/tmp/工程".into()), name: Some("实验".into()),
            protection: Some(crate::session_gc::Protection::Named),
        }];
        let summary = crate::session_gc::SessionSummary::new(&files, crate::config::SessionConfig { keep_days: 0, max_total_mb: 0 });
        let rows = crate::session_gc::format_list_rows(&files, now, None);
        let report = line_texts(&sessions_status_lines(&summary, rows, 80)).join("\n");
        for text in ["1 · 1.0 KiB", "keep off, cap off", "0190aaaa", "named", "/tmp/工程", "实验"] {
            assert!(report.contains(text), "missing {text:?}: {report}");
        }

        let memory = crate::memory::MemoryStatus {
            active: 1, archived: 2, trash: 3, full_disclosure: true,
            root: "/tmp/记忆/memory".into(), recent: vec!["2026-12-03 · notes · method · active · 记录".into()],
            pending_notes: 4,
        };
        let report = line_texts(&memory_status_lines(&memory, 80)).join("\n");
        for text in ["1 active · 2 archived · 3 in trash", "full for this endpoint", "4 waiting for /dream", "/tmp/记忆/memory", "Recent entries", "记录"] {
            assert!(report.contains(text), "missing {text:?}: {report}");
        }
        assert!(!report.contains("No library entries"));

        let registry = crate::agent_registry::AgentRegistry::with_run_id(&Default::default(), "status-test".into());
        registry.record_worker_usage("alpha", "org/worker", &serde_json::json!({
            "input_tokens": 7, "output_tokens": 3, "cache_read_tokens": 4, "cache_write_tokens": 2,
        }));
        let budget = crate::config::BudgetSection {
            max_tokens_per_run: Some(40), per_model_tokens: Some([("alpha/org/worker".into(), 14)].into()),
            ..Default::default()
        };
        let usage = registry.worker_usage(&budget);
        let report = line_texts(&worker_usage_status_lines(Some(&usage), 80)).join("\n");
        for text in ["10 tokens", "30 tokens remaining", "input 7 · output 3 · cache read 4 · cache write 2", "org/worker", "alpha/org/worker", "4 tokens remaining"] {
            assert!(report.contains(text), "missing {text:?}: {report}");
        }
    }

    #[test]
    fn command_status_narrow_layout_preserves_cjk_and_keeps_model_ids_whole_when_possible() {
        let mut block = StatusBlock::new("Orchestrator", 16, 18);
        let model = "acct/模型-v1";
        block.field("Model", model);
        let path = "/tmp/工程资料/记忆与回顾/档案.md";
        block.muted("Store", path);
        let lines = block.lines;
        let wrapped = |line: &Line| -> Vec<String> {
            wrap_scrollback(line, 16, Style::default()).into_iter().map(|row| {
                assert!(row.iter().map(|(_, columns)| columns).sum::<usize>() <= 16);
                row.into_iter().map(|(glyph, _)| glyph.content.into_owned()).collect()
            }).collect()
        };
        assert_eq!(line_text(&lines[1]), "  Model:");
        assert_eq!(wrapped(&lines[2])[0].trim(), model);
        let rows = wrapped(&lines[4]);
        assert!(rows.len() > 1);
        assert_eq!(rows.concat().trim(), path);
    }

    #[test]
    fn orchestrator_show_inherited_single_model_never_repeats_its_id() {
        let (home, store, _, ep) = crate::worker_routing::tests::fixture();
        let cfg = toml::from_str("[workers]\npool = []").unwrap();
        let routing = crate::worker_routing::WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        let id = crate::worker_routing::model_label(&ep.account_id, &ep.model);
        for width in [24, 80] {
            let report = line_texts(&routing_show_lines("default", (&ep.account_id, &ep.model), false, &cfg, &[], Some(&routing), width)).join("\n");
            assert_eq!(report.matches(&id).count(), 1, "{report}");
            assert!(!report.contains("Decision"), "fixed routing has no decision step: {report}");
            for text in ["empty (no listed alternatives)", "orchestrator model only (inherited)", "Routing:", "fixed"] {
                assert!(report.contains(text), "missing {text:?}: {report}");
            }
        }
    }

    #[test]
    fn orchestrator_show_distinguishes_offline_excluded_and_missing_models() {
        let (home, store, _, ep) = crate::worker_routing::tests::fixture();
        let mut cfg: crate::config::Config = toml::from_str(r#"
[orchestrator]
model = 'alpha/gpt-5.4'
preference = 'auto'
[orchestrator.decision]
base_url = 'http://127.0.0.1:9/v1'
model = 'jev-1.13.0'
key_env = 'NANOPI_TEST_UNSET_DECISION_KEY'
timeout_ms = 750
[workers]
pool = ['alpha/*', 'beta/org/custom', 'missing/m']
"#).unwrap();
        cfg.workers.as_mut().unwrap().project_pool = Some(vec!["alpha/gpt-5.4".parse().unwrap(), "missing/*".parse().unwrap()]);
        let lists = crate::discovery::snapshots(home.path(), &store, None).unwrap();
        let routing = crate::worker_routing::WorkerRouting::new(home.path(), store.clone(), &cfg, &ep).unwrap();
        for width in [24, 100] {
            let lines = routing_show_lines("test", ("alpha", "session-model"), true, &cfg, &lists, Some(&routing), width);
            let rows: Vec<_> = line_texts(&lines).into_iter().map(|line| line.trim().to_string()).collect();
            let report = rows.join("\n");
            for text in ["Profile:", "test", "Orchestrator:", "alpha/session-model", "Work preference:", "Auto",
                "Decision:", "SystemOne jev-1.13.0 @ 127.0.0.1:9", "NANOPI_TEST_UNSET_DECISION_KEY is not set; Auto falls back to random",
                "beta/org/custom\nunavailable: excluded by project pool", "missing/m\nunavailable: account not configured",
                "Project restriction\nalpha/gpt-5.4\nmissing/*", "Runtime roster\nalpha/gpt-5.4"] {
                assert!(report.contains(text), "missing {text:?}: {report}");
            }
        }
        assert!(pool_overlaps_project(&"alpha/*".parse().unwrap(), &["gpt-5.4".parse().unwrap()], "alpha"));
        assert!(!pool_overlaps_project(&"beta/*".parse().unwrap(), &["gpt-5.4".parse().unwrap()], "alpha"));
        assert!(validate_named_chat_model(home.path(), &store, &"unknown/gpt".parse().unwrap(), "alpha").unwrap_err().contains("Unknown account"));
        assert!(validate_named_chat_model(home.path(), &store, &"alpha/tts-1".parse().unwrap(), "alpha").unwrap_err().contains("not chat-capable"));
    }

    // ── /goal and /loop ─────────────────────────────────────────────

    #[test]
    fn goal_and_loop_commands_route_from_the_palette() {
        use crate::goal::GoalCmd;
        use crate::loops::LoopCmd;
        let cases: Vec<(&str, KeyAction)> = vec![
            ("/goal all tests pass", KeyAction::Goal(GoalCmd::Set("all tests pass".into()))),
            ("/goal", KeyAction::Goal(GoalCmd::Status)),
            ("/goal clear", KeyAction::Goal(GoalCmd::Clear)),
            ("/loop stop", KeyAction::Loop(LoopCmd::Stop)),
            (
                "/loop 5m check CI",
                KeyAction::Loop(LoopCmd::Start {
                    interval: Some(std::time::Duration::from_secs(300)),
                    prompt: Some("check CI".into()),
                }),
            ),
        ];
        for (typed, want) in cases {
            let mut app = mkapp();
            seed_input(&mut app, typed);
            let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert_eq!(format!("{got:?}"), format!("{want:?}"), "{typed}");
        }
        let mut app = mkapp();
        seed_input(&mut app, "/loop 0m x");
        let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(got, KeyAction::GoalLoopUsage(_)), "{got:?}");
    }

    #[test]
    fn a_goal_line_inside_a_message_sets_the_goal() {
        assert_eq!(split_inline_goal("/goal one line"), None, "one line: the palette's job");
        assert_eq!(
            split_inline_goal("1. A 2 保持现状\n/goal 镜像构建得小一点，然后跑起来"),
            Some(("1. A 2 保持现状".into(), "镜像构建得小一点，然后跑起来".into()))
        );
        assert_eq!(
            split_inline_goal("ok\n  /goal first\nsecond line"),
            Some(("ok".into(), "first\nsecond line".into()))
        );
        assert_eq!(split_inline_goal("/goal\nall tests pass"), Some((String::new(), "all tests pass".into())));
        // Not a /goal line.
        assert_eq!(split_inline_goal("see /goal docs\nthanks"), None);
        assert_eq!(split_inline_goal("a\n/goals are nice"), None);
        assert_eq!(split_inline_goal("a\n/goal   "), None);

        // Through the submit path, typed with Shift+Enter between lines.
        let mut app = mkapp();
        for c in "1. A 2".chars() {
            interpret_key(&mut app, KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        for c in "/goal build it small".chars() {
            interpret_key(&mut app, KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        match got {
            KeyAction::GoalInline { preamble, condition } => {
                assert_eq!((preamble.as_str(), condition.as_str()), ("1. A 2", "build it small"));
            }
            other => panic!("expected GoalInline, got {other:?}"),
        }
        // A multi-line message that starts with /goal keeps every line.
        let mut app = mkapp();
        for c in "/goal tests pass".chars() {
            interpret_key(&mut app, KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        for c in "and lint is clean".chars() {
            interpret_key(&mut app, KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            format!("{got:?}"),
            format!("{:?}", KeyAction::Goal(crate::goal::GoalCmd::Set("tests pass\nand lint is clean".into())))
        );
    }

    #[test]
    fn goal_and_loop_names_are_reserved_from_plugins() {
        assert!(crate::command::RESERVED_COMMAND_NAMES.contains(&"goal"));
        assert!(crate::command::RESERVED_COMMAND_NAMES.contains(&"loop"));
    }

    #[test]
    fn esc_on_an_empty_idle_prompt_stops_a_loop() {
        let mut app = mkapp();
        // No loop: Esc only arms the fork picker's double tap.
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Esc)), KeyAction::Nothing));
        let mut app = mkapp();
        app.loop_state = Some(crate::loops::LoopState::new(
            None,
            crate::loops::Pace::SelfPaced,
            std::time::Instant::now(),
        ));
        assert!(matches!(
            interpret_key(&mut app, key(KeyCode::Esc)),
            KeyAction::Loop(crate::loops::LoopCmd::Stop)
        ));
        // Mid-turn, Esc still cancels the turn.
        app.status = Status::Streaming;
        assert!(matches!(interpret_key(&mut app, key(KeyCode::Esc)), KeyAction::CancelTurn));
    }

    // ── /goal's preflight alignment interview ───────────────────────

    /// Feed the interview's next report into the app the way the task
    /// would, then run one tick.
    fn prep_done(app: &mut App, outcome: crate::goal::InterviewOutcome) -> GoalPrepTick {
        app.goal_prep
            .as_ref()
            .expect("an interview must be in progress")
            .tx
            .send(crate::goal::InterviewEvent::Done(outcome))
            .unwrap();
        goal_prep_tick(app, true)
    }

    fn a_confirmed_agreement() -> crate::goal::Agreement {
        crate::goal::Agreement {
            outcome: "make the build fast".into(),
            out_of_scope: vec!["commits and pushes".into()],
            assumptions: vec![],
            criteria: vec![crate::goal::Criterion {
                requirement: "make the build fast".into(),
                evidence: "`cargo build` output under 10s".into(),
            }],
            confirmed: true,
        }
    }

    /// `/goal <condition>` starts an interview, not a turn: the goal
    /// does not exist, the status says so, and nothing can drive a turn
    /// until the confirmation arrives.
    #[test]
    fn a_goal_waits_for_the_alignment_interview_and_its_confirmation() {
        let mut app = mkapp();
        let lines = begin_goal_prep(&mut app, "make the build fast".into(), String::new(), crate::goal::Scout::default());
        assert!(lines.iter().any(|(l, _)| l.contains("goal not set yet")));
        assert!(app.goal.is_none(), "no goal before the confirmation");
        assert!(!unattended_automation_turn(&app), "the user is at the keyboard, ask_user stays");
        assert!(goal_status_lines(&app, std::time::Instant::now())[0].contains("aligning goal"));
        // No kickoff yet: a tick with nothing to report starts nothing.
        assert!(goal_prep_tick(&mut app, true).kickoff.is_none());
        // The agreement being displayed still starts nothing.
        app.goal_prep
            .as_ref()
            .unwrap()
            .tx
            .send(crate::goal::InterviewEvent::Lines(vec!["◎ goal agreement".into()]))
            .unwrap();
        let tick = goal_prep_tick(&mut app, true);
        assert!(tick.kickoff.is_none() && app.goal.is_none());
        assert_eq!(tick.lines[0].0, "◎ goal agreement");

        // The confirmation: now — and only now — the goal exists, with
        // the agreement, and its kickoff carries the criteria.
        let agreement = a_confirmed_agreement();
        let tick = prep_done(&mut app, crate::goal::InterviewOutcome::Confirmed(agreement.clone()));
        let g = app.goal.as_ref().expect("the confirmed goal must be set");
        assert_eq!(g.agreement.as_ref(), Some(&agreement));
        let kickoff = tick.kickoff.expect("the kickoff prompt starts the first turn");
        assert!(kickoff.starts_with("Goal: make the build fast"));
        assert!(kickoff.contains("`cargo build` output under 10s"), "{kickoff}");
        assert!(kickoff.contains("commits and pushes"), "{kickoff}");
        assert!(tick.lines.iter().any(|(l, _)| l.contains("goal set")));
        assert!(app.goal_prep.is_none());
        // And the same goal now counts as unattended automation.
        assert!(unattended_automation_turn(&app));
    }

    /// Confirmed while a turn is still running: the goal exists but must
    /// not be judged by that turn, so it waits paused for an idle tick.
    #[test]
    fn a_confirmation_during_a_turn_waits_for_it_to_end() {
        let mut app = mkapp();
        app.status = Status::Streaming;
        begin_goal_prep(&mut app, "make the build fast".into(), String::new(), crate::goal::Scout::default());
        app.goal_prep
            .as_ref()
            .unwrap()
            .tx
            .send(crate::goal::InterviewEvent::Done(crate::goal::InterviewOutcome::Confirmed(
                a_confirmed_agreement(),
            )))
            .unwrap();
        let tick = goal_prep_tick(&mut app, false);
        assert!(tick.kickoff.is_some(), "the kickoff is ready, the turn is not");
        let g = app.goal.as_ref().unwrap();
        assert!(g.paused.as_deref().is_some_and(|p| p.contains("running turn")), "{:?}", g.paused);
        assert!(!unattended_automation_turn(&app), "a waiting goal drives nothing");
        // The running turn ending must not spawn a verdict for the new goal.
        assert!(goal_status_lines(&app, std::time::Instant::now()).iter().any(|l| l.contains("paused")));
    }

    /// An inline `/goal` line keeps its preamble out of the first turn
    /// until the interview confirms.
    #[test]
    fn an_inline_goal_sends_its_preamble_only_after_the_confirmation() {
        let mut app = mkapp();
        begin_goal_prep(&mut app, "make the build fast".into(), "1. keep the CLI stable".into(), crate::goal::Scout::default());
        assert!(app.goal.is_none());
        let tick = prep_done(&mut app, crate::goal::InterviewOutcome::Confirmed(a_confirmed_agreement()));
        let kickoff = tick.kickoff.unwrap();
        assert!(kickoff.starts_with("1. keep the CLI stable\n\nGoal: make the build fast"), "{kickoff}");
    }

    /// Cancelling — Esc, `/goal clear`, or the questions being answered
    /// with Esc — starts nothing and puts the replaced goal back.
    #[test]
    fn cancelling_the_interview_starts_nothing_and_restores_the_previous_goal() {
        let mut app = mkapp();
        let mut previous = crate::goal::Goal::new("tests pass".into(), 0, 1);
        previous.turns_evaluated = 2;
        app.goal = Some(previous);
        let lines = begin_goal_prep(&mut app, "make the build fast".into(), String::new(), crate::goal::Scout::default());
        assert!(lines.iter().any(|(l, _)| l.contains("tests pass")), "{lines:?}");
        assert!(app.goal.is_none(), "the previous goal must not drive turns meanwhile");

        let tick = prep_done(&mut app, crate::goal::InterviewOutcome::Cancelled("you cancelled".into()));
        assert!(tick.kickoff.is_none(), "nothing may start");
        let g = app.goal.as_ref().expect("the previous goal is back");
        assert_eq!(g.condition, "tests pass");
        assert_eq!(g.turns_evaluated, 2);
        assert!(g.paused.is_none(), "it was live, so it resumes");
        assert!(tick.lines.iter().any(|(l, _)| l.contains("previous goal is still set")));
    }

    /// A headless-shaped refusal (no UI to ask) must not start the goal
    /// either, and says what to do instead.
    #[test]
    fn an_unavailable_interview_does_not_start_the_goal() {
        let mut app = mkapp();
        begin_goal_prep(&mut app, "make the build fast".into(), String::new(), crate::goal::Scout::default());
        let tick = prep_done(&mut app, crate::goal::InterviewOutcome::Unavailable("no interactive UI".into()));
        assert!(app.goal.is_none() && tick.kickoff.is_none());
        assert!(tick.lines.iter().any(|(l, _)| l.contains("needs an interactive session")));
        assert!(tick.lines.iter().any(|(l, _)| l.contains("nothing was started")));
    }

    /// Esc on an empty idle prompt aborts the interview; mid-turn it
    /// still cancels the turn.
    #[test]
    fn esc_aborts_the_alignment_interview() {
        let mut app = mkapp();
        begin_goal_prep(&mut app, "make the build fast".into(), String::new(), crate::goal::Scout::default());
        assert!(matches!(
            interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            KeyAction::CancelGoalPrep
        ));
        app.status = Status::Streaming;
        assert!(matches!(
            interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            KeyAction::CancelTurn
        ));
    }

    /// The agreement is what `/goal` status and the next turn prompt
    /// read from; a goal without one (an old session) still works.
    #[test]
    fn status_shows_the_agreement_and_the_turn_prompt_carries_it() {
        let now = std::time::Instant::now();
        let mut app = mkapp();
        let mut g = crate::goal::Goal::new("make the build fast".into(), 0, 1);
        g.agreement = Some(a_confirmed_agreement());
        assert!(g.turn_prompt().contains("`cargo build` output under 10s"));
        app.goal = Some(g);
        let lines = goal_status_lines(&app, now);
        assert_eq!(lines[0], "◎ goal: make the build fast");
        assert!(lines.iter().any(|l| l.contains("evidence: `cargo build` output under 10s")), "{lines:?}");
        // A legacy goal: no agreement, the old prompt shape.
        app.goal = Some(crate::goal::Goal::new("c".into(), 0, 1));
        assert!(goal_status_lines(&app, now).len() >= 2);
        assert!(!app.goal.as_ref().unwrap().turn_prompt().contains("Goal agreement"));
    }

    #[test]
    fn goal_status_and_footer() {
        let now = std::time::Instant::now();
        let mut app = mkapp();
        assert_eq!(goal_status_lines(&app, now)[0], "No goal set.");
        assert!(goal_loop_segments(&app, now).is_empty());

        let mut g = crate::goal::Goal::new("tests pass".into(), 0, 1);
        g.turns_evaluated = 2;
        g.last_reason = Some("1 test fails".into());
        app.goal = Some(g);
        let lines = goal_status_lines(&app, now);
        assert_eq!(lines[0], "◎ goal: tests pass");
        assert!(lines[1].contains("2 turn(s) evaluated"), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("last check: 1 test fails")));
        assert!(goal_loop_segments(&app, now)[0].starts_with("◎ goal "));
        app.goal.as_mut().unwrap().paused = Some("x".into());
        assert_eq!(goal_loop_segments(&app, now), ["◎ goal paused"]);
        assert!(goal_status_lines(&app, now).iter().any(|l| l.contains("paused: x")));

        app.goal = None;
        app.goal_done = Some(crate::goal::Finished {
            condition: "tests pass".into(),
            achieved: true,
            reason: "all green".into(),
            elapsed: std::time::Duration::from_secs(90),
            turns: 3,
            tokens: 1234,
        });
        let lines = goal_status_lines(&app, now);
        assert!(lines[0].contains("last goal achieved: tests pass"), "{lines:?}");
        assert!(lines[1].contains("3 turn(s)") && lines[1].contains("all green"));
    }

    #[test]
    fn loop_status_and_footer() {
        let now = std::time::Instant::now();
        let mut app = mkapp();
        assert_eq!(loop_status_lines(&app, now)[0], "No loop running.");
        let mut l = crate::loops::LoopState::new(
            Some("check CI".into()),
            crate::loops::Pace::Fixed(std::time::Duration::from_secs(300)),
            now,
        );
        l.fired(now);
        app.loop_state = Some(l);
        let lines = loop_status_lines(&app, now);
        assert!(lines[0].contains("every 5m") && lines[0].contains("check CI"), "{lines:?}");
        assert_eq!(goal_loop_segments(&app, now), ["⟳ loop 5m · next 5m00s"]);
        app.loop_state.as_mut().unwrap().next_fire = None;
        assert_eq!(goal_loop_segments(&app, now), ["⟳ loop 5m · running"]);
    }

    #[test]
    fn footer_shows_the_goal_fitted_to_the_line() {
        use unicode_width::UnicodeWidthStr;
        let mut app = mkapp();
        assert_eq!(footer_brief(&app, 200), None);
        app.goal = Some(crate::goal::Goal::new("all tests\n  pass".into(), 0, 1));
        assert_eq!(footer_brief(&app, 200).as_deref(), Some("  · ◎ all tests pass"));
        // Too long: cut with an ellipsis, never wider than the room.
        app.goal = Some(crate::goal::Goal::new("清理磁盘直到根分区可用空间超过一百GB并且报告每一项释放的空间".into(), 0, 1));
        let b = footer_brief(&app, 30).unwrap();
        assert!(b.ends_with('…'), "{b}");
        assert!(b.width() <= 30, "{b} is {} wide", b.width());
        assert_eq!(footer_brief(&app, 9), None, "no room, no sliver");
        // No goal: the loop's prompt.
        app.goal = None;
        app.loop_state = Some(crate::loops::LoopState::new(Some("check CI".into()), crate::loops::Pace::SelfPaced, std::time::Instant::now()));
        assert_eq!(footer_brief(&app, 200).as_deref(), Some("  · ⟳ check CI"));
    }

    #[test]
    fn background_needs_a_goal_or_loop() {
        let mut app = mkapp();
        assert!(background_refusal(&app).unwrap().contains("nothing to run"));
        app.goal = Some(crate::goal::Goal::new("c".into(), 0, 1));
        assert_eq!(background_refusal(&app), None);
        // A paused goal alone has nothing to run.
        app.goal.as_mut().unwrap().paused = Some("x".into());
        assert!(background_refusal(&app).is_some());
        app.loop_state = Some(crate::loops::LoopState::new(None, crate::loops::Pace::SelfPaced, std::time::Instant::now()));
        assert_eq!(background_refusal(&app), None);
        app.background_pending = true;
        assert!(background_refusal(&app).unwrap().contains("already"));
        assert!(goal_loop_segments(&app, std::time::Instant::now())[0].contains("to background"));
    }

    #[test]
    fn effort_command_parses_and_routes() {
        use crate::agent::thinking::ThinkingLevel as L;
        assert_eq!(parse_effort_args(""), Ok(EffortCmd::Show));
        assert_eq!(parse_effort_args("HIGH"), Ok(EffortCmd::Set(Some(L::High))));
        assert_eq!(parse_effort_args("xhigh"), Ok(EffortCmd::Set(Some(L::Xhigh))));
        assert_eq!(parse_effort_args("max"), Ok(EffortCmd::Set(Some(L::Max))));
        assert_eq!(parse_effort_args("minimal"), Ok(EffortCmd::Set(Some(L::Minimal))));
        for a in ["auto", "default", "off"] {
            assert_eq!(parse_effort_args(a), Ok(EffortCmd::Set(None)), "{a}");
        }
        assert!(parse_effort_args("ultra").unwrap_err().contains("usage: /effort"));
        let mut app = mkapp();
        seed_input(&mut app, "/effort high");
        let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(got, KeyAction::Effort(EffortCmd::Set(Some(L::High)))), "{got:?}");
        assert!(crate::command::RESERVED_COMMAND_NAMES.contains(&"effort"));
        assert_eq!(effort_label(None), "auto");
        assert_eq!(effort_label(Some(L::Minimal)), "minimal (= low)");
    }

    #[test]
    fn background_command_routes() {
        let mut app = mkapp();
        seed_input(&mut app, "/background list");
        let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(got, KeyAction::Background(ref a) if a == "list"), "{got:?}");
        assert!(crate::command::RESERVED_COMMAND_NAMES.contains(&"background"));
    }

    /// `schedule_wakeup` is on the agent exactly while a self-paced loop
    /// runs, and comes back if a rebuild dropped it.
    #[test]
    fn wakeup_tool_follows_the_loop() {
        let dir = tmp_dir();
        let agent = agent_with_id(&dir, "sess-loop", HooksConfig::default());
        let slot = Arc::new(Mutex::new(Some(agent)));
        let mut app = mkapp();
        let has = |slot: &Arc<Mutex<Option<Agent>>>| {
            let g = slot.try_lock().unwrap();
            let a = g.as_ref().unwrap();
            (
                a.registry.get(crate::loops::TOOL_NAME).is_some(),
                a.context.tools.iter().any(|t| t.name == crate::loops::TOOL_NAME),
            )
        };
        sync_wakeup_tool(&mut app, &slot, None);
        assert_eq!(has(&slot), (false, false));
        sync_wakeup_tool(&mut app, &slot, Some(crate::loops::Pace::SelfPaced));
        assert_eq!(has(&slot), (true, true));
        assert!(app.wakeup_tool_on);
        // A rebuild drops it; the next idle tick puts it back.
        {
            let mut g = slot.try_lock().unwrap();
            let a = g.as_mut().unwrap();
            a.registry.remove(crate::loops::TOOL_NAME);
            a.context.tools = a.registry.all_specs();
        }
        sync_wakeup_tool(&mut app, &slot, Some(crate::loops::Pace::SelfPaced));
        assert_eq!(has(&slot), (true, true));
        sync_wakeup_tool(&mut app, &slot, None);
        assert_eq!(has(&slot), (false, false));
        assert!(!app.wakeup_tool_on);
    }

    #[test]
    fn orchestrator_toggle_updates_context_tools() {
        let dir = tmp_dir();
        let mut agent = agent_with_id(&dir, "sess-orch", HooksConfig::default());
        // Seed the Agent the way `build_fresh` would: a non-orchestrator
        // registry + prompt, so the "off" path has something real to
        // restore.
        agent.context.tools = agent.registry.all_specs();
        let before_names = agent.registry.names();
        let before_prompt = crate::agent::build::compose_system_prompt(
            &agent.cwd,
            &before_names,
            &agent.skills,
            agent.no_context_files,
            &agent.prompt_overrides,
        );
        agent.set_system_base(before_prompt.clone());

        let mut app = mkapp();
        apply_orchestrator_mode(&mut app, &mut agent, true);

        let mut after_names = agent.registry.names();
        after_names.sort();
        assert_eq!(after_names, interactive_orchestrator_names());
        let mut tool_spec_names: Vec<String> =
            agent.context.tools.iter().map(|s| s.name.clone()).collect();
        tool_spec_names.sort();
        assert_eq!(tool_spec_names, after_names);
        assert!(
            agent.system_base.as_deref().unwrap().contains("orchestrator")
                || agent
                    .system_base
                    .as_deref()
                    .unwrap()
                    .to_lowercase()
                    .contains("coordinat"),
            "{:?}",
            agent.system_base
        );

        apply_orchestrator_mode(&mut app, &mut agent, false);
        let mut restored_names = agent.registry.names();
        restored_names.sort();
        let mut before_names_sorted = before_names.clone();
        before_names_sorted.sort();
        assert_eq!(restored_names, before_names_sorted);
        let mut tool_spec_names_after: Vec<String> =
            agent.context.tools.iter().map(|s| s.name.clone()).collect();
        tool_spec_names_after.sort();
        assert_eq!(tool_spec_names_after, before_names_sorted);
        assert_eq!(agent.system_base.as_deref(), Some(before_prompt.as_str()));
    }

    #[test]
    fn orchestrator_toggle_on_twice_is_idempotent() {
        let dir = tmp_dir();
        let mut agent = agent_with_id(&dir, "sess-orch2", HooksConfig::default());
        agent.context.tools = agent.registry.all_specs();
        let before_names = agent.registry.names();

        let mut app = mkapp();
        apply_orchestrator_mode(&mut app, &mut agent, true);
        // Calling "on" again must not stash the (already orchestrator)
        // registry as "the original".
        apply_orchestrator_mode(&mut app, &mut agent, true);
        apply_orchestrator_mode(&mut app, &mut agent, false);
        let mut restored = agent.registry.names();
        restored.sort();
        let mut expected = before_names.clone();
        expected.sort();
        assert_eq!(
            restored, expected,
            "double on-then-off must restore the real original registry"
        );
    }

    #[test]
    fn orchestrator_toggle_does_not_touch_running_agents() {
        let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
        let agents_root = tempfile::tempdir().unwrap();
        let (id, dir) = reg.reserve(agents_root.path()).expect("reserve");
        std::fs::write(dir.join("brief.md"), "---\nlabel: alpha\n---\n").unwrap();
        let before = reg.snapshot();
        let before_entry = before.iter().find(|e| e.id == id).cloned();

        let agent_dir = tmp_dir();
        let mut agent = agent_with_id(&agent_dir, "sess-orch3", HooksConfig::default());
        let mut app = mkapp();
        apply_orchestrator_mode(&mut app, &mut agent, true);
        apply_orchestrator_mode(&mut app, &mut agent, false);

        let after = reg.snapshot();
        let after_entry = after.iter().find(|e| e.id == id).cloned();
        assert_eq!(
            before_entry.map(|e| e.state),
            after_entry.map(|e| e.state),
            "toggling orchestrator mode must never touch AgentRegistry"
        );
    }

    #[test]
    fn try_apply_orchestrator_toggle_refuses_mid_turn_without_flipping_flag() {
        // CR-02: a toggle attempted while the Agent is out of
        // `agent_slot` (turn in flight) must neither silently flip
        // `app.orchestrator` nor report success — it must refuse and
        // leave the flag exactly as it was.
        let mut app = mkapp();
        assert!(!app.orchestrator);

        let outcome = try_apply_orchestrator_toggle(&mut app, None, true);
        assert_eq!(outcome, OrchestratorToggleOutcome::RefusedBusy);
        assert!(
            !app.orchestrator,
            "a refused toggle must not flip app.orchestrator"
        );

        // Once the Agent is back in the slot, the toggle must succeed.
        let dir = tmp_dir();
        let mut agent = agent_with_id(&dir, "sess-cr02", HooksConfig::default());
        let outcome = try_apply_orchestrator_toggle(&mut app, Some(&mut agent), true);
        assert_eq!(outcome, OrchestratorToggleOutcome::Applied);
        assert!(app.orchestrator);
    }

    #[test]
    fn try_apply_orchestrator_toggle_is_noop_when_value_unchanged() {
        let mut app = mkapp();
        let outcome = try_apply_orchestrator_toggle(&mut app, None, false);
        assert_eq!(outcome, OrchestratorToggleOutcome::Unchanged);
        assert!(!app.orchestrator);
    }

    #[test]
    fn reload_extensions_guarded_leaves_restricted_registry_live_and_updates_saved() {
        // WR-01: `/reload`'s extension step must not register plugin
        // tools straight into the orchestrator-restricted (closed-list)
        // registry. Simulate the guarded path and assert the live
        // registry is still exactly `ToolRegistry::orchestrator()` names
        // afterward, and `saved_registry` (what "off" restores) is kept
        // up to date rather than dropped.
        let dir = tmp_dir();
        let mut agent = agent_with_id(&dir, "sess-wr01", HooksConfig::default());
        let original_names = {
            let mut n = agent.registry.names();
            n.sort();
            n
        };

        let mut app = mkapp();
        apply_orchestrator_mode(&mut app, &mut agent, true);
        assert!(app.saved_registry.is_some());

        let report = reload_extensions_guarded(&mut app, &mut agent, &[]);
        // No wasm feature / no extensions configured here, so nothing
        // loads — the point is the registry swap-and-restore bookkeeping,
        // not actual plugin loading (that is covered by `agent_spawn.rs`
        // integration tests with the `wasm` feature).
        let _ = report;

        let mut live_names = agent.registry.names();
        live_names.sort();
        assert_eq!(
            live_names,
            interactive_orchestrator_names(),
            "the live registry must stay the orchestrator closed list after a guarded reload"
        );
        let mut tool_spec_names: Vec<String> =
            agent.context.tools.iter().map(|s| s.name.clone()).collect();
        tool_spec_names.sort();
        assert_eq!(
            tool_spec_names, live_names,
            "context.tools must be resynced to the restricted registry, not the saved one"
        );

        // Toggling off must restore the saved registry (updated by the
        // guarded reload), not the orchestrator-restricted one.
        apply_orchestrator_mode(&mut app, &mut agent, false);
        let mut restored_names = agent.registry.names();
        restored_names.sort();
        assert_eq!(
            restored_names, original_names,
            "saved_registry must still round-trip back to the pre-orchestrator set"
        );
    }

    #[test]
    fn reload_resyncs_system_prompt_to_orchestrator_mode() {
        // CR-01: `/reload` must recompose the system prompt with
        // `compose_system_prompt_mode(.., app.orchestrator)`, matching the
        // other rebuild sites (`/new`, `/resume`, `/import`, `/fork`),
        // rather than unconditionally using the plain non-orchestrator
        // template. This test pins the composition call directly (the
        // same expression `handle_reload` uses) since `handle_reload`
        // itself has no test seam (`Term` is not a `TestBackend`).
        let dir = tmp_dir();
        let agent = agent_with_id(&dir, "sess-cr01", HooksConfig::default());
        let mut app = mkapp();
        app.orchestrator = true;

        let tool_names = agent.registry.names();
        // The helper `handle_reload` calls, not a copy of its body.
        let base = orchestrator_aware_base_prompt(&agent, app.orchestrator);
        let non_orchestrator_base = crate::agent::build::compose_system_prompt(
            &agent.cwd,
            &tool_names,
            &agent.skills,
            agent.no_context_files,
            &agent.prompt_overrides,
        );
        assert_ne!(
            base, non_orchestrator_base,
            "orchestrator-mode reload must not fall back to the plain template"
        );
    }

    fn echo_catalogue() -> Vec<crate::mcp::catalogue::CatalogueEntry> {
        vec![crate::mcp::catalogue::CatalogueEntry {
            name: "mcp__demo__echo".to_string(),
            description: "Echoes its input.".to_string(),
        }]
    }

    /// Every path that recomposes the orchestrator prompt must carry the
    /// MCP catalogue. `/new`, `/resume`, `/import`, `/fork` and startup
    /// all rebuild the Agent and then run `apply_orchestrator_mode`;
    /// `/reload` recomposes through the same helper. So: the toggle on,
    /// a toggle off and back on, and the reload expression.
    #[test]
    fn every_orchestrator_recompose_carries_the_mcp_catalogue() {
        crate::mcp::catalogue::with_catalogue(echo_catalogue(), || {
            let dir = tmp_dir();
            let mut agent = agent_with_id(&dir, "sess-mcp-cat", HooksConfig::default());
            agent.context.tools = agent.registry.all_specs();
            let mut app = mkapp();

            apply_orchestrator_mode(&mut app, &mut agent, true);
            assert!(
                agent.context.system.as_deref().unwrap().contains("mcp__demo__echo"),
                "startup / new / resume / import / fork: {:?}",
                agent.context.system
            );
            // The registry is still exactly the orchestrator closed list:
            // the catalogue is text for the model, never a callable.
            assert_eq!(
                agent.registry.names(),
                interactive_orchestrator_names()
            );

            // /reload: same registry, recomposed in place.
            agent.set_system_base(String::from("stale"));
            let base = orchestrator_aware_base_prompt(&agent, true);
            agent.set_system_base(base);
            assert!(agent.context.system.as_deref().unwrap().contains("mcp__demo__echo"));

            // Out of orchestrator mode the agent has the tools itself.
            apply_orchestrator_mode(&mut app, &mut agent, false);
            assert!(!agent.context.system.as_deref().unwrap().contains("mcp__demo__echo"));
            apply_orchestrator_mode(&mut app, &mut agent, true);
            assert!(agent.context.system.as_deref().unwrap().contains("mcp__demo__echo"));
        });
    }

    /// `ask_user` exists only while the TUI agent is the orchestrator:
    /// on adds it on top of the closed list, off restores a registry
    /// without it.
    #[test]
    fn ask_user_is_registered_only_in_tui_orchestrator_mode() {
        let dir = tmp_dir();
        let mut agent = agent_with_id(&dir, "sess-ask-reg", HooksConfig::default());
        assert!(agent.registry.get("ask_user").is_none());
        let mut app = mkapp();
        apply_orchestrator_mode(&mut app, &mut agent, true);
        assert!(agent.registry.get("ask_user").is_some());
        assert!(agent.context.tools.iter().any(|t| t.name == "ask_user"));
        assert!(agent.system_base.as_deref().unwrap().contains("ask_user"));
        apply_orchestrator_mode(&mut app, &mut agent, false);
        assert!(agent.registry.get("ask_user").is_none());
        assert!(agent.context.tools.iter().all(|t| t.name != "ask_user"));
        assert!(rebuild_registry(&app).get("ask_user").is_none());
    }

    /// Unattended /goal and /loop turns hide `ask_user` from the
    /// request's tool schemas; normal interactive turns (no automation,
    /// a paused goal, a chat turn between loop iterations) restore it.
    /// The registry itself is untouched either way.
    #[test]
    fn ask_user_schema_hidden_only_for_unattended_automation_turns() {
        let dir = tmp_dir();
        let mut agent = agent_with_id(&dir, "sess-ask-auto", HooksConfig::default());
        let mut app = mkapp();
        apply_orchestrator_mode(&mut app, &mut agent, true);
        let has = |a: &Agent| a.context.tools.iter().any(|t| t.name == "ask_user");
        assert!(!unattended_automation_turn(&app));

        // /goal active: hidden.
        app.goal = Some(crate::goal::Goal::new("done".into(), 0, 1));
        assert!(unattended_automation_turn(&app));
        set_ask_user_schema_visible(&mut agent, !unattended_automation_turn(&app));
        assert!(!has(&agent));
        assert!(agent.registry.get("ask_user").is_some(), "registry keeps the tool");
        let n = agent.context.tools.len();
        set_ask_user_schema_visible(&mut agent, false);
        assert_eq!(agent.context.tools.len(), n, "idempotent");

        // Goal paused for manual input: restored.
        app.goal.as_mut().unwrap().paused = Some("x".into());
        assert!(!unattended_automation_turn(&app));
        set_ask_user_schema_visible(&mut agent, !unattended_automation_turn(&app));
        assert!(has(&agent));
        set_ask_user_schema_visible(&mut agent, true);
        assert_eq!(agent.context.tools.iter().filter(|t| t.name == "ask_user").count(), 1);

        // /loop iteration: hidden; a chat turn between iterations, or
        // after the loop ends: restored.
        app.goal = None;
        app.loop_state = Some(crate::loops::LoopState::new(Some("check".into()), crate::loops::Pace::SelfPaced, std::time::Instant::now()));
        app.loop_turn = true;
        assert!(unattended_automation_turn(&app));
        set_ask_user_schema_visible(&mut agent, !unattended_automation_turn(&app));
        assert!(!has(&agent));
        app.loop_turn = false;
        assert!(!unattended_automation_turn(&app));
        app.loop_turn = true;
        app.loop_state = None;
        assert!(!unattended_automation_turn(&app));
        set_ask_user_schema_visible(&mut agent, !unattended_automation_turn(&app));
        assert!(has(&agent));

        // Without ask_user registered (orchestrator off, like print
        // mode's generic registries), nothing is ever added.
        apply_orchestrator_mode(&mut app, &mut agent, false);
        set_ask_user_schema_visible(&mut agent, true);
        assert!(!has(&agent));
    }

    /// A stale `ask_user` call during automation fails fast with the
    /// actionable message and never opens the overlay; once automation
    /// is over the same tool prompts normally again.
    #[tokio::test]
    async fn stale_ask_user_during_automation_never_opens_and_restores_after() {
        let mut app = mkapp();
        app.ask_user_tool.set_unattended(true);
        let tool = app.ask_user_tool.clone();
        let out = crate::tool::Tool::execute(
            &tool,
            serde_json::json!({"questions": [{"id": "q", "title": "T", "question": "Which?",
                "multi_select": false, "options": [{"id": "a", "label": "A"}, {"id": "b", "label": "B"}]}]}),
            &crate::tool::ToolContext { cwd: std::path::PathBuf::from("/tmp") },
        )
        .await
        .unwrap();
        assert!(out.is_error && out.content.contains("unattended /goal or /loop"), "{}", out.content);
        settle().await;
        assert_eq!(ask_user_tick(&mut app), AskUserTick::Nothing);
        assert!(app.ask_user.is_none());

        // Restored: the next interactive turn clears the flag.
        app.ask_user_tool.set_unattended(false);
        let pending = ask_request(&app);
        settle().await;
        // A request queued just before automation started is answered
        // `cancelled` instead of opening a prompt.
        app.ask_user_tool.set_unattended(true);
        assert_eq!(ask_user_tick(&mut app), AskUserTick::Nothing);
        assert_eq!(pending.await.unwrap(), crate::tool::ask_user::AskUserReply::Cancelled);
        app.ask_user_tool.set_unattended(false);
        let pending = ask_request(&app);
        settle().await;
        assert_eq!(ask_user_tick(&mut app), AskUserTick::Opened);
        pending.abort();
    }

    fn ask_request(app: &App) -> tokio::task::JoinHandle<crate::tool::ask_user::AskUserReply> {
        let tool = app.ask_user_tool.clone();
        tokio::spawn(async move {
            tool.ask(&serde_json::json!({"questions": [{"id": "q", "title": "T", "question": "Which?",
                "multi_select": false, "options": [{"id": "a", "label": "A"}, {"id": "b", "label": "B"}]}]}))
                .await
                .unwrap()
        })
    }

    async fn settle() {
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn ask_user_overlay_answers_owns_keys_and_draws_in_the_dock() {
        let mut app = mkapp();
        let pending = ask_request(&app);
        settle().await;
        assert_eq!(ask_user_tick(&mut app), AskUserTick::Opened);
        assert!(app.ask_user.is_some());
        assert_eq!(wanted_dock_height(&app), crate::mode::ask_user::AskView::wanted_height(app.term_rows, DOCK_HEIGHT));
        // Esc on an untouched prompt cancels instead of interrupting the turn.
        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        assert_eq!(ask_user_key(&mut app, key(KeyCode::Down)), AskUserKey::Consumed);
        assert_eq!(ask_user_key(&mut app, key(KeyCode::Enter)), AskUserKey::Consumed);
        match ask_user_key(&mut app, key(KeyCode::Enter)) {
            AskUserKey::Closed { lines, submitted: true, pass_through: false } => assert_eq!(lines, vec!["T → B"]),
            other => panic!("{other:?}"),
        }
        assert!(app.ask_user.is_none());
        let reply = pending.await.unwrap();
        assert_eq!(reply.to_json(), serde_json::json!({"status": "answered", "answers": {"q": {"selected": ["b"], "other": null}}}));
    }

    #[tokio::test]
    async fn ask_user_ctrl_c_cancels_and_passes_through() {
        let mut app = mkapp();
        let pending = ask_request(&app);
        settle().await;
        ask_user_tick(&mut app);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(matches!(ask_user_key(&mut app, ctrl_c), AskUserKey::Closed { submitted: false, pass_through: true, .. }));
        assert_eq!(pending.await.unwrap(), crate::tool::ask_user::AskUserReply::Cancelled);
    }

    #[tokio::test]
    async fn ask_user_overlay_withdrawn_when_turn_cancelled_and_waits_for_other_prompts() {
        let mut app = mkapp();
        // Another full-dock overlay is open: the request waits.
        app.profile_editor = Some(crate::mode::profile_editor::tests::editor());
        let pending = ask_request(&app);
        settle().await;
        assert_eq!(ask_user_tick(&mut app), AskUserTick::Nothing);
        assert!(app.ask_user.is_none());
        app.profile_editor = None;
        assert_eq!(ask_user_tick(&mut app), AskUserTick::Opened);
        // The turn is cancelled: the tool future is dropped.
        pending.abort();
        let _ = pending.await;
        assert_eq!(ask_user_tick(&mut app), AskUserTick::Withdrawn);
        assert!(app.ask_user.is_none());
        // A request whose call is already gone never opens.
        let gone = ask_request(&app);
        settle().await;
        gone.abort();
        let _ = gone.await;
        assert_eq!(ask_user_tick(&mut app), AskUserTick::Nothing);
    }

    /// `/feedback off|on` never changes the live tool schema or prompt:
    /// reviews run in the background, not through a tool.
    #[test]
    fn feedback_switch_leaves_live_tools_and_prompt_alone() {
        let _home = crate::TempNanopiHome::new();
        if std::env::var_os("NANOPI_FEEDBACK").is_some() {
            return;
        }
        crate::feedback::test_switch::read_file();
        let dir = tmp_dir();
        let mut agent = agent_with_id(&dir, "sess-fb-switch", HooksConfig::default());
        agent.registry = crate::tool::ToolRegistry::standard_with_control();
        let mut app = mkapp();
        app.orchestrator = true;
        apply_orchestrator_mode(&mut app, &mut agent, true);
        let tools = |a: &Agent| a.context.tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
        let before = (tools(&agent), agent.context.system.clone());
        assert!(!before.0.iter().any(|t| t == "review_agent"));
        assert!(!before.1.as_deref().unwrap_or("").contains("review_agent"));
        crate::feedback::set_enabled(false).unwrap();
        sync_feedback_switch();
        assert_eq!((tools(&agent), agent.context.system.clone()), before);
        let lines = feedback_status_lines().join("\n");
        assert!(lines.contains("feedback: off") && lines.contains("reviews: 0 pending, 0 running, 0 done, 0 failed"), "{lines}");
        crate::feedback::set_enabled(true).unwrap();
        sync_feedback_switch();
        assert_eq!((tools(&agent), agent.context.system.clone()), before);
    }

    #[test]
    fn apply_orchestrator_mode_off_with_no_saved_registry_does_not_panic() {
        // WR-02: calling "off" with no `saved_registry` to restore (e.g.
        // orchestrator mode was never turned on for this Agent) must be a
        // harmless no-op — not a panic, not a silent corruption of
        // `context.tools`.
        let dir = tmp_dir();
        let mut agent = agent_with_id(&dir, "sess-wr02", HooksConfig::default());
        agent.context.tools = agent.registry.all_specs();
        let before_names = agent.registry.names();

        let mut app = mkapp();
        assert!(app.saved_registry.is_none());
        apply_orchestrator_mode(&mut app, &mut agent, false);

        let mut after_names = agent.registry.names();
        after_names.sort();
        let mut before_sorted = before_names.clone();
        before_sorted.sort();
        assert_eq!(after_names, before_sorted, "registry must be left untouched");
    }

    /// Every other `draw_dock` test renders into an 80x24 `Rect`, where
    /// `Constraint::Min(0)` absorbs 14 rows of slack and the constraint
    /// sum can never be exceeded. Production renders into the fixed
    /// `DOCK_HEIGHT` inline viewport, where the budget is exact — so
    /// the geometry that actually ships was the one geometry nothing
    /// covered. Assert at the real height, for every strip size, that
    /// the input box keeps a usable content row and the strip stays
    /// bottom-anchored.
    #[test]
    fn dock_fits_at_real_height_for_every_strip_size() {
        let now = std::time::Instant::now();
        let area = Rect::new(0, 0, 80, DOCK_HEIGHT);
        for n_agents in 0..=4usize {
            let mut app = mkapp();
            let fabricated: Vec<_> = (0..n_agents)
                .map(|i| {
                    fabricate_agent(
                        &format!("a{i}"),
                        crate::agent_registry::AgentState::Running,
                        &format!("agent-{i}"),
                    )
                })
                .collect();
            let entries: Vec<_> = fabricated.iter().map(|(_d, e)| e.clone()).collect();
            app.agents_view.refresh(&entries, now);
            app.term_rows = 40;

            let mut buf = Buffer::empty(area);
            draw_dock(&mut buf, area, &app);
            let rows: Vec<String> = (0..area.height)
                .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
                .collect();

            // The input box must still have its `> ` content row: an
            // off-by-one in the budget silently eats it, leaving two
            // bare border rules and nowhere to type.
            assert!(
                rows.iter().any(|r| r.starts_with("> ")),
                "{n_agents} agents: input content row lost at height {}: {rows:#?}",
                DOCK_HEIGHT
            );

            if n_agents == 0 {
                assert!(
                    !rows.iter().any(|r| r.contains("● agents")),
                    "no agents must mean no strip: {rows:#?}"
                );
            } else {
                // Strip is bottom-anchored, below the footer.
                let main_idx = rows.iter().position(|r| r.contains("● agents")).unwrap();
                let input_idx = rows.iter().position(|r| r.starts_with("> ")).unwrap();
                assert!(
                    main_idx > input_idx,
                    "{n_agents} agents: strip must sit below the input box: {rows:#?}"
                );
            }
        }
    }

    /// Rows of the left column's dock for one panel frame, plus the dock
    /// height the frame settled on. `draw_split` re-derives that height for
    /// the narrower column, so every panel test reads it back from `app`.
    fn split_frame(app: &mut App, area: Rect, view: &crate::mode::agent_panel::PanelView) -> (u16, Vec<String>) {
        let mut buf = Buffer::empty(area);
        draw_split(&mut buf, area, app, view);
        let (left, _) = crate::mode::agent_panel::split(area);
        let dock_h = app.dock_h;
        let rows = (left.height - dock_h..left.height)
            .map(|y| (left.x..left.x + left.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect();
        (dock_h, rows)
    }

    fn panel_for(entry: &crate::agent_registry::AgentEntry) -> crate::mode::agent_panel::PanelView {
        crate::mode::agent_panel::PanelView::new(entry, Some("alpha".into()))
    }

    /// A running worker caught mid tool call, whose activity label
    /// (`▶ $ <command>`) is the text the detail row wraps.
    fn agent_running_command(id: &str, command: &str) -> (tempfile::TempDir, crate::agent_registry::AgentEntry) {
        use std::io::Write as _;
        let (dir, mut e) = fabricate_agent(id, crate::agent_registry::AgentState::Running, "alpha");
        let transcript = dir.path().join("transcript.jsonl");
        let stamp = (chrono::Utc::now() - chrono::Duration::seconds(3)).to_rfc3339();
        let mut f = std::fs::File::create(&transcript).unwrap();
        writeln!(f, "{}", serde_json::json!({"type": "tool_call", "id": "c1", "tool_name": "bash",
            "timestamp": stamp, "arguments": {"command": command}})).unwrap();
        e.transcript_start = Some(0);
        (dir, e)
    }

    /// The panel's left column is narrower than the terminal, and it used to
    /// reuse `app.dock_h` exactly as the inline screen had left it. When that
    /// height was stale — e.g. the last inline frame ran with a menu open, so
    /// the dock was still at `DOCK_HEIGHT` — the strip got too few rows and
    /// fell back to one compact row per worker: identity, bar and activity on
    /// a single line, no detail row.
    #[test]
    fn split_keeps_the_detailed_strip_when_the_dock_height_is_stale() {
        let now = std::time::Instant::now();
        let mut app = mkapp();
        app.term_rows = 40;
        let (_d, e) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
        app.agents_view.refresh(&[e.clone()], now);
        app.dock_h = DOCK_HEIGHT; // stale: never grew for the detail row
        let area = Rect::new(0, 0, 120, 40);
        let (dock_h, rows) = split_frame(&mut app, area, &panel_for(&e));

        assert_eq!(dock_h, DOCK_HEIGHT + 1, "the split re-derives the dock height: {rows:#?}");
        let detail: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].trim_start().starts_with('▕')).collect();
        assert_eq!(detail.len(), 1, "one running worker keeps its detail row: {rows:#?}");
        assert!(rows[detail[0] - 1].contains("a1"), "identity row above it: {rows:#?}");
        assert!(rows[detail[0]].contains("0 calls"), "activity on the detail row: {rows:#?}");
    }

    /// The detail row's wrapped continuation rows have to be counted at the
    /// column the strip is drawn in. Measured at the full terminal width they
    /// came out as zero, so the dock never grew for them and the activity was
    /// clipped instead of wrapped after the panel opened.
    #[test]
    fn split_measures_wrap_rows_at_the_left_column_width() {
        let now = std::time::Instant::now();
        let mut app = mkapp();
        app.term_rows = 40;
        // Fits on the full-width detail row, needs a continuation row at the
        // panel's ~55% left column.
        let (_d, e) = agent_running_command("a1",
            "cargo test --lib agents_strip agent_detail mode::tui -- --nocapture --test-threads 1");
        app.agents_view.refresh(&[e.clone()], now);
        let area = Rect::new(0, 0, 120, 40);
        // The inline screen's own measurement (see `redraw`): full width.
        app.agents_view.note_draw_area(area.width, app.term_rows);
        let full = wanted_dock_height(&app);
        assert_eq!(full, DOCK_HEIGHT + 2, "one continuation row at 120 columns");

        let (dock_h, rows) = split_frame(&mut app, area, &panel_for(&e));
        assert_eq!(app.agents_view.draw_width(), 66, "measured at the left column");
        assert_eq!(dock_h, full + 1, "the narrow column needs one more continuation row: {rows:#?}");
        let detail: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].trim_start().starts_with('▕')).collect();
        assert_eq!(detail.len(), 1, "{rows:#?}");
        // The label wraps onto rows indented to the activity column rather
        // than being clipped with an ellipsis, and the tail survives.
        let cont = &rows[detail[0] + 1];
        assert!(cont.trim_start().len() > 4, "indented continuation: {rows:#?}");
        assert!(rows.last().unwrap().trim_end().ends_with("--test-threads 1"),
            "the wrapped tail is not clipped away: {rows:#?}");
    }

    /// Closing the panel must put the dock back to the full-width height: the
    /// inline path re-measures at the terminal width, not at the left column
    /// the strip was last drawn in.
    #[test]
    fn closing_the_panel_restores_the_full_width_dock_height() {
        let now = std::time::Instant::now();
        let mut app = mkapp();
        app.term_rows = 40;
        let (_d, e) = agent_running_command("a1",
            "cargo test --lib agents_strip agent_detail mode::tui -- --nocapture --test-threads 1");
        app.agents_view.refresh(&[e.clone()], now);
        let area = Rect::new(0, 0, 120, 40);
        // The inline screen's measurement (see `redraw`): full width.
        app.agents_view.note_draw_area(area.width, app.term_rows);
        app.dock_h = wanted_dock_height(&app);
        let full = app.dock_h;

        let (left, _) = crate::mode::agent_panel::split(area);
        let opened = split_dock_height(&mut app, left);
        assert!(opened > full, "opening the panel grows the dock for the wrap row");

        // What the inline redraw does once the panel is gone (see `redraw`):
        // note the terminal width, then measure again.
        app.agents_view.note_draw_area(120, app.term_rows);
        app.dock_h = wanted_dock_height(&app);
        assert_eq!(app.dock_h, full, "the full-width height comes back");
    }

    /// A short terminal keeps the compact single-row layout — there is no
    /// room for detail rows even in the split.
    #[test]
    fn split_falls_back_to_compact_rows_on_a_short_terminal() {
        let now = std::time::Instant::now();
        let mut app = mkapp();
        app.term_rows = 20;
        let (_d, e) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
        app.agents_view.refresh(&[e.clone()], now);
        let area = Rect::new(0, 0, 120, 20);
        let (dock_h, rows) = split_frame(&mut app, area, &panel_for(&e));

        assert_eq!(dock_h, DOCK_HEIGHT, "no growth below DETAIL_TERM_ROWS");
        assert!(!rows.iter().any(|r| r.trim_start().starts_with('▕')), "no detail row: {rows:#?}");
        assert!(rows.iter().any(|r| r.contains("a1") && r.contains("alpha")),
            "identity and activity share one row: {rows:#?}");
    }

    /// The dock never grows past the column it lives in, however tall the
    /// strip would like to be.
    #[test]
    fn split_dock_never_exceeds_the_left_column() {
        let now = std::time::Instant::now();
        let mut app = mkapp();
        app.term_rows = 40;
        let entries: Vec<_> = (0..3).map(|i| fabricate_agent(&format!("a{i}"),
            crate::agent_registry::AgentState::Running, "alpha")).collect();
        let snapshot: Vec<_> = entries.iter().map(|(_, e)| e.clone()).collect();
        app.agents_view.refresh(&snapshot, now);
        let area = Rect::new(0, 0, 120, 12);
        let (dock_h, _) = split_frame(&mut app, area, &panel_for(&snapshot[0]));
        assert!(dock_h <= 12, "dock {dock_h} must fit the 12-row column");
    }

    #[test]
    fn detailed_worker_dock_grows_only_for_small_rosters_on_tall_terminals() {
        let mut app = mkapp();
        app.term_rows = 40;
        let entries: Vec<_> = (0..4).map(|i| fabricate_agent(&format!("a{i}"),
            crate::agent_registry::AgentState::Running, "task")).collect();
        let snapshot: Vec<_> = entries.iter().map(|(_, e)| e.clone()).collect();
        for count in 1..=4 {
            app.agents_view.refresh(&snapshot[..count], std::time::Instant::now());
            app.dock_h = wanted_dock_height(&app);
            assert_eq!(app.dock_h, DOCK_HEIGHT + if count <= 3 { count as u16 } else { 0 });
            let area = Rect::new(0, 0, 80, app.dock_h);
            let mut buf = Buffer::empty(area);
            draw_dock(&mut buf, area, &app);
            let rows: Vec<String> = (0..area.height).map(|y|
                (0..area.width).map(|x| buf[(x, y)].symbol()).collect()).collect();
            assert!(rows.iter().any(|r| r.starts_with("> ")), "{rows:?}");
            // A running worker gets a second, progress-bar row. Since the
            // two-row redesign that row is not the old inline "    ▕"
            // bar (which sat after the name on the agent row): it is
            // drawn on its own line, indented to the agent-id column so
            // the bar lines up under the name. Assert that contract —
            // exactly one detail row per running worker while the
            // detailed layout applies (<= 3 agents), and none past it.
            let detail: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].trim_start().starts_with('▕')).collect();
            assert_eq!(detail.len(), if count <= 3 { count } else { 0 }, "{rows:?}");
            for (k, i) in detail.iter().enumerate() {
                // The bar starts in the same column as the agent id on the
                // row above. Compare display columns (char positions, not
                // byte offsets — the spinner glyph is 3 bytes, 1 column).
                let prev: Vec<char> = rows[i - 1].chars().collect();
                let cur: Vec<char> = rows[*i].chars().collect();
                let bar_col = cur.iter().position(|c| *c == '▕').unwrap();
                let id: Vec<char> = format!("a{k}").chars().collect();
                let id_col = (0..=prev.len() - id.len()).find(|&s| prev[s..s + id.len()] == id[..]);
                assert_eq!(Some(bar_col), id_col, "the bar must align with the agent id: {rows:?}");
            }
        }
        app.agents_view.refresh(&snapshot[..1], std::time::Instant::now());
        app.term_rows = 23;
        assert_eq!(wanted_dock_height(&app), DOCK_HEIGHT);
        app.term_rows = 40;
        seed_input(&mut app, "/");
        assert!(!app.palette.is_none());
        assert_eq!(wanted_dock_height(&app), DOCK_HEIGHT);
    }

    /// With a dropdown open the strip must not steal a row from it —
    /// the slack formula used to count the input box as 2 rows when it
    /// is 3, so the strip took a row anyway and the menu rendered one
    /// entry short of its budget.
    #[test]
    fn overlay_keeps_its_full_height_at_real_dock_height() {
        let now = std::time::Instant::now();
        let mut app = mkapp();
        let (_d, e) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
        app.agents_view.refresh(&[e], now);
        app.term_rows = 40;
        seed_input(&mut app, "/");
        assert!(app.palette.is_some(), "sanity: palette should be open");

        let area = Rect::new(0, 0, 80, DOCK_HEIGHT);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let rows: Vec<String> = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect();

        assert!(
            !rows.iter().any(|r| r.contains("● agents")),
            "at DOCK_HEIGHT the overlay needs every slack row, so the \
             strip must hide rather than shrink it: {rows:#?}"
        );
        assert!(rows.iter().any(|r| r.starts_with("> ")), "{rows:#?}");
        assert_eq!(wanted_dock_height(&mkapp()), 10);
        assert!(rows[8].contains("session ") && rows[9].contains("profile: "), "{rows:#?}");
    }

    /// ORC-01/02: a plain TUI session — no config, no `--tools` — must
    /// come up as an orchestrator AND actually have the restricted
    /// registry applied to its agent. Without this the startup swap
    /// could be deleted entirely and the suite would stay green while
    /// the interactive main agent silently kept its full file/shell
    /// toolset, which is the one regression this feature exists to
    /// prevent.
    #[test]
    fn default_session_starts_as_a_restricted_orchestrator() {
        use crate::config::ExperimentalConfig;

        let decision = startup_orchestrator_decision(&ExperimentalConfig::default(), &[]);
        assert_eq!(
            decision,
            OrchestratorDecision { on: true, note: None },
            "a bare session must default to orchestrator mode"
        );

        // ...and applying it must really restrict the agent.
        let dir = tmp_dir();
        let mut agent = agent_with_id(&dir, "sess-default-orc", HooksConfig::default());
        agent.context.tools = agent.registry.all_specs();
        assert!(agent.registry.get("bash").is_some(), "sanity: starts full");

        let mut app = mkapp();
        apply_orchestrator_mode(&mut app, &mut agent, decision.on);
        assert_eq!(
            agent.registry.names(),
            interactive_orchestrator_names()
        );
        for t in ["write", "edit"] {
            assert!(
                agent.registry.get(t).is_none(),
                "`{t}` must be gone in the default session"
            );
        }
    }

    /// An explicit `--tools` allowlist is a RESTRICTION. The
    /// orchestrator registry is a closed list that ignores it, so
    /// applying the default on top would discard the restriction and
    /// hand the model an `agent` tool whose children run the full
    /// standard set — a restriction flag that grants more.
    #[test]
    fn explicit_tools_allowlist_suppresses_the_orchestrator_default() {
        use crate::config::ExperimentalConfig;
        let allow = vec!["read".to_string(), "grep".to_string()];

        // Default (implicit) orchestrator yields to the allowlist.
        let d = startup_orchestrator_decision(&ExperimentalConfig::default(), &allow);
        assert_eq!(d, OrchestratorDecision { on: false, note: None });

        // An explicit `orchestrator = true` still wins, but says so.
        let explicit_on = ExperimentalConfig { orchestrator: Some(true) };
        let d = startup_orchestrator_decision(&explicit_on, &allow);
        assert!(d.on);
        assert!(d.note.is_some(), "a conflict must never be silent");

        // An explicit `false` is off either way, with no note.
        let explicit_off = ExperimentalConfig { orchestrator: Some(false) };
        assert_eq!(
            startup_orchestrator_decision(&explicit_off, &allow),
            OrchestratorDecision { on: false, note: None }
        );
        assert_eq!(
            startup_orchestrator_decision(&explicit_off, &[]),
            OrchestratorDecision { on: false, note: None }
        );
    }

    /// Every mid-session registry rebuild (`/new`, `/resume`,
    /// `/import`, `/fork`, `/orchestrator off`) must reproduce what
    /// startup built. `standard_with_allowlist(&[])` returns the BARE
    /// standard set, so calling it directly on an empty allowlist
    /// silently dropped `list_agents`/`stop_agent`/`send_message` for
    /// the rest of the session — the agent could dispatch children and
    /// then never list or stop them.
    #[test]
    fn tui_registry_keeps_control_tools_when_no_allowlist() {
        let built = tui_registry(&[], None).expect("empty allowlist is always valid");
        assert_eq!(
            built.names(),
            crate::tool::ToolRegistry::standard_with_control().names(),
            "rebuild must match what startup installs"
        );
        for t in ["list_agents", "stop_agent", "send_message"] {
            assert!(built.get(t).is_some(), "control tool `{t}` was dropped");
        }
    }

    /// With an explicit `--tools` allowlist the control tools are NOT
    /// added: they are only meaningful on the unrestricted set, and the
    /// user asked for exactly these tools.
    #[test]
    fn tui_registry_honours_an_explicit_allowlist() {
        let built = tui_registry(&["read".to_string(), "grep".to_string()], None)
            .expect("known tool names");
        assert_eq!(built.names(), vec!["grep", "read"]);
        assert!(built.get("send_message").is_none());
        assert!(built.get("agent").is_none());
    }

    // ── MCP wiring ──────────────────────────────────────────────────
    //
    // These need real connections (the manager owns processes), so they
    // run a small runtime of their own: the tests are synchronous like
    // the rest of this module, and the runtime must outlive the clients'
    // reader tasks.

    #[cfg(unix)]
    fn mcp_fixture(rt: &tokio::runtime::Runtime) -> Arc<crate::mcp::manager::McpManager> {
        use crate::mcp::manager::{testing::fake_server, ManagerOptions, McpManager};
        Arc::new(rt.block_on(McpManager::connect(
            vec![fake_server("fs", "", &["read_file", "write.file"])],
            ManagerOptions::default(),
        )))
    }

    #[cfg(unix)]
    const MCP_NAMES: [&str; 2] = ["mcp__fs__read_file", "mcp__fs__write_file"];

    #[cfg(unix)]
    fn names_with_mcp(registry: &ToolRegistry) -> Vec<String> {
        registry
            .names()
            .into_iter()
            .filter(|n| n.starts_with("mcp__"))
            .collect()
    }

    /// Trap 1. MCP tools are registered before orchestrator mode saves
    /// the registry, so: on → exactly the orchestrator closed list
    /// (untouched, no MCP tools); off → the MCP tools are back; and again.
    #[cfg(unix)]
    #[test]
    fn mcp_tools_stay_out_of_orchestrator_mode_and_survive_leaving_it() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut app = mkapp();
        app.mcp = mcp_fixture(&rt);

        let dir = tmp_dir();
        let mut agent = agent_with_id(&dir, "sess-mcp-orch", HooksConfig::default());
        agent.registry = rebuild_registry(&app);
        assert_eq!(names_with_mcp(&agent.registry), MCP_NAMES);

        for _ in 0..2 {
            apply_orchestrator_mode(&mut app, &mut agent, true);
            assert_eq!(
                agent.registry.names(),
                interactive_orchestrator_names(),
                "orchestrator mode must stay exactly the closed list"
            );
            assert!(agent.context.tools.iter().all(|t| !t.name.starts_with("mcp__")));

            apply_orchestrator_mode(&mut app, &mut agent, false);
            assert_eq!(names_with_mcp(&agent.registry), MCP_NAMES);
            assert!(agent.registry.get("bash").is_some());
            assert!(agent.context.tools.iter().any(|t| t.name == "mcp__fs__read_file"));
        }
        rt.block_on(app.mcp.shutdown());
    }

    /// Trap 2. The five rebuild sites (`/new`, `/resume`, `/import`,
    /// `/fork`, startup resume) all call `rebuild_registry`; this is the
    /// behaviour they depend on — a rebuild keeps MCP tools and keeps
    /// the control tools — and the next test pins that nobody bypasses it.
    #[cfg(unix)]
    #[test]
    fn a_rebuilt_registry_keeps_mcp_and_control_tools() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut app = mkapp();
        app.mcp = mcp_fixture(&rt);
        let pids = app.mcp.pids();

        for _ in 0..3 {
            let rebuilt = rebuild_registry(&app);
            assert_eq!(names_with_mcp(&rebuilt), MCP_NAMES);
            assert!(rebuilt.get("list_agents").is_some(), "control tools must survive too");
        }
        assert_eq!(app.mcp.pids(), pids, "a rebuild must reuse the connections");

        // And with orchestrator on at the time of the rebuild, the way
        // `/new` does it: reset the saved registry, rebuild, re-apply.
        app.orchestrator = true;
        let dir = tmp_dir();
        let mut agent = agent_with_id(&dir, "sess-mcp-new", HooksConfig::default());
        agent.registry = rebuild_registry(&app);
        app.saved_registry = None;
        apply_orchestrator_mode(&mut app, &mut agent, true);
        apply_orchestrator_mode(&mut app, &mut agent, false);
        assert_eq!(names_with_mcp(&agent.registry), MCP_NAMES);
        rt.block_on(app.mcp.shutdown());
    }

    /// Why the previous test is enough: the only way to lose MCP at a
    /// rebuild is a site that builds the registry some other way. The
    /// call below is the old per-site shape, which no site may use.
    #[test]
    fn no_rebuild_site_calls_tui_registry_directly() {
        let src = include_str!("tui.rs");
        let production = &src[..src.find("#[cfg(test)]\nmod tests").expect("test module marker")];
        let needle = ["tui_registry(", "&app"].concat();
        assert_eq!(
            production.matches(&needle).count(),
            1,
            "only `rebuild_registry` may call tui_registry with the app's state; \
             any other rebuild site silently drops MCP tools"
        );
    }

    /// Trap 4. An allowlist narrows: it never gains MCP tools, even if
    /// a connected manager reaches `tui_registry`.
    #[cfg(unix)]
    #[test]
    fn a_tools_allowlist_never_gains_mcp_tools() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mcp = mcp_fixture(&rt);
        let built = tui_registry(&["read".to_string(), "grep".to_string()], Some(&mcp))
            .expect("known tool names");
        assert_eq!(built.names(), vec!["grep", "read"]);
        rt.block_on(mcp.shutdown());
    }

    #[test]
    fn footer_prioritizes_numeric_context_and_cache_over_decoration() {
        use crate::event::CacheSample;
        let mut app = mkapp();
        app.active_profile = "default".into();
        app.account_id = "@test".into();
        app.orchestrator = true;
        app.model = "claude-opus-4-7".into();
        app.context_chars = 2_000_000;
        app.set_footer_vendor(crate::vendor::pick_vendor(None, None, &app.model), "");
        app.endpoint_usage.input_tokens = 1_000_000; // includes calls that did not report hits
        app.endpoint_usage.record_cache_sample(Some(CacheSample { hits: 0, input: 20 }));
        let actual = |app: &App, width| stats_footer(app, width).to_string();
        assert!(actual(&app, 100).contains("ctx 50.0%/1.0M ███░░░ · cache 0.0%"));
        app.endpoint_usage.record_cache_sample(Some(CacheSample { hits: 20, input: 60 }));
        let wide = actual(&app, 100);
        assert!(wide.starts_with("claude-opus-4-7 · ctx "), "{wide}");
        assert!(wide.contains("cache 25.0% · profile: default · anthropic · ↑1.0M"), "{wide}");
        assert_eq!(wide.matches("cache").count(), 1);
        let without_extra_cell = actual(&app, stats_footer(&app, 100).width() - 1);
        assert!(!without_extra_cell.contains(['█', '░']), "{without_extra_cell}");
        assert_eq!(actual(&app, 32), "ctx 50.0%/1.0M · cache 25.0%");
        assert_eq!(actual(&app, 24), "50.0%/1.0M · cache 25.0%");
        for width in 0..100 {
            assert!(stats_footer(&app, width).width() <= width);
        }

        app.model = "no-such-model-東京".into();
        app.endpoint_usage.cache_sample = None;
        app.endpoint_usage.cache_read_tokens = 200;
        let unknown = actual(&app, 100);
        assert!(unknown.contains("ctx ?/128.0k") && unknown.contains("R200"), "{unknown}");
        assert!(!unknown.contains("cache") && !unknown.contains(['█', '░']), "{unknown}");
    }

    #[test]
    fn location_footer_preserves_session_and_clips_unicode_fields() {
        let mut app = mkapp();
        app.session_id = "東京a123456789".into();
        let cwd = "~/作業/project-with-long-name";
        let branch = "feat/東京-long-branch";
        let wide = location_footer(&app, cwd, branch, 100).to_string();
        assert_eq!(wide, "~/作業/project-with-long-name (feat/東京-long-branch) · session 東京a12345");
        let narrow = location_footer(&app, cwd, branch, 44).to_string();
        assert!(narrow.contains(" (feat/") && narrow.ends_with(" · session 東京a12345"), "{narrow}");
        for width in 0..100 {
            assert!(location_footer(&app, cwd, branch, width).width() <= width);
        }
    }

    #[test]
    fn location_footer_strips_bidi_override_from_names() {
        let mut app = mkapp();
        app.session_id = "ab\u{202e}cdefgh12".into();
        app.active_profile = "work\u{202e}\u{200b}x".into();
        let footer = location_footer(&app, "~/proj\u{202e}gpj.exe", "main\u{2066}x\u{2069}", 100).to_string();
        assert!(!footer.contains('\u{202e}'), "{footer:?}");
        assert!(!footer.contains(['\u{2066}', '\u{2069}', '\u{200b}']), "{footer:?}");
        assert!(footer.contains("~/projgpj.exe (mainx)") && footer.contains("session abcdefgh"), "{footer:?}");
        let stats = stats_footer(&app, 120).to_string();
        assert!(!stats.contains(['\u{202e}', '\u{200b}']) && stats.contains("profile: workx"), "{stats:?}");
    }

    #[test]
    fn status_line_shows_only_effective_effort_or_budget() {
        use crate::agent::thinking::ThinkingLevel::Xhigh;
        let mut app = mkapp();
        let switch = |app: &mut App, model: &str| {
            app.model = model.into();
            app.set_footer_vendor(crate::vendor::pick_vendor(None, None, model), "");
        };
        switch(&mut app, "claude-opus-5-5");
        assert_eq!(footer_effort(&app), None);
        app.thinking = Some(Xhigh);
        assert_eq!(footer_effort(&app).as_deref(), Some("effort:xhigh"));
        switch(&mut app, "claude-opus-4-6");
        assert_eq!(footer_effort(&app).as_deref(), Some("effort:high"));
        switch(&mut app, "claude-3-7-sonnet-latest");
        assert_eq!(footer_effort(&app).as_deref(), Some("thinking:16.4k"));
        switch(&mut app, "gpt-5");
        assert_eq!(footer_effort(&app).as_deref(), Some("effort:high"));
        switch(&mut app, "gpt-4o");
        assert_eq!(footer_effort(&app), None);
        app.api_kind = None;
        let minimax_base = "https://api.minimaxi.com/anthropic";
        let switch_minimax = |app: &mut App, model: &str| {
            app.model = model.into();
            app.set_footer_vendor(
                crate::vendor::pick_vendor(None, Some(minimax_base), model),
                minimax_base,
            );
        };
        switch_minimax(&mut app, "MiniMax-M3.1-Flash");
        assert_eq!(footer_effort(&app).as_deref(), Some("effort:xhigh"));
        switch_minimax(&mut app, "MiniMax-M3");
        assert_eq!(footer_effort(&app), None); // M3 has no depth control.
        app.api_kind = Some(crate::provider::ApiKind::Anthropic);
        switch(&mut app, "gpt-5");
        // This adapter writes the vendor's explicit reasoning_effort even
        // when the chosen wire is Anthropic.
        assert_eq!(footer_effort(&app).as_deref(), Some("effort:high"));
    }

    /// ORC-05: the status badge marks the deviation, not the default.
    /// Orchestrator mode is the default main flow, so it gets NO badge;
    /// turning it off surfaces `⎈ solo`.
    #[test]
    fn status_line_shows_solo_segment_when_orchestrator_off() {
        let mut app = mkapp();
        app.orchestrator = false;
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let all: String = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("⎈ solo"), "{all}");
    }

    #[test]
    fn status_line_omits_mode_segment_in_default_orchestrator_mode() {
        let app_on = {
            let mut a = mkapp();
            a.orchestrator = true;
            a
        };
        let app_off = {
            let mut a = mkapp();
            a.orchestrator = false;
            a
        };
        let area = Rect::new(0, 0, 80, 24);

        let mut buf_on = Buffer::empty(area);
        draw_dock(&mut buf_on, area, &app_on);
        let mut buf_off = Buffer::empty(area);
        draw_dock(&mut buf_off, area, &app_off);

        let render = |buf: &Buffer| -> String {
            (0..area.height)
                .map(|y| {
                    (0..area.width)
                        .map(|x| buf[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let on_text = render(&buf_on);
        let off_text = render(&buf_off);
        assert!(!on_text.contains('⎈'), "no badge in the default mode: {on_text}");
        assert!(off_text.contains("⎈ solo"), "{off_text}");
    }

    /// Only a plain `y` allows a sudo command; refusing is the default
    /// (Enter, Esc, n), Ctrl-C refuses, and anything else is ignored
    /// rather than typed into the input box.
    #[test]
    fn sudo_prompt_only_a_plain_y_allows() {
        let k = |code, mods| KeyEvent::new(code, mods);
        assert_eq!(sudo_key_decision(k(KeyCode::Char('y'), KeyModifiers::NONE)), Some(true));
        assert_eq!(sudo_key_decision(k(KeyCode::Char('Y'), KeyModifiers::SHIFT)), Some(true));
        for refuse in [
            k(KeyCode::Char('n'), KeyModifiers::NONE),
            k(KeyCode::Enter, KeyModifiers::NONE),
            k(KeyCode::Esc, KeyModifiers::NONE),
            k(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            assert_eq!(sudo_key_decision(refuse), Some(false), "{refuse:?}");
        }
        for ignored in [
            k(KeyCode::Char('x'), KeyModifiers::NONE),
            k(KeyCode::Char('y'), KeyModifiers::CONTROL),
            k(KeyCode::Up, KeyModifiers::NONE),
        ] {
            assert_eq!(sudo_key_decision(ignored), None, "{ignored:?}");
        }
    }

    // ── watcher reviewer selection (independent_reviewer) and unavailable-line cadence ──

    /// A launch spec with real routing, built exactly as the session builds
    /// it (`ChildLaunchSpec::configure`) against a temp home holding the
    /// routing fixture's accounts and a seeded discovery cache. Nothing
    /// process-global is installed, so parallel tests are untouched.
    fn reviewer_spec(home: &std::path::Path) -> crate::tool::agent::ChildLaunchSpec {
        let (_tdir, _store, cfg, ep) = crate::worker_routing::tests::fixture();
        let accounts = std::fs::read_to_string(_tdir.path().join("accounts.toml")).unwrap();
        // beta speaks the Anthropic wire EXPLICITLY (api_kind, not just the
        // vendor hint), so the reviewer tests can assert that the status
        // check follows the picked account's protocol even when the main
        // session is openai — the Xing/404 scenario.
        let accounts = accounts.replace("[accounts.beta]", "[accounts.beta]\napi_kind = 'anthropic'");
        std::fs::write(home.join("accounts.toml"), &accounts).unwrap();
        let store = crate::account::AccountStore::load_in(home).unwrap();
        let alpha = store.accounts()["alpha"].clone();
        crate::discovery::seed_cache(home, "alpha", &alpha, &["gpt-5.4"]);
        let beta = store.accounts()["beta"].clone();
        crate::discovery::seed_cache(home, "beta", &beta, &["org/custom", "claude-sonnet-4-5"]);
        let mut routing_cfg: crate::config::Config =
            toml::from_str("[orchestrator]\nmodel = 'alpha/gpt-5.4'\n").unwrap();
        routing_cfg.workers = cfg.workers.clone();
        let mut spec = crate::tool::agent::ChildLaunchSpec::default();
        spec.configure(home, store, &routing_cfg, ep);
        spec
    }

    fn reviewer_registry() -> std::sync::Arc<crate::agent_registry::AgentRegistry> {
        crate::agent_registry::AgentRegistry::with_run_id(
            &crate::config::AgentConfig::default(), "watcher-reviewer-tests".into())
    }

    /// The accounts resolve their keys from the environment (fixture
    /// account key_env names). The caller MUST already hold the test lock
    /// (via `TempNanopiHome::new()`): `test_lock()` is not reentrant, so
    /// taking it here again deadlocks the test forever.
    fn with_fixture_keys<T>(f: impl FnOnce() -> T) -> T {
        std::env::set_var("ALPHA_TEST_TOKEN", "fixture-alpha");
        std::env::set_var("BETA_TEST_TOKEN", "fixture-beta");
        f()
    }

    /// B2/S5 wiring: with no launch spec installed there is no reviewer and
    /// nothing to print. Nothing in the test binary installs a spec
    /// (`set_launch_spec` is a main.rs-only first-call-wins install), so
    /// this holds for the real `independent_reviewer` wrapper.
    #[test]
    fn no_routing_configured_means_no_reviewer() {
        assert!(independent_reviewer(&[("alpha".to_string(), "gpt-5.4".to_string())]).is_none());
        assert!(independent_reviewer(&[]).is_none());
    }

    #[test]
    fn reviewer_names_a_different_model_and_carries_endpoint() {
        let home = crate::TempNanopiHome::new();
        with_fixture_keys(|| {
            let reg = reviewer_registry();
            let home_spec = reviewer_spec(home.path());
            let spec = &home_spec;
            let watched = [("alpha".to_string(), "gpt-5.4".to_string())];
            let r = independent_reviewer_with(&watched, &spec, spec.routing.as_deref(), Some(reg.as_ref()))
                .expect("a pool with beta models exists");
            assert_eq!(r.model, "claude-sonnet-4-5", "first eligible name-different model: {}", r.model);
            assert!(!r.api_key.is_empty() && r.base_url.starts_with("http://127.0.0.1"), "{}", r.base_url);
            // Same model through another account is excluded: name equality
            // in ANY account blocks the pick, so nothing is left here.
            let watched_all = [
                ("alpha".to_string(), "gpt-5.4".to_string()),
                ("beta".to_string(), "org/custom".to_string()),
                ("beta".to_string(), "claude-sonnet-4-5".to_string()),
            ];
            assert!(independent_reviewer_with(&watched_all, &spec, spec.routing.as_deref(), Some(reg.as_ref())).is_none(),
                "every pool model is watched");
            // A health-hold on the first candidate skips it: worker_block
            // rules apply to the reviewer exactly as they do to a worker.
            crate::provider::health::observe(home.path(), "beta", "claude-sonnet-4-5",
                crate::provider::health::now(), Some(crate::provider::ErrorKind::Server)).unwrap();
            let r = independent_reviewer_with(&watched, &spec, spec.routing.as_deref(), Some(reg.as_ref()))
                .expect("org/custom is still eligible");
            assert_eq!(r.model, "org/custom", "health-held claude-sonnet-4-5 skipped: {}", r.model);
        });
    }

    /// The status check must speak the REVIEWER's account protocol, not
    /// the main session's: beta is `api_kind = "anthropic"` while the
    /// session runs openai, so the provider built for the check must be
    /// anthropic under `beta` — the Xing/404 scenario (an anthropic
    /// account checked through the session's openai settings POSTed
    /// `/chat/completions` and 404ed, and the time was logged under
    /// `default/<model>`).
    #[test]
    fn reviewer_provider_uses_the_account_protocol_not_the_session() {
        let home = crate::TempNanopiHome::new();
        with_fixture_keys(|| {
            let reg = reviewer_registry();
            let home_spec = reviewer_spec(home.path());
            let spec = &home_spec;
            let watched = [("alpha".to_string(), "gpt-5.4".to_string())];
            let ep = independent_reviewer_with(&watched, &spec, spec.routing.as_deref(), Some(reg.as_ref()))
                .expect("a pool with beta models exists");
            assert_eq!(ep.account_id, "beta");
            assert_eq!(ep.api_kind.as_deref(), Some("anthropic"), "fixture account sets api_kind");
            // The main session is openai on a different account.
            let app = mkapp();
            assert_eq!(app.api_kind, Some(crate::provider::ApiKind::Openai));
            let p = reviewer_provider_params(&ep);
            assert_eq!(p.kind, Some(crate::provider::ApiKind::Anthropic),
                "reviewer builds with its own account's protocol, not the session's");
            assert_eq!(p.account_id, "beta", "latency is recorded under the reviewer's account");
            assert_eq!(p.provider.as_deref(), Some("anthropic"));
            assert_eq!(p.model, "claude-sonnet-4-5", "model name case unchanged");
            assert!(!p.api_key.is_empty());
            // End to end: the built provider is the Anthropic adapter,
            // while the session's own builder would speak openai for the
            // very same URL and key.
            assert_eq!(reviewer_provider(&ep).id(), "anthropic");
            assert_eq!(session_provider(&app, &ep.base_url, &ep.api_key, &ep.model).id(), "openai");
        });
    }

    /// S5: the unavailable line prints once per watched-set state, not on
    /// every 120 s retry. This is the exact comparison the caller performs
    /// against `agent_watch_unavailable_seen`.
    #[test]
    fn unavailable_line_prints_once_per_state_change() {
        let state_of = |key: &[&str]| key.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut seen: Option<Vec<String>> = None;
        let key1 = state_of(&["alpha/gpt-5.4"]);
        assert!(seen.as_deref() != Some(&key1), "first stuck state prints");
        seen = Some(key1.clone());
        assert!(seen.as_deref() == Some(&key1), "same agents still live: no repeat while unchanged");
        let key2 = state_of(&["alpha/gpt-5.4", "beta/claude-sonnet-4-5"]);
        assert!(seen.as_deref() != Some(&key2), "a new agent (or route) prints once for the new state");
        seen = Some(key2.clone());
        assert!(seen.as_deref() == Some(&key2));
        seen = None;
        assert!(seen.as_deref() != Some(&key2), "a reviewer became available: a later stuck state prints again");
        assert!(crate::agent_watch::UNAVAILABLE_LINE.contains("deterministic checks only"));
    }

}
