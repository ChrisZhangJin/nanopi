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

use std::io::{self, Write as _};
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

use crate::agent::loop_::{Agent, ChatCommit, HooksConfig};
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
    /// `/stats tools [--all] [filter]`: the watchdog's tool duration
    /// baseline (`tool_durations` in the stats store, `crate::stats`);
    /// also `model-response`, `outcomes`, `backfill-outcomes`.
    Stats,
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
    /// `/schedule [list] | cancel <id|all>`: the tasks the model set
    /// with `schedule_task` (`crate::schedule`).
    Schedule,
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
enum SettingsRow { Thinking, HideThinking, ShowTips, TipsLang, AutoCompact, DefaultTrust, Keybindings }

/// `tips_lang` as shown in /settings: "en" / "zh", anything else "auto".
fn tips_lang_label(sf: &crate::settings_toml::SettingsFile) -> &'static str {
    match sf.tips_lang.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("en") => "en",
        Some("zh") => "zh",
        _ => "auto",
    }
}

fn settings_row_label(sf: &crate::settings_toml::SettingsFile, row: SettingsRow) -> String {
    match row {
        SettingsRow::Thinking => format!("Effort (thinking)       {}", sf.thinking_level.map(|l| l.to_string()).unwrap_or_else(|| "auto".into())),
        SettingsRow::HideThinking => format!("Hide thinking output    {}", if sf.hide_thinking.unwrap_or(false) { "on" } else { "off" }),
        SettingsRow::ShowTips => format!("Show tips               {}", if sf.show_tips.unwrap_or(true) { "on" } else { "off" }),
        SettingsRow::TipsLang => format!("Tips language           {}", tips_lang_label(sf)),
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
    let rows = [SettingsRow::Thinking, SettingsRow::HideThinking, SettingsRow::ShowTips, SettingsRow::TipsLang, SettingsRow::AutoCompact, SettingsRow::DefaultTrust, SettingsRow::Keybindings];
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
        SettingsRow::ShowTips => { let c = app.settings_file.show_tips.unwrap_or(true); app.settings_file.show_tips = Some(!c); }
        SettingsRow::TipsLang => {
            // auto → en → zh → auto; "auto" is written explicitly so the
            // file documents the choice.
            let next = match tips_lang_label(&app.settings_file) { "auto" => "en", "en" => "zh", _ => "auto" };
            app.settings_file.tips_lang = Some(next.into());
            refresh_tips_lang(app);
        }
        SettingsRow::AutoCompact => { let c = app.settings_file.auto_compact.unwrap_or(true); app.settings_file.auto_compact = Some(!c); }
        SettingsRow::DefaultTrust => {
            let c = app.settings_file.default_project_trust.unwrap_or(T::Ask);
            app.settings_file.default_project_trust = Some(match c { T::Ask => T::Trusted, T::Trusted => T::Distrusted, T::Distrusted => T::Ask });
        }
        SettingsRow::Keybindings => {}
    }
    let _ = crate::settings_toml::save(&app.settings_file);
}

/// Re-resolve the cached tip language from settings + env (§3.4).
fn refresh_tips_lang(app: &mut App) {
    app.tips_lang = crate::mode::tips::resolve_lang(
        app.settings_file.tips_lang.as_deref(),
        crate::mode::tips::env_lang(),
    );
}

/// Pick this turn's opening tip: pseudo-random, never the previous
/// turn's opener.
fn reset_tips_for_turn(app: &mut App) {
    let raw = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ (app.turn_count as u64).rotate_left(32);
    app.tips_start = crate::mode::tips::first_index(
        raw,
        crate::mode::tips::TIPS.len(),
        app.tips_prev_first,
    );
    app.tips_prev_first = Some(app.tips_start);
}

/// Right-hand tip segment for the thinking strip, or None (§3.1).
/// `left` is the text the strip branch actually draws before it.
fn tip_segment(app: &App, elapsed: std::time::Duration, width: usize, left: &str) -> Option<String> {
    use crate::mode::tips;
    if app.settings_file.show_tips == Some(false) {
        return None;
    }
    let n = tips::TIPS.len();
    let mut idx = tips::pick(elapsed, app.tips_start, n)?;
    let avail = width.saturating_sub(crate::mode::agents_strip::display_width(left));
    for _ in 0..n {
        if let Some(text) = tips::tip_text(&tips::TIPS[idx], app.tips_lang, &app.bindings) {
            return tips::fit_segment(&text, app.tips_lang, avail);
        }
        idx = (idx + 1) % n;
    }
    None
}

// TUI-only command: reserve its name locally in the plugin palette too.
const STATS_SLASH: &str = "/stats";

fn slash_items() -> Vec<MenuItem<SlashCmd>> {
    vec![
        MenuItem::new("/model", "Switch the orchestrator model (/model refresh [account] re-discovers models)", SlashCmd::Model),
        MenuItem::new("/account", "Manage global provider accounts", SlashCmd::Account),
        MenuItem::new(
            STATS_SLASH,
            "Statistics: tools [--all] [filter] (tool call durations per command class, this repo or all) | model-response [filter] (response times per model, all sessions) | outcomes [filter] (smoothed dispatch success per model × difficulty) | backfill-outcomes [dir] (import agent archives)",
            SlashCmd::Stats,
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
            "/schedule",
            "Tasks the model scheduled for later (schedule_task): /schedule (list) | /schedule cancel <id|all>",
            SlashCmd::Schedule,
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
        .filter(|c| c.spec.name != STATS_SLASH.trim_start_matches('/'))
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
    let mut r = tui_registry(&app.tools_allow, Some(&app.mcp))
        .unwrap_or_else(|_| crate::tool::ToolRegistry::standard_with_control());
    add_schedule_tool(&mut r, &app.tools_allow, &app.schedule);
    r
}

/// `schedule_task` on the interactive main agent's default registry.
/// Not under a `--tools` allowlist: that names exactly the tools the
/// user wants, like the control tools it also leaves out.
fn add_schedule_tool(r: &mut ToolRegistry, tools_allow: &[String], schedule: &crate::schedule::Schedule) {
    if tools_allow.is_empty() {
        r.add_schedule_task(schedule.tool());
    }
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
        crate::account::prompt_cache_override(crate::paths::nanopi_home().as_deref(), &account_id),
    );
    let provider = crate::provider::latency::wrap(provider, crate::paths::nanopi_home(), &account_id, model);
    // TUI is always the top-level, interactive process (never a spawned
    // child): wire up CTL-02/03/04/06's main-process-only control tools
    // (only meaningful with the unrestricted default set).
    //
    // Validated before anything is spawned: a typo'd `--tools` must fail
    // without first paying for every MCP server's startup.
    let mut registry = tui_registry(&tools_allow, None).map_err(|e| anyhow::anyhow!("{e}"))?;
    // `schedule_task`: the interactive main agent only. Made here, before
    // the agent is built, so the tool is in the first turn's tool list;
    // the same handle goes to `App` below.
    let schedule = crate::schedule::Schedule::new();
    add_schedule_tool(&mut registry, &tools_allow, &schedule);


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
        // Shared by every session in this workspace (git repo root, or
        // cwd outside a repo): Up recalls what was typed here before,
        // also after a restart or /new, but never another project's
        // prompts. It used to be global, so ↑ in one repo surfaced
        // prompts typed in another.
        crate::paths::history_path(&cwd).unwrap_or_else(|| session_path.with_extension("history.txt")),
    );
    // v0.9.3: apply settings.toml (keybindings, hide_thinking, etc.).
    app.bindings = crate::settings_toml::bindings_from(&settings_file);
    app.settings_file = settings_file;
    refresh_tips_lang(&mut app);
    app.schedule = schedule;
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
    inner: CrosstermBackend<DockOut>,
    cursor: Option<ratatui::layout::Position>,
    inline_size: Option<Size>,
}

/// Where the dock's bytes go: the real stdout — except in unit tests,
/// which must never touch (or query) the real terminal: on CI stdout is
/// a non-blocking pipe and there is no tty, so a write or a size query
/// fails there (EAGAIN) while passing on a developer's terminal.
#[cfg(not(test))]
type DockOut = io::Stdout;
#[cfg(test)]
type DockOut = io::Sink;

/// The fixed screen a headless test dock reports.
#[cfg(test)]
const TEST_SCREEN: Size = Size { width: 80, height: 24 };

impl DockBackend {
    fn new() -> Self {
        #[cfg(not(test))]
        let out = io::stdout();
        #[cfg(test)]
        let out = io::sink();
        Self { inner: CrosstermBackend::new(out), cursor: None, inline_size: None }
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
        #[cfg(test)]
        return Ok(TEST_SCREEN);
        #[cfg(not(test))]
        self.inner.size()
    }
    fn window_size(&mut self) -> io::Result<ratatui::backend::WindowSize> {
        #[cfg(test)]
        return Ok(ratatui::backend::WindowSize { columns_rows: TEST_SCREEN, pixels: Size::default() });
        #[cfg(not(test))]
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
    /// `/account` panel saved a change while the agent slot was busy:
    /// refresh worker routing on the next tick that can take the slot.
    account_routing_stale: bool,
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
    /// The session's connection `(model, base_url, api_key)`, cached on
    /// the tick while the agent is in its slot, since a running turn takes
    /// it out (Dream can then start mid-turn).
    session_conn: Option<(String, String, String)>,
    /// Watchdog lines waiting for an idle moment to be printed.
    /// `(text, colour, agent id)`: queued until idle; dropped if the agent ends first.
    agent_watch_lines: Vec<(String, Color, String)>,
    /// Deterministic watchdog state (`crate::watchdog::runner`). Memory only.
    watchdog: crate::watchdog::WatchdogState,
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
    /// `/account` (no argument) settings overlay (owns every key while open).
    account_panel: Option<crate::mode::account_panel::AccountPanel>,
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
    /// `schedule_task`: this session's pending tasks (shared with the
    /// tool on the agent's registry), and whether the current turn is
    /// one firing.
    schedule: crate::schedule::Schedule,
    schedule_turn: bool,
    /// The next `StartTurn` was typed by the user (keyboard), so it is
    /// attended even while a goal is live: `ask_user` stays available.
    user_typed_turn: bool,
    pending_chat: Option<PendingChat>,
    recovered_chats: std::collections::VecDeque<String>,
    chat_withdrawn: bool,
    /// The Pending-area preview captured at submit time: the editor's
    /// SHOWN lines (chips stay `[paste#N · N lines]` labels) when the
    /// submitted editor held chips. Enter clears the buffer — chips
    /// included — before the Submit action comes back, so the form has
    /// to be snapshotted on the way through. Consumed when the turn
    /// actually starts ([`PendingChat::shown`]); dropped everywhere
    /// else so a queued or refused submission cannot leak its form
    /// into a later turn's preview.
    pending_chat_shown: Option<String>,
    /// Manual steering messages typed while a turn runs that the model
    /// has not taken yet: the dock's `Queued` area, retrievable with ↑
    /// on the first editor line. Shared with the running turn by
    /// `Arc` (the channel marker carries a clone), so the turn's take
    /// at a model-call boundary and the user's retrieve can each
    /// succeed at most once for the same message.
    steer_ledger: std::sync::Arc<crate::steer_ledger::SteerLedger>,
    /// When the last key reached the main editor. With a non-empty
    /// editor it keeps agent reports / plugin messages from starting a
    /// turn under the user's hands ([`App::hold_unsolicited`]).
    last_edit_key_at: Option<std::time::Instant>,
    /// Non-user follow-ups (agent reports, plugin overflow) being held
    /// back while the user types; the dock status row shows the count.
    /// Refreshed by the idle ticker, 0 when nothing is held.
    reports_waiting: usize,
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
    /// Catalogue index of this turn's first tip (tips::first_index at turn start).
    tips_start: usize,
    /// Previous turn's `tips_start`, so consecutive turns open on different tips.
    tips_prev_first: Option<usize>,
    /// Cached tip language (tips::resolve_lang); refreshed on settings change.
    tips_lang: crate::mode::tips::TipLang,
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
    /// The model's thinking stream (`ThinkingDelta` text: Anthropic
    /// reasoning traces / `<think>` blocks). Kept only so the status
    /// strip can scroll it as a single-line ticker — thinking never
    /// enters scrollback.
    thinking_buf: String,
    /// While true the status strip shows `✻ thinking · NNs` plus the
    /// scrolling ticker for `thinking_buf`. Set by the first
    /// `ThinkingDelta` of a run; cleared by the first real content
    /// event (text/tool/error/skill), by Esc, and at turn end — the
    /// ticker vanishes the moment thinking is over.
    thinking_active: bool,
    /// When the current thinking run started: the `· NNs` clock on
    /// the ticker line. `None` unless `thinking_active`.
    thinking_started_at: Option<std::time::Instant>,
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
    /// When the assistant is streaming (or awaiting first token),
    /// show the thinking strip in the dock — `✻ thinking · NNs` with
    /// a scrolling ticker while thinking, `⣷ thinking (X.Xs)` while
    /// waiting on the model. `None` = idle.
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
    compact_queue: std::collections::VecDeque<QueuedTurn>,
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
            account_routing_stale: false,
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
            thinking_active: false,
            thinking_started_at: None,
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
            session_conn: None,
            agent_watch_lines: Vec::new(),
            watchdog: crate::watchdog::WatchdogState::new(watchdog_cfg),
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
            account_panel: None,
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
            schedule: crate::schedule::Schedule::new(),
            schedule_turn: false,
            user_typed_turn: false,
            pending_chat: None,
            pending_chat_shown: None,
            recovered_chats: Default::default(),
            chat_withdrawn: false,
            steer_ledger: Default::default(),
            last_edit_key_at: None,
            reports_waiting: 0,
            wakeup_tool_on: false,
            turn_tool_calls: 0,
            background_pending: false,
            background_note: None,
            goal_restore: None,
            turn_retry: None,
            turn_retries: 0,
            retry_turn_starting: false,
            settings_file: crate::settings_toml::SettingsFile::default(),
            tips_start: 0,
            tips_prev_first: None,
            tips_lang: crate::mode::tips::env_lang(),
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

/// Raw editor contents are distinct from the prompt sent to the model
/// (which may have been trimmed or unescaped).
#[derive(Debug)]
struct PendingChat {
    gate: ChatCommit,
    text: String,
    draft: String,
    /// How the pending preview draws: `Some(shown)` when the submitted
    /// editor held paste/image chips (`shown` = the chip-label display
    /// text, joined with `\n`), `None` to preview the prompt text.
    shown: Option<String>,
}

impl PendingChat {
    /// The text the Pending area shows while the first reply is
    /// awaited: the editor's own rendering when it held chips, the
    /// (trimmed) prompt otherwise. Always sanitized to display width.
    fn preview_text(&self) -> String {
        let raw = match &self.shown {
            Some(shown) => shown.as_str(),
            None => self.text.as_str(),
        };
        // Per line: `sanitize` drops every control char, `\n` included,
        // which would fold a multi-line prompt into one preview line.
        raw.lines().map(agents_strip::sanitize).collect::<Vec<_>>().join("\n")
    }
}

#[derive(Debug, PartialEq, Eq)]
enum QueuedTurn {
    Other(String),
    Chat { text: String, draft: String },
}

impl QueuedTurn {
    fn text(&self) -> &str {
        match self {
            Self::Other(text) | Self::Chat { text, .. } => text,
        }
    }

    fn into_action(self) -> KeyAction {
        match self {
            Self::Other(text) => KeyAction::StartTurn(text),
            Self::Chat { text, draft } => KeyAction::ChatTurn { text, draft },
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
    ChatTurn { text: String, draft: String },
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
    /// `/stats …` (raw argument string).
    Stats(String),
    Backup(String),
    /// A decision in the backup import review overlay.
    BackupImport(crate::mode::backup_import::ImportEvent),
    /// A decision in the `/profile edit|create` overlay.
    ProfileEditor(crate::mode::profile_editor::EditorEvent),
    /// A change or close in the `/account` settings overlay.
    AccountPanel(crate::mode::account_panel::PanelEvent),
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
    /// `/schedule …` parsed.
    Schedule(crate::schedule::ScheduleCmd),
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
    if let Some(p) = app.account_panel.as_mut() {
        return match p.handle_key(k) {
            crate::mode::account_panel::PanelEvent::None => KeyAction::Nothing,
            ev => KeyAction::AccountPanel(ev),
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
    if app.profile_wizard.is_some() || app.account_editor.is_some() || app.account_panel.is_some() || app.backup_prompt.is_some() || app.profile_picker.is_some() {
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

    // Esc interrupts a streaming turn, or withdraws a pending prompt.
    // During the pending window, let any editor overlay own Esc first.
    if k.code == KeyCode::Esc && k.modifiers.is_empty() && app.status == Status::Streaming
        && !(app.pending_chat.is_some() && (app.model_picker.is_some() || app.palette.is_some()))
    {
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
                        stage_pending_shown(app);
                        app.input.clear();
                        // No completion match doesn't make `/account` prose.
                        return match account_args {
                            Some(arg) => {
                                app.input.push_history(&text);
                                dispatch_slash(SlashCmd::Account, arg)
                            }
                            None => submit_from_editor(app, text),
                        };
                    }
                    return KeyAction::Nothing;
                }
            }
        }
    }

    // Recover an unsent prompt without replacing the current editor text.
    if k.code == KeyCode::Char('r') && k.modifiers == KeyModifiers::ALT
        && !app.recovered_chats.is_empty() && app.capture == CaptureMode::None
    {
        if app.input.is_empty() {
            if let Some(draft) = app.recovered_chats.pop_back() {
                app.input.restore_draft(&draft);
                sync_palette(app);
            }
        }
        return KeyAction::Nothing;
    }

    // ── ↑ on the first editor line takes back waiting steers. ────────
    // The messages the user typed while the turn was running that the
    // model has not taken yet (the dock's `Queued` area), oldest first,
    // placed in front of whatever is in the editor. Taking them out of
    // the ledger is the retrieval half of the exclusivity contract:
    // the running turn's take at a model-call boundary now gets `None`
    // for these ids, so a message is either back here or in the model,
    // never both, and it reaches scrollback at most once (when a turn
    // eventually takes it).
    //
    // Only a plain ↑ on the first line: elsewhere in the buffer Up
    // still moves between lines, Shift+Up keeps its own bindings, and
    // with nothing waiting the key falls through to the normal
    // history walk untouched. Modals and capture modes never reach
    // this — they return earlier.
    if k.code == KeyCode::Up
        && k.modifiers.is_empty()
        && app.capture == CaptureMode::None
        && app.input.cursor().0 == 0
        && !app.steer_ledger.is_empty()
    {
        let taken = app.steer_ledger.take_all();
        if !taken.is_empty() {
            app.input.prepend_text(&taken.join("\n"));
            sync_palette(app);
            return KeyAction::Nothing;
        }
    }

    // ── Otherwise route through the text buffer. ────────────────────
    // Enter clears the buffer (chip table included) before the submit
    // is handled: stage the shown form while it still exists.
    if k.code == KeyCode::Enter && !k.modifiers.contains(KeyModifiers::SHIFT) {
        stage_pending_shown(app);
    }
    app.last_edit_key_at = Some(std::time::Instant::now());
    let action = app.input.handle_key_without_submit_history(k);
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
                    app.input.push_history(&text);
                    let t = text.trim().to_string();
                    if t.is_empty() {
                        KeyAction::SummaryChosen(SummaryChoice::DefaultSummary)
                    } else {
                        KeyAction::RunCustomSummary(t)
                    }
                }
                CaptureMode::None => submit_from_editor(app, text),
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
fn submit_from_editor(app: &mut App, draft: String) -> KeyAction {
    match submit_or_chat(app, &draft) {
        KeyAction::StartTurn(text) => {
            capture_pending_shown(app, &draft);
            KeyAction::ChatTurn { text, draft }
        }
        other => {
            // Refused, queued or rerouted (command, steer, compaction
            // queue): the form never reaches this turn, so the staged
            // snapshot has no owner.
            app.pending_chat_shown = None;
            app.input.push_history(&draft);
            other
        }
    }
}

/// Snapshot the editor's SHOWN form (chips as their labels) just
/// before a submit clears the buffer — the chip table goes with it, so
/// the preview can only come from here. `None` without chips.
fn stage_pending_shown(app: &mut App) {
    app.pending_chat_shown = app
        .input
        .has_chips()
        .then(|| app.input.display().0.join("\n"));
}

/// Keep the staged shown form for a submission that is about to become
/// a pending chat, if it differs from the prompt. Consumed when the
/// turn actually starts; everything else drops it.
fn capture_pending_shown(app: &mut App, draft: &str) {
    app.pending_chat_shown = app
        .pending_chat_shown
        .take()
        .filter(|shown| {
            // Trimmed the same way the prompt text is: a whitespace-only
            // difference must not decide which form previews.
            shown.trim() != draft.trim()
        });
}

fn submit_or_chat(app: &App, text: &str) -> KeyAction {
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
    if app.status == Status::Streaming && !app.chat_withdrawn {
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
    ("list", "Show all accounts (no argument opens the settings panel)"),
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
        "/schedule" => (SlashCmd::Schedule, &[
            ("list", "List pending scheduled tasks"),
            ("cancel", "Cancel a scheduled task: cancel <id|all>"),
        ]),
        STATS_SLASH => (SlashCmd::Stats, &[
            ("tools", "Tool call durations per class: [--all] [filter]"),
            ("model-response", "Model response times across sessions: [filter]"),
            ("outcomes", "Dispatch success per account/model × difficulty: [filter]"),
            ("backfill-outcomes", "Import finished agent archives into outcomes: [dir]"),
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
    if app.base_confirm.is_some() || app.profile_delete.is_some() || app.profile_wizard.is_some() || app.account_editor.is_some() || app.backup_prompt.is_some() || app.backup_import.is_some() || app.profile_editor.is_some() || app.account_panel.is_some() || app.profile_picker.is_some() || app.ask_user.is_some() {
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
    // A buffer that opens with a paste/image chip starts with an object,
    // not a command, whatever the text behind the chip begins with.
    if app.input.starts_with_chip() {
        app.palette = None;
        app.palette_arg_prefix = None;
        app.palette_arg_cache = None;
        return;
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
            reg.mark_stop_source("all", "user");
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
        .map(|id| {
            reg.mark_stop_source(&id, "user");
            id
        })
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

/// `/usage`'s balance section: one row per account with a balance status
/// (cache / `stats.db` only; a refresh runs in the background).
fn balance_status_lines(home: &std::path::Path, width: usize) -> Vec<Line<'static>> {
    use crate::provider::balance;
    let Ok(store) = crate::account::AccountStore::load_in(home) else { return Vec::new() };
    let rows: Vec<_> = store.accounts().keys().filter_map(|id| balance::status_for(home, id)).collect();
    let mut block = StatusBlock::new("Balance", width, 10);
    if rows.is_empty() {
        block.row(2, "No account balance known yet (fetching in the background where supported).", STATUS_DIM);
        return block.lines;
    }
    for s in rows {
        let (text, colour) = balance::balance_label(&s, s.stale);
        block.row(4, &format!("{}  {text}", s.account), Style::new().fg(colour));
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
    // Esc / Ctrl+C: the thinking ticker dies at once, not when the
    // turn's event channel finally closes.
    end_thinking(app);
    let Some(ct) = cancel else { return };
    crate::diagnostics::emit(
        crate::diagnostics::Metric::CancelRequested,
        crate::diagnostics::Label::None,
        crate::diagnostics::Numbers { items: Some(1), ..Default::default() },
    );
    if app.pending_chat.as_ref().is_some_and(|chat| chat.gate.withdraw()) {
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
fn recover_pending_chat(app: &mut App) {
    let Some(chat) = app.pending_chat.take() else { return };
    if app.input.is_empty() && !dock_overlay_open(app)
        && app.capture == CaptureMode::None && app.capture_key_for.is_none()
        && app.profile_wizard.is_none() && app.account_editor.is_none()
        && app.profile_editor.is_none() && app.account_panel.is_none() && app.profile_picker.is_none()
        && app.backup_prompt.is_none() && app.backup_import.is_none()
        && app.base_confirm.is_none() && app.ask_user.is_none() && app.sudo_pending.is_none()
    {
        app.input.restore_draft(&chat.draft);
        sync_palette(app);
    } else {
        app.recovered_chats.push_back(chat.draft);
    }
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
        SlashCmd::Stats => KeyAction::Stats(arg),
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
        SlashCmd::Schedule => match crate::schedule::parse_args(&arg) {
            Ok(cmd) => KeyAction::Schedule(cmd),
            Err(msg) => KeyAction::GoalLoopUsage(format!("{msg}\n{}", crate::schedule::USAGE)),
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
/// interactive main agent can have (someone is there to answer), and
/// `schedule_task`, which only the TUI's idle loop can fire.
fn interactive_orchestrator_registry(app: &App) -> ToolRegistry {
    let mut r = crate::tool::ToolRegistry::orchestrator();
    r.add_ask_user(app.ask_user_tool.clone());
    r.add_schedule_task(app.schedule.tool());
    r
}

/// Whether the turn about to start is driven by unattended automation:
/// a live (not paused) `/goal`, a `/loop` iteration, or a due
/// `schedule_task` firing. A paused goal
/// waits for the user, and a plain chat turn between loop iterations
/// has the user at the keyboard, so both keep `ask_user`.
///
/// Milestone-2 hook: a preflight interview (interactive, read-only
/// preparation and goal acceptance/evidence agreement before `/goal`
/// starts; a lighter one for `/loop`) belongs BEFORE automation flips
/// this to true — i.e. in `handle_goal_cmd`/`handle_loop_cmd` before
/// the kickoff `StartTurn`, while `ask_user` is still available.
fn unattended_automation_turn(app: &App) -> bool {
    app.goal.as_ref().is_some_and(|g| g.paused.is_none())
        || (app.loop_turn && app.loop_state.is_some())
        || app.schedule_turn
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
        } else if let Some(parent) = crate::tool::agent::installed_launch_spec().and_then(|s| s.parent) {
            // Workers inherit this model: its frontier status sets the ceiling.
            let best = crate::worker_routing::default_max_difficulty(&parent.model);
            prompt.push_str("\n\n");
            prompt.push_str(&crate::agent::system_prompt::highest_difficulty_line(Some(best)));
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
    if app.sudo_pending.is_some() || app.backup_import.is_some() || app.profile_editor.is_some() || app.account_panel.is_some() {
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

/// Output of `/stats …` for a session in `cwd` (the current repo is the
/// directory name of its repo root, as the baseline records it).
fn stats_command_lines(arg: &str, cwd: &std::path::Path) -> Vec<String> {
    crate::stats::command_lines(arg, cwd).0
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
    let mut follow_up_slot: std::collections::VecDeque<QueuedTurn> =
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
                // Avoid splitting an in-progress assistant line.
                // Thinking needs no guard of its own: it never draws a
                // scrollback line (status-strip ticker only). During
                // dispatch, ToolCall has already flushed the stream buffer.
                if app.stream_buf.is_empty() {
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
                if compacting(app) || app.base_confirm.is_some() || app.profile_delete.is_some() || app.profile_editor.is_some() || app.account_panel.is_some() || app.profile_picker.is_some() || app.profile_wizard.is_some() || app.account_editor.is_some() || app.backup_prompt.is_some() || app.backup_import.is_some() {
                    // Nothing new starts while a modal setup or compaction is active.
                } else if app.status != Status::Streaming && turn_task.is_none() {
                    // Agent reports / plugin messages never start a turn
                    // while the user is writing; see `hold_unsolicited`.
                    let hold = app.hold_unsolicited(std::time::Instant::now());
                    let waiting = if hold { unsolicited_waiting(&agent_report_slot) } else { 0 };
                    if waiting != app.reports_waiting {
                        app.reports_waiting = waiting;
                        redraw(term, app)?;
                    }
                    if let Some(next) = pick_follow_up_held(None, &mut follow_up_slot, &mut agent_report_slot, &app.steer_ledger, hold) {
                        handle_action(
                            next.into_action(),
                            app, term, &agent_slot,
                            &mut ag_rx, &mut steer_tx_slot, &mut follow_up_slot, &mut cancel, &mut turn_task,
                        ).await?;
                    }
                } else if app.status == Status::Streaming {
                    app.reports_waiting = 0;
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
                let idle = app.status != Status::Streaming && turn_task.is_none() && !compacting(app) && app.base_confirm.is_none() && app.profile_delete.is_none() && app.profile_editor.is_none() && app.account_panel.is_none() && app.profile_picker.is_none() && app.profile_wizard.is_none() && app.account_editor.is_none() && app.backup_prompt.is_none() && app.backup_import.is_none();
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
                if app.account_routing_stale {
                    if let Ok(mut g) = agent_slot.try_lock() {
                        if g.is_some() {
                            app.account_routing_stale = false;
                            refresh_account_routing(app, g.as_mut());
                        }
                    }
                }
                let was_empty = app.agents_view.is_empty();
                refresh_git_branch(app, std::time::Instant::now());
                let registry_snapshot = crate::agent_registry::global().map(|reg| reg.snapshot()).unwrap_or_default();
                app.agents_view.refresh(&registry_snapshot, std::time::Instant::now());
                let became_empty = !was_empty && app.agents_view.is_empty();
                reset_strip_expanded_on_became_empty(app, became_empty);
                // Deterministic watchdog over every live agent.
                let watch_wrote_scrollback = poll_watchdog(term, app, &agent_slot, idle)?;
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
                    || !app.schedule.is_empty()
                    || !app.agents_view.is_empty()
                    || became_empty
                    || app.agent_panel.is_some()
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
                    Some(Ok(Event::Paste(s))) if app.account_panel.is_some() => {
                        if let Some(p) = app.account_panel.as_mut() { p.paste(&s); }
                    }
                    Some(Ok(Event::Paste(s))) if app.base_confirm.is_none() && app.profile_delete.is_none() && app.backup_import.is_none() => {
                        paste_into_input(app, &s);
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
                        end_thinking(app);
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
                        let withdrawn = std::mem::take(&mut app.chat_withdrawn);
                        let uncommitted = withdrawn || app.pending_chat.is_some();
                        recover_pending_chat(app);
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
                        // Same typing guard as the idle ticker: reports wait for the user.
                        let hold = app.hold_unsolicited(std::time::Instant::now());
                        let follow_up = pick_follow_up_held(from_agent, &mut follow_up_slot, &mut agent_report_slot, &app.steer_ledger, hold);
                        // /loop: a finished iteration schedules the next.
                        after_loop_iteration(term, app, was_cancelled || withdrawn, turn_error.as_deref())?;
                        // A scheduled task's turn is over: the next turn is attended again.
                        app.schedule_turn = false;
                        if app.background_pending && (was_cancelled || uncommitted) {
                            app.background_pending = false;
                            app.background_note = None;
                            dim_line(term, "◐ background hand-off cancelled")?;
                        }
                        if uncommitted && app.goal.is_some() {
                            after_goal_turn(term, app, &agent_slot, true, None).await?;
                        }
                        if let Some(next) = follow_up {
                            handle_action(
                                next.into_action(),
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
                        } else if uncommitted {
                            // The original prompt is a draft, not a retry candidate.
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
    follow_up: &mut std::collections::VecDeque<QueuedTurn>,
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
        KeyAction::Schedule(cmd) => {
            for l in schedule_cmd_lines(app, cmd, std::time::Instant::now()) {
                goal_line(term, &l, Color::Magenta)?;
            }
        }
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
            // cached on the tick serves just as well, so Dream can start
            // mid-turn.
            let conn = agent_slot
                .lock()
                .await
                .as_ref()
                .map(|a| (a.model.clone(), a.base_url.clone(), a.api_key.clone()))
                .or_else(|| app.session_conn.clone());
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
        KeyAction::AccountPanel(ev) => account_panel_event(term, app, agent_slot, ev).await?,
        KeyAction::Backup(arg) => {
            if app.status == Status::Streaming || compacting(app) {
                command_lines(term, ["backup: wait for the current turn to finish".into()])?;
            } else {
                start_backup(term, app, &arg)?;
            }
        }
        KeyAction::Stats(arg) => command_lines(term, stats_command_lines(&arg, &app.cwd))?,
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
        KeyAction::NewSession | KeyAction::OpenResumePicker | KeyAction::ResumeSession(_)
            | KeyAction::ShowCurrentName | KeyAction::ApplyName(_)
            | KeyAction::ListSessions | KeyAction::CleanSessions(_) => {
            return session_actions(action, app, term, agent_slot).await;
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
        KeyAction::CleanAgents(_) | KeyAction::ListAgents | KeyAction::OpenAgentsPicker
            | KeyAction::ContinueAgent { .. } | KeyAction::MergeAgent(_)
            | KeyAction::ResolveAgent(_) | KeyAction::StopAgents(_) | KeyAction::ShowWorkerUsage
            | KeyAction::AgentsUsage(_) | KeyAction::SetOrchestrator(_)
            | KeyAction::ShowOrchestrator | KeyAction::OrchestratorUsage(_) => {
            return agent_commands(action, app, term, agent_slot).await;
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
        KeyAction::ApplyExport(_) | KeyAction::ApplyImport(_) => {
            return export_import_actions(action, app, term, agent_slot).await;
        }
        KeyAction::ShowHotkeys | KeyAction::ShowSettings | KeyAction::ShowKeybindings
            | KeyAction::ShowSkills | KeyAction::ShowTestImage | KeyAction::ShowImage(_)
            | KeyAction::ShowMcp | KeyAction::ShowTools => {
            return show_actions(action, app, term, agent_slot).await;
        }
        KeyAction::OpenForkPicker | KeyAction::ForkChosen(..) | KeyAction::SummaryChosen(_)
            | KeyAction::RunCustomSummary(_) | KeyAction::SummaryFinished(_)
            | KeyAction::CancelPendingFork => {
            return fork_summary_actions(action, app, term, agent_slot).await;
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
        KeyAction::StartTurn(msg)
            if compacting(app) || !app.compact_queue.is_empty() => {
                app.compact_queue.push_back(QueuedTurn::Other(msg));
            }
        // A manual steer never waits in the compaction queue and never
        // echoes into scrollback: it goes straight to the pending
        // ledger, where the dock shows it and ↑ can take it back. The
        // running turn is notified with a marker; if no turn is live,
        // the channel is full, or compaction holds the input, the
        // entry simply waits for the next idle pick.
        KeyAction::SteerTurn(msg) => {
            steer_manual(app, steer_tx.as_ref(), msg);
        }
        KeyAction::ChatTurn { text, draft } if compacting(app) || !app.compact_queue.is_empty() => {
            app.pending_chat_shown = None;
            app.compact_queue.push_back(QueuedTurn::Chat { text, draft });
        }
        start @ (KeyAction::StartTurn(_) | KeyAction::ChatTurn { .. }) => {
            let (msg, draft) = match start {
                KeyAction::StartTurn(msg) => (msg, None),
                KeyAction::ChatTurn { text, draft } => (text, Some(draft)),
                _ => unreachable!(),
            };
            if app.status == Status::Streaming {
                app.user_typed_turn = false;
                // Parked behind a running turn: the staged chip form
                // must not leak into whichever turn starts next.
                app.pending_chat_shown = None;
                if let Some(draft) = draft {
                    app.compact_queue.push_back(QueuedTurn::Chat { text: msg, draft });
                }
                return Ok(());
            }
            if draft.is_some() {
                if let Some(g) = app.goal.as_mut() {
                    g.resume_on_user_prompt();
                }
                app.user_typed_turn = true;
            }
            if std::mem::take(&mut app.retry_turn_starting) {
                // An automatic retry: the user's message is already in
                // context and on screen.
            } else {
                // A new prompt gets a fresh retry allowance.
                cancel_turn_retry(app);
                app.turn_retries = 0;
                if draft.is_none() {
                    render_prompt_echo(term, app, &msg)?;
                }
            }
            let gate = draft.as_ref().map(|_| ChatCommit::default());
            // Taken unconditionally: a non-chat start must not leave a
            // staged form for a later turn to pick up.
            let shown = app.pending_chat_shown.take();
            app.pending_chat = draft.zip(gate.clone()).map(|(draft, gate)| PendingChat {
                gate,
                shown,
                text: msg.clone(),
                draft,
            });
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
                let result = match gate {
                    Some(gate) => a.run_chat_turn(&msg, &tx, ct_task, steer_rx, gate).await,
                    None => a.run_turn(&msg, &tx, Some(ct_task), Some(steer_rx)).await,
                };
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
            reset_tips_for_turn(app);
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

/// Session lifecycle: `/new`, the resume picker, `/resume`, the current
/// session's name and `/sessions`.
async fn session_actions(
    action: KeyAction,
    app: &mut App,
    term: &mut Term,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) -> Result<()> {
    match action {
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
        _ => {}
    }
    Ok(())
}

/// Agent registry commands: cleanup, the agents picker, continue / merge /
/// resolve / stop, and the orchestrator switch.
async fn agent_commands(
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
        _ => {}
    }
    Ok(())
}

/// `/export` and `/import`: typing the path and applying it.
async fn export_import_actions(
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
        _ => {}
    }
    Ok(())
}

/// The `/show…` family: hotkeys, settings, keybindings, skills, images,
/// MCP servers and the tool list.
async fn show_actions(
    action: KeyAction,
    app: &mut App,
    term: &mut Term,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) -> Result<()> {
    match action {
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
        _ => {}
    }
    Ok(())
}

/// Forking a session and picking / finishing a summary.
async fn fork_summary_actions(
    action: KeyAction,
    app: &mut App,
    term: &mut Term,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) -> Result<()> {
    match action {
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
        _ => {}
    }
    Ok(())
}


/// Choose the next turn's text from the follow-up sources, in order.
///
/// 1. `Agent::pending_follow_ups` — a `SteerMessage::FollowUp` handled
///    inside the turn, or a steer `drain_steer_to_follow_ups` demoted.
/// 2. `follow_up_slot` — a human's line that missed its turn, noticed
///    out here in the window where the agent is out of the slot.
/// 3. the pending ledger — a manual steer the running turn never took
///    (the dock's `Queued` area). Started as a [`QueuedTurn::Chat`] so
///    the first-reply withdrawal gate applies: no echo until the reply
///    commits, Esc before that puts the text back in the editor. It
///    sits behind `follow_up_slot` on purpose: a line already queued
///    there is older, and the old `steer_or_queue` rule — once an
///    older message is queued, later ones stay behind it — is what
///    this ordering preserves.
/// 4. `plugin_send`'s overflow — a plugin message with no live channel.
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
/// all sources: source 4 additionally clears §2.4's rule 1 and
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
/// v0.13 adds a source between the human's queued line and the
/// plugin overflow: finished background-agent reports (D-06). It reads
/// `agent_reports` (a send that `send_agent_reports_to_turn` could not
/// steer into a live turn) before a fresh `take_reports()`, so an
/// earlier failed send is delivered before a later report leapfrogs it.
/// Placed after the human sources (typed and watched land) but before
/// the plugin's, matching the plugin's existing "goes LAST" rationale.
#[cfg(test)]
fn pick_follow_up(
    from_agent: Option<String>,
    slot: &mut std::collections::VecDeque<QueuedTurn>,
    agent_reports: &mut std::collections::VecDeque<String>,
    ledger: &crate::steer_ledger::SteerLedger,
) -> Option<QueuedTurn> {
    pick_follow_up_with_registry(from_agent, slot, agent_reports, crate::agent_registry::global().as_deref(), ledger)
}

/// How long after the last editor key the user still counts as typing.
const TYPING_QUIET: std::time::Duration = std::time::Duration::from_secs(3);

impl App {
    /// True while non-user follow-ups (agent reports, watchdog warns,
    /// plugin messages) must not start a turn: the editor holds a draft
    /// (chips included) or a key reached it within [`TYPING_QUIET`].
    fn hold_unsolicited(&self, now: std::time::Instant) -> bool {
        !self.input.is_empty()
            || self.last_edit_key_at.is_some_and(|t| now.saturating_duration_since(t) < TYPING_QUIET)
    }
}

/// Reports / plugin messages waiting on the user's input to finish.
fn unsolicited_waiting(agent_report_slot: &std::collections::VecDeque<String>) -> usize {
    agent_report_slot.len()
        + crate::agent_registry::global().map_or(0, |r| r.pending_report_count())
        + crate::plugin_send::pending_count()
}

/// The dock hint for [`unsolicited_waiting`] reports; `None` for zero.
fn reports_waiting_hint(n: usize) -> Option<String> {
    (n > 0).then(|| format!("{n} agent report(s) waiting · send or clear input to deliver"))
}

/// [`pick_follow_up`] for the idle ticker: with `hold` set only the
/// user's own sources (`follow_up_slot`, the steer ledger) are taken;
/// agent reports and plugin messages stay queued untouched.
fn pick_follow_up_held(
    from_agent: Option<String>,
    slot: &mut std::collections::VecDeque<QueuedTurn>,
    agent_reports: &mut std::collections::VecDeque<String>,
    ledger: &crate::steer_ledger::SteerLedger,
    hold: bool,
) -> Option<QueuedTurn> {
    pick_follow_up_with_registry_held(from_agent, slot, agent_reports, crate::agent_registry::global().as_deref(), ledger, hold)
}

/// Same as [`pick_follow_up`], but takes the registry explicitly so
/// tests are not at the mercy of the process-wide `OnceLock` (which
/// only ever accepts its FIRST caller and is shared with every other
/// test in this binary).
#[cfg(test)]
fn pick_follow_up_with_registry(
    from_agent: Option<String>,
    slot: &mut std::collections::VecDeque<QueuedTurn>,
    agent_reports: &mut std::collections::VecDeque<String>,
    reg: Option<&crate::agent_registry::AgentRegistry>,
    ledger: &crate::steer_ledger::SteerLedger,
) -> Option<QueuedTurn> {
    pick_follow_up_with_registry_held(from_agent, slot, agent_reports, reg, ledger, false)
}

/// [`pick_follow_up_with_registry`] with the typing guard: `hold`
/// skips the three non-user sources (see [`pick_follow_up_held`]).
fn pick_follow_up_with_registry_held(
    from_agent: Option<String>,
    slot: &mut std::collections::VecDeque<QueuedTurn>,
    agent_reports: &mut std::collections::VecDeque<String>,
    reg: Option<&crate::agent_registry::AgentRegistry>,
    ledger: &crate::steer_ledger::SteerLedger,
    hold: bool,
) -> Option<QueuedTurn> {
    from_agent.map(QueuedTurn::Other)
        .or_else(|| slot.pop_front())
        // The oldest waiting manual steer, as a Chat turn: the text is
        // both the prompt and the draft, so Esc before the first reply
        // hands back exactly what was typed (the delayed-echo
        // convention), and the reply commits it once.
        .or_else(|| ledger.take_next().map(|text| QueuedTurn::Chat {
            draft: text.clone(),
            text,
        }))
        .or_else(|| if hold { None } else { agent_reports.pop_front().map(QueuedTurn::Other) })
        .or_else(|| if hold { None } else { reg.and_then(|r| r.take_reports()).map(QueuedTurn::Other) })
        // `take_pending` also stages the turn origin, which is what
        // makes §2.4's rule 2 true for a turn a plugin STARTED (as
        // opposed to one it steered). `KeyAction::StartTurn`'s
        // `plugin_send::reset_turn()` promotes it a moment later.
        .or_else(|| if hold { None } else { crate::plugin_send::take_pending().map(|p| QueuedTurn::Other(p.text)) })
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

/// Park a manual mid-stream message in the pending ledger and notify
/// the running turn.
///
/// This is the keyboard path (`KeyAction::SteerTurn`) and it never
/// echoes: the message appears in the dock's `Queued` area instead of
/// scrollback, so the console gets it exactly once — when the turn
/// actually takes it at a model-call boundary (`SteerTaken`), or when
/// the next turn starts it (`ChatCommitted`, behind the withdrawn-
/// prompt gate from the first-reply convention). Nothing here is a
/// display, and nothing here is consumption: the ledger entry stays
/// until a consumer takes it, and ↑ can take it back until then.
///
/// The marker carries the id plus a clone of the ledger, so the turn's
/// take and the user's retrieve go through the same lock and exactly
/// one of them wins. A marker that does not reach a live channel (the
/// turn ended, the channel is full) costs nothing: the entry is
/// already waiting, and the next idle pick starts it as a turn.
fn steer_manual(
    app: &App,
    steer_tx: Option<&mpsc::Sender<SteerMessage>>,
    msg: String,
) {
    let id = app.steer_ledger.enqueue(msg);
    let delivered = steer_tx
        .is_some_and(|tx| tx.try_send(SteerMessage::ManualSteer {
            id,
            ledger: app.steer_ledger.clone(),
        }).is_ok());
    if !delivered {
        crate::diagnostics::emit(
            crate::diagnostics::Metric::SteerQueued,
            crate::diagnostics::Label::None,
            crate::diagnostics::Numbers {
                items: Some(1),
                follow_up_depth: Some(app.steer_ledger.len() as u64),
                ..Default::default()
            },
        );
    }
}

/// Route a mid-stream message into the running turn, or queue it as the
/// next turn if the turn ended first. The PLUGIN path (`send_user_message`)
/// and nothing else: a line the user typed goes through
/// [`steer_manual`] into the pending ledger instead, where it is
/// visible and retrievable rather than echoed.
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
    follow_up: &mut std::collections::VecDeque<QueuedTurn>,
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
            follow_up.push_back(QueuedTurn::Other(missed));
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

/// Footer segments for an active goal and loop.
fn goal_loop_segments(app: &App, now: std::time::Instant) -> Vec<String> {
    let mut out = Vec::new();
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
    out.extend(crate::schedule::footer_segment(&app.schedule.pending(), now));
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

/// Run a `/schedule` command; the lines to print. Pure so it can be tested.
fn schedule_cmd_lines(app: &App, cmd: crate::schedule::ScheduleCmd, now: std::time::Instant) -> Vec<String> {
    use crate::schedule::{CancelTarget, ScheduleCmd};
    match cmd {
        ScheduleCmd::List => crate::schedule::status_lines(&app.schedule.pending(), now),
        ScheduleCmd::Cancel(CancelTarget::All) => match app.schedule.cancel_all() {
            0 => vec!["No scheduled tasks.".into()],
            n => vec![format!("⏲ cancelled {n} scheduled task(s)")],
        },
        ScheduleCmd::Cancel(CancelTarget::Id(id)) => match app.schedule.cancel(id) {
            Some(t) => vec![format!("⏲ cancelled #{}: {}", t.id, t.task.split_whitespace().collect::<Vec<_>>().join(" "))],
            None => vec![format!("No scheduled task #{id} (see /schedule)")],
        },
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

/// `/new`, `/resume`, fork: a goal, loop or scheduled task belongs to its conversation.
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
    // Scheduled tasks belong to their conversation too.
    let n = app.schedule.cancel_all();
    if n > 0 {
        goal_line(term, &format!("⏲ {n} scheduled task(s) dropped ({why})"), Color::Magenta)?;
    }
    app.schedule_turn = false;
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
        || app.profile_editor.is_some() || app.account_panel.is_some() || app.profile_picker.is_some()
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
    // 3. A `schedule_task` that came due (one per tick, soonest first).
    if let Some(text) = take_due_scheduled(app, now) {
        dim_line(term, "⏲ running a scheduled task")?;
        return Ok(Some(text));
    }
    // 4. The loop.
    let pace = app.loop_state.as_ref().map(|l| l.pace);
    let want_tool = pace == Some(crate::loops::Pace::SelfPaced);
    sync_wakeup_tool(app, agent_slot, pace);
    match poll_loop(app, now, want_tool) {
        LoopPoll::Fire(text) => Ok(Some(text)),
        LoopPoll::Expired(n) => {
            goal_line(term, &format!("⟳ loop expired after 7 days ({n} iterations)"), Color::Magenta)?;
            Ok(None)
        }
        LoopPoll::Nothing => Ok(None),
    }
}

/// The next scheduled task's user message, if one is due and the user
/// is not writing (a draft or a key within the last few seconds holds
/// it, like agent reports: [`App::hold_unsolicited`]). Marks the turn
/// as a scheduled one, which runs unattended.
fn take_due_scheduled(app: &mut App, now: std::time::Instant) -> Option<String> {
    if app.hold_unsolicited(now) {
        return None;
    }
    let t = app.schedule.take_due(now)?;
    app.schedule_turn = true;
    Some(crate::schedule::fire_prompt(&t, now))
}

#[derive(Debug, PartialEq, Eq)]
enum LoopPoll {
    Nothing,
    /// The loop ran out its seven days after this many iterations.
    Expired(u32),
    Fire(String),
}

/// The `/loop` part of the idle tick: expire it, or fire an iteration
/// that is due — unless the user is writing ([`App::hold_unsolicited`]),
/// in which case it stays due and fires once the editor is quiet.
fn poll_loop(app: &mut App, now: std::time::Instant, want_tool: bool) -> LoopPoll {
    let hold = app.hold_unsolicited(now);
    let Some(l) = app.loop_state.as_mut() else { return LoopPoll::Nothing };
    if l.expired(now) {
        let n = l.iterations;
        app.loop_state = None;
        return LoopPoll::Expired(n);
    }
    if !l.due(now) || hold {
        return LoopPoll::Nothing;
    }
    if want_tool && !app.wakeup_tool_on {
        // The agent was busy; register the tool first, fire next tick.
        return LoopPoll::Nothing;
    }
    let prompt = match &l.prompt {
        Some(p) => p.clone(),
        None => crate::loops::default_prompt(&app.cwd).0,
    };
    let _ = crate::loops::take_wakeup();
    l.fired(now);
    let text = crate::loops::iteration_prompt(&prompt, l.pace, l.iterations);
    app.loop_turn = true;
    LoopPoll::Fire(text)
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

// ── deterministic watchdog ────────────────────────────────────────────

/// Refresh the per-agent timeline caches for this tick and publish each
/// live view into the strip (`watchdog::poll_timelines`). A worker with no
/// timeline keeps `live: None`, so the legacy text applies (T20).
fn poll_agent_timelines(app: &mut App, snapshot: &[crate::agent_registry::AgentEntry]) {
    let visible: std::collections::HashSet<String> = app.agents_view.agents().iter()
        .filter(|a| !a.state.is_terminal())
        .map(|a| a.id.clone())
        .collect();
    crate::watchdog::poll_timelines(&mut app.watchdog, snapshot, &visible);
    for info in app.agents_view.agents_mut() {
        if let Some(cache) = app.watchdog.timelines.get(&info.id) {
            info.live = cache.view.clone();
        }
        // Watchdog info findings are shown in place only (row marker and
        // panel line), never in the scrollback or the orchestrator's outbox.
        info.watch_note = app.watchdog.info_marker(&info.id);
        // The running tool's usual duration, when its class has a baseline.
        info.tool_expect = app.watchdog.expect_hint(&info.id);
    }
    if let Some(p) = app.agent_panel.as_mut() {
        p.view.watch_note = app.watchdog.info_line(&p.view.id);
        p.view.tool_expect = snapshot.iter().any(|e| e.id == p.view.id && !e.state.is_terminal())
            .then(|| app.watchdog.expect_line(&p.view.id)).flatten();
    }
}

/// Called on every tick: run the deterministic watchdog scan
/// (`watchdog::scan`) and queue its lines; they are printed only when idle,
/// so a report never cuts into a streaming reply. Only warnings reach the
/// scrollback, and each warning's first report also goes to the
/// orchestrator's outbox through the registry; info findings are shown on
/// the agent's strip row and panel instead (`poll_agent_timelines`).
fn poll_watchdog(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    idle: bool,
) -> Result<bool> {
    if let Ok(g) = agent_slot.try_lock() {
        if let Some(a) = g.as_ref() {
            app.session_conn = Some((a.model.clone(), a.base_url.clone(), a.api_key.clone()));
        }
    }
    let snap = crate::agent_registry::global().map(|r| r.snapshot()).unwrap_or_default();
    let idle_secs = std::env::var("NANOPI_STREAM_IDLE_TIMEOUT_SECS").ok().and_then(|v| v.trim().parse::<u64>().ok());
    // A line still waiting for an idle prompt belongs to an agent that may
    // have ended meanwhile: its old notice is dropped, not printed late.
    crate::watchdog::drop_ended_lines(&mut app.agent_watch_lines, &snap);
    let scanned_before = app.watchdog.scan_at();
    let now = std::time::Instant::now();
    let out = crate::watchdog::scan(&mut app.watchdog, &snap, now, idle_secs);
    // The strip's watchdog row shows the newest result, or a heartbeat
    // after a real scan that found nothing. Display only: the lines below
    // and the orchestrator notes are unchanged.
    if !snap.iter().any(|e| e.state == crate::agent_registry::AgentState::Running) {
        // Nothing running: the row hides, and a later run starts afresh.
        *app.agents_view.watch_mut() = Default::default();
    } else if app.watchdog.scan_at() != scanned_before {
        let checked = snap.iter().filter(|e| e.state == crate::agent_registry::AgentState::Running).count();
        let clock = chrono::Local::now().format("%H:%M").to_string();
        let (info, active) = (app.watchdog.first_info(), app.watchdog.has_findings());
        app.agents_view.watch_mut().record(&out.lines, info, active, checked, now, &clock);
    }
    for ((text, tone), agent) in out.lines.into_iter().zip(out.line_agents) {
        let colour = match tone {
            crate::watchdog::Tone::Warn => Color::Yellow,
            crate::watchdog::Tone::Info => Color::DarkGray,
        };
        app.agent_watch_lines.push((text, colour, agent));
    }
    if let Some(reg) = crate::agent_registry::global() {
        for note in out.registry {
            reg.push_entry(note);
        }
    }
    // Inserting scrollback clears the inline dock, even when no further
    // animated frames follow.
    let wrote_scrollback = idle && !app.agent_watch_lines.is_empty();
    if wrote_scrollback {
        for (text, colour, _) in std::mem::take(&mut app.agent_watch_lines) {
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
                    let ms = |t: Option<f64>| t.map_or_else(|| "—".into(), |t| format!("{t:.0} ms"));
                    block.row(6, &format!("Mean: first text {}, complete {}", ms(sample.mean_visible_ms()), ms(sample.mean_complete_ms())), STATUS_DIM);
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

/// Open the `/profile edit|create` overlay on the profile's current
/// routing and the discovered catalogue.
fn open_profile_setup(term: &mut Term, app: &mut App, home: &std::path::Path, name: String, create: bool) -> Result<()> {
    use crate::{account::AccountStore, profile, wizard, worker_routing};
    let result = (|| -> std::result::Result<_, String> {
        let path = profile::config_path_in(home, &name);
        let cfg = crate::config::load_config_from(Some(&path), &app.cwd).map_err(|_| "Cannot load profile/project config")?;
        let mut models = worker_routing::discovered(home, &AccountStore::load_in(home)?);
        for m in &mut models { worker_routing::apply_profile_metadata(m, cfg.workers.as_ref()); }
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
        let disabled = cfg.disabled_models.iter().map(ToString::to_string).collect();
        Ok((models, wizard::ProfileCurrent { model, pool, preference: cfg.work_preference(), disabled }))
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
        .with_outcomes(&crate::worker_routing::load_outcomes(chrono::Utc::now().timestamp_millis()));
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

async fn account_panel_event(term: &mut Term, app: &mut App, agent: &Arc<Mutex<Option<Agent>>>, ev: crate::mode::account_panel::PanelEvent) -> Result<()> {
    use crate::mode::account_panel::PanelEvent;
    match ev {
        PanelEvent::None => {}
        PanelEvent::Close => {
            app.account_panel = None;
            app.status_note = None;
        }
        PanelEvent::Changed => {
            app.model_probe = None;
            // Never wait on the agent from a key press: a running turn or
            // compaction can hold the slot for minutes and the panel would
            // stop answering keys. The file is already saved; routing is
            // refreshed now if the slot is free, otherwise on a later tick.
            match agent.try_lock() {
                Ok(mut g) => {
                    app.account_routing_stale = false;
                    refresh_account_routing(app, g.as_mut());
                }
                Err(_) => app.account_routing_stale = true,
            }
        }
        PanelEvent::EditAccount(id) => {
            app.account_panel = None;
            match crate::paths::nanopi_home().ok_or_else(|| "cannot resolve ~/.nanopi".to_string())
                .and_then(|home| crate::wizard::AccountEditor::open(&home, &id)) {
                Ok(editor) => app.account_editor = Some(AccountForm { editor, focus: 0, editing: false, confirm: false, error: None }),
                Err(e) => { redraw(term, app)?; return command_lines(term, [format!("account: {e}")]); }
            }
        }
    }
    redraw(term, app)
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
                        .or_else(|| crate::account_gate::disabled_reason(account, &m.id))
                        .map(|_| " · disabled".to_string())
                        .or_else(|| health.block(id, &m.id).map(|_| " · temporarily unavailable".into()))
                        .unwrap_or_default();
                    let mut tags = list.metadata(m);
                    let label = reference.to_string();
                    if let Some(tier) = cfg.workers.as_ref().and_then(|w| w.tiers.as_ref()).and_then(|tiers| tiers.get(&label)) {
                        tags.tier = Some(*tier);
                    }
                    let metrics = crate::models::picker_metrics(&m.id, tags, latency.get(&label).and_then(|x| x.mean_complete_ms()));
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
    // Globally disabled accounts/models (accounts.toml) cannot be switched to.
    if let Some(why) = store.accounts().get(&ep.account_id).and_then(|acc| crate::account_gate::disabled_reason(acc, &ep.model)) {
        return Err(format!("{}: {why} in accounts.toml", crate::worker_routing::model_label(&ep.account_id, &ep.model)));
    }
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

fn session_provider(app: &App, base_url: &str, api_key: &str, model: &str) -> Box<dyn crate::agent::loop_::Provider> {
    let vendor = crate::vendor::pick_vendor(app.cfg_provider.as_deref(), Some(base_url), model);
    let prompt_cache = crate::account::prompt_cache_override(crate::paths::nanopi_home().as_deref(), &app.account_id);
    let provider = crate::provider::build(app.api_kind, base_url, api_key, model, Some(vendor), app.inline_think_tags, prompt_cache);
    crate::provider::latency::wrap(provider, crate::paths::nanopi_home(), &app.account_id, model)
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
            next @ (Next::Probe | Next::SaveUnprobed) if w.account_home.is_some() => {
                let a = w.flow.answers();
                if next == Next::Probe {
                    let msg = match crate::wizard::probe_account_url(&a.base_url, &a.api_kind) {
                        Ok(url) => format!("Probing GET {url} …"),
                        Err(_) => "Probing endpoint…".to_string(),
                    };
                    say(term, msg.clone(), Color::Indexed(108))?;
                    app.status_note = Some(msg);
                    redraw(term, app)?;
                    let report = crate::wizard::probe_account(&a.base_url, &a.api_kind, &a.api_key).await;
                    let Some(w) = app.profile_wizard.as_mut() else {
                        return Ok(());
                    };
                    if !report.ok {
                        let failed = w.flow.account_probe_failed(&report);
                        // The failure lines are shown in red, not as wizard chatter.
                        for l in &failed.lines {
                            say(term, l.clone(), if l.starts_with("hint:") { Color::Yellow } else { Color::Red })?;
                        }
                        reply = crate::wizard::Reply { lines: vec![], next: failed.next };
                        continue;
                    }
                    say(term, report.ok_line(), Color::Indexed(108))?;
                }
                let mut w = app.profile_wizard.take().expect("checked above");
                app.status_note = None;
                if let Some(id) = w.flow.account_id() { w.name = id.to_string(); }
                let home = w.account_home.take().expect("account mode");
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
            Next::SaveUnprobed => {
                app.profile_wizard = None;
                app.status_note = None;
                return Ok(());
            }
            Next::Probe => {
                crate::wizard::save_target_draft(&w.target, &w.flow);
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
                        let w = app.profile_wizard.take().expect("checked above");
                        app.status_note = None;
                        say(term, "probe OK.".into(), Color::Indexed(108))?;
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
        Some("auto") => "Auto",
        Some("economy") => "Economy",
        Some("fast") => "Fast", // archives from before the Economy rename
        Some("high_quality") => "High Quality",
        Some("override") => "routing override",
        Some("agent_file") => "agent file",
        Some("fallback") => "fallback",
        Some("default") => "default",
        _ => "configured endpoint",
    };
    let changed = if notice.changed && source != "fallback" { "route changed · " } else { "" };
    let detail = if reason.is_empty() {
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

/// The first reply arrived: the pending prompt leaves the dock's
/// Pending area and becomes history. Returns the text to echo into the
/// output area — `Some` exactly once per pending chat, `None` after.
fn commit_pending_chat(app: &mut App) -> Option<String> {
    let chat = app.pending_chat.take()?;
    app.input.push_history(&chat.draft);
    Some(chat.text)
}

fn on_agent_event(term: &mut Term, app: &mut App, ev: AgentEvent) -> Result<()> {
    match ev {
        AgentEvent::ChatCommitted => {
            if let Some(text) = commit_pending_chat(app) {
                render_prompt_echo(term, app, &text)?;
            }
        }
        AgentEvent::SteerTaken { text } => {
            // The running turn took this message out of the pending
            // ledger at a model-call boundary: it is in context and in
            // the session file now, and this is the one moment it is
            // allowed into scrollback — before this it existed only in
            // the dock's `Queued` area (sending it was never a
            // display), and it must not be shown again later.
            render_prompt_echo(term, app, &text)?;
        }
        AgentEvent::TextDelta { text, .. } => {
            // Real assistant text → thinking is over (its ticker dies
            // here), then accumulate + emit full lines through the
            // markdown parser.
            end_thinking(app);
            app.stream_buf.push_str(&text);
            while let Some(nl) = app.stream_buf.find('\n') {
                let line: String = app.stream_buf.drain(..=nl).collect();
                let trimmed = line.trim_end_matches('\n');
                let spans = crate::render::markdown::render_line(trimmed, &mut app.md_state);
                insert_line(term, Line::from(spans))?;
            }
        }
        AgentEvent::ThinkingDelta { text, .. } => {
            // Thinking is status, not transcript: the delta only feeds
            // the status strip's scrolling ticker — never scrollback.
            note_thinking_delta(app, &text);
        }
        AgentEvent::ToolCall { call, .. } => {
            if call.name != crate::loops::TOOL_NAME {
                app.turn_tool_calls += 1;
            }
            flush_stream_buf(term, app)?;
            end_thinking(app);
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
            end_thinking(app);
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
            end_thinking(app);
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
            end_thinking(app);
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
            location: _,
            base_dir,
            body,
            user_message,
        } => {
            flush_stream_buf(term, app)?;
            end_thinking(app);
            render_skill_card(term, &name)?;
            // Stash for Ctrl-O expansion, using a second slot alongside
            // last_tool_output so tool + skill expand paths don't
            // collide. Expand-once semantics match tool expansion (see
            // BACKLOG.md — collapse-back isn't feasible on our
            // append-only scrollback).
            app.last_skill_block = Some(CollapsedSkill {
                name,
                base_dir,
                body,
                user_message,
                expanded: false,
            });
        }
        // A turn's thinking run ends with the turn. `Start` begins a
        // fresh one with no ticker yet, so clearing there is a no-op
        // that keeps stale state impossible across messages.
        AgentEvent::Done { .. } | AgentEvent::Start { .. } => end_thinking(app),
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

/// How much of the thinking stream the status-strip ticker keeps: the
/// most recent ~400 columns.
const THINKING_TICKER_WINDOW: usize = 400;
/// Columns the ticker advances per strip frame (120ms — the braille
/// spinner's cadence), so it scrolls rather than sits still.
const THINKING_TICKER_STEP: usize = 3;
/// Strip widths below this show only `✻ thinking · NNs` — no ticker.
const THINKING_TICKER_MIN_WIDTH: u16 = 40;

/// A thinking delta arrived: start (or continue) the ticker run and
/// append the text. Thinking NEVER reaches scrollback — newlines
/// become spaces so the whole stream stays one scrollable row, and
/// the window keeps only the most recent [`THINKING_TICKER_WINDOW`]
/// columns so a long run can't grow without bound.
fn note_thinking_delta(app: &mut App, text: &str) {
    if !app.thinking_active {
        app.thinking_active = true;
        app.thinking_started_at = Some(std::time::Instant::now());
    }
    for c in text.chars() {
        app.thinking_buf
            .push(if matches!(c, '\n' | '\r') { ' ' } else { c });
    }
    let len = app.thinking_buf.chars().count();
    if len > THINKING_TICKER_WINDOW {
        app.thinking_buf = app
            .thinking_buf
            .chars()
            .skip(len - THINKING_TICKER_WINDOW)
            .collect();
    }
}

/// Thinking is over — first real content event, Esc, or turn end.
/// Drop the ticker state; nothing was ever written to scrollback, so
/// there is nothing to erase there (zero residue by construction).
fn end_thinking(app: &mut App) {
    app.thinking_active = false;
    app.thinking_buf.clear();
    app.thinking_started_at = None;
}

/// How far the ticker has scrolled: [`THINKING_TICKER_STEP`] columns
/// per 120ms since the run started.
fn thinking_ticker_offset(started: std::time::Instant) -> usize {
    (started.elapsed().as_millis() / 120) as usize * THINKING_TICKER_STEP
}

/// The visible ticker slice: `window` scrolled by `offset` columns,
/// doubled so the wrap point reads seamlessly mid-scroll.
fn thinking_ticker_text(window: &str, offset: usize) -> String {
    if window.is_empty() {
        return String::new();
    }
    let len = window.chars().count();
    window
        .repeat(2)
        .chars()
        .skip(offset % len)
        .take(len)
        .collect()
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

/// Replace `\t` with four spaces so styled backgrounds fill the whole
/// visible line inside skill / user cards (and cut error tails in
/// tool cards). Bare `\t` bytes reach the terminal and are expanded by
/// the terminal itself using its DEFAULT (unstyled) background — the
/// styled span covers only the one tab character, leaving 3-7 columns
/// of black gap per tab. Most visible on TypeScript / Go / Makefile
/// output where tabs are the indent standard. See SCR-20260810-bfry.png
/// for the bug we're fixing.
fn expand_tabs(s: &str) -> String {
    s.replace('\t', "    ")
}

/// Lines of a failed tool's output echoed under the `Took` row. The
/// tail of the error is what says why it failed; the full output is
/// still one Ctrl+O away (`last_tool_output`).
const TOOL_ERROR_TAIL_LINES: usize = 3;

/// The rows of the minimal tool card: a blank separator, the `⚙ …`
/// head, the `Took …` row, up to [`TOOL_ERROR_TAIL_LINES`] error tail
/// lines on failure, and a closing blank:
///
///   (blank)
///   ⚙ $ ls /tmp       ← ⚙ + stashed leading/body, bold
///   Took 32ms         ← duration, plain
///   (blank)
///
/// No background anywhere: the two outcome colours are Indexed(108)
/// green (success) and Indexed(131) dusty rose (failure), the head
/// bold, the rest plain. The output preview, the `ctrl+o to expand`
/// truncation hint and the tinted divider rows are gone — the output
/// itself stays reachable with Ctrl+O. Every text row is
/// tab-expanded and cut to `width` so a long error line can't wrap
/// the card open.
fn tool_card_rows(
    pending: &PendingBar,
    content: &str,
    is_error: bool,
    elapsed_ms: u64,
    width: usize,
) -> Vec<Line<'static>> {
    // 256-colour Indexed(...) so it renders identically on truecolor
    // and 256-only terminals:
    //   108 = #87af87  soft green   (success, same as the strip)
    //   131 = #af5f5f  dusty rose   (failure)
    let fg = if is_error {
        Color::Indexed(131)
    } else {
        Color::Indexed(108)
    };
    let head_style = Style::default().fg(fg).add_modifier(Modifier::BOLD);
    let plain_style = Style::default().fg(fg);

    let took_str = if elapsed_ms < 50 {
        format!("Took {}ms", elapsed_ms)
    } else {
        format!("Took {:.1}s", elapsed_ms as f64 / 1000.0)
    };

    let head = fit_width(&format!("⚙{}{}", pending.leading, pending.body), width);
    let mut rows = vec![
        Line::from(""),
        Line::from(vec![Span::styled(head, head_style)]),
        Line::from(vec![Span::styled(took_str, plain_style)]),
    ];
    if is_error {
        // The last few lines of the failure, oldest of them first.
        let tail: Vec<&str> = content
            .lines()
            .rev()
            .take(TOOL_ERROR_TAIL_LINES)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        for line in tail {
            rows.push(Line::from(vec![Span::styled(
                fit_width(&expand_tabs(line), width),
                plain_style,
            )]));
        }
    }
    rows.push(Line::from(""));
    rows
}

/// Draw [`tool_card_rows`] into scrollback.
///
/// The pending bar text was stashed by the earlier ToolCall event,
/// matched on call id so a parallel batch can't mislabel a card. If
/// missing (replayed history, renumbered ids), we fall back to the
/// tool's name rather than dropping the head row: a card with no
/// header is unreadable, and the name is the one thing the result
/// event always carries.
fn render_tool_card(
    term: &mut Term,
    app: &mut App,
    call_id: &str,
    tool_name: &str,
    content: &str,
    is_error: bool,
    elapsed_ms: u64,
) -> Result<()> {
    let pending = take_pending_bar(app, call_id).unwrap_or_else(|| PendingBar {
        leading: match tool_name {
            "" => " tool ".to_string(),
            n => format!(" {} ", n.to_ascii_lowercase()),
        },
        body: String::new(),
        wait: BarWait::Run,
    });
    let width = usize::from(term.size()?.width.max(1));
    for row in tool_card_rows(&pending, content, is_error, elapsed_ms, width) {
        insert_line(term, row)?;
    }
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
    for line in summary.lines().map(str::trim).filter(|l| !l.is_empty()).take_while(|l| !l.starts_with("## ")).take(REPORT_PREVIEW_LINES) {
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
    end_thinking(app);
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
    if app.account_panel.is_some() {
        return crate::mode::account_panel::AccountPanel::wanted_height(term_rows, DOCK_HEIGHT);
    }
    if app.ask_user.is_some() {
        return crate::mode::ask_user::AskView::wanted_height(term_rows, DOCK_HEIGHT);
    }
    // The Queued area grows the dock exactly like the strip does —
    // and hides under the same conditions, so `draw_dock`'s layout and
    // this height always agree (a mismatch would squeeze the input
    // box, since the fixed rows would no longer fit). The Pending
    // preview sits above it and grows the dock by the same rule.
    let queued = queued_area_rows(app) + pending_area_rows(app);
    if term_rows < agents_strip::DETAIL_TERM_ROWS || dock_overlay_open(app) {
        return DOCK_HEIGHT + queued;
    }
    let detailed = agents_strip::detailed_strip_height_at(&app.agents_view, width);
    let compact = agents_strip::strip_height(&app.agents_view, term_rows, false);
    DOCK_HEIGHT + detailed.saturating_sub(compact) + queued
}

/// Rows the dock's `Queued` area needs: one header, up to
/// [`QUEUED_PREVIEW_ROWS`] message previews, and a remainder line when
/// more are waiting. Zero when nothing waits, when a dropdown overlay
/// owns the top of the dock (the menu wins the slack, exactly like the
/// compaction bar), or when the terminal cannot hold `DOCK_HEIGHT` plus
/// the area without pushing the dock off-screen — hidden beats broken.
fn queued_area_rows(app: &App) -> u16 {
    if dock_overlay_open(app) {
        return 0;
    }
    let total = app.steer_ledger.len();
    if total == 0 {
        return 0;
    }
    area_rows_for(total as u16, app.term_rows)
}

/// Rows the dock's `Pending` area needs: the same shape as the Queued
/// area — one header, up to [`QUEUED_PREVIEW_ROWS`] preview lines, and
/// a remainder line beyond that. Shown between Enter and the first
/// reply (the window `app.pending_chat` covers); hidden while an
/// overlay owns the dock, or when the terminal cannot hold the dock
/// plus the area.
fn pending_area_rows(app: &App) -> u16 {
    if dock_overlay_open(app) {
        return 0;
    }
    let Some(chat) = app.pending_chat.as_ref() else {
        return 0;
    };
    // Multi-line prompts preview line-broken (not collapsed like the
    // Queued steers): the pending window is short and the shape of the
    // message is part of what the user double-checks in it.
    let total = chat.preview_text().lines().count().max(1) as u16;
    area_rows_for(total, app.term_rows)
}

/// Header + up to [`QUEUED_PREVIEW_ROWS`] previews + optional remainder,
/// clamped so `DOCK_HEIGHT` + the area still fits the terminal — hidden
/// beats broken, the same rule `queued_area_rows` has always applied.
fn area_rows_for(total: u16, term_rows: u16) -> u16 {
    let shown = total.min(QUEUED_PREVIEW_ROWS as u16);
    let want = 1 + shown + u16::from(total > QUEUED_PREVIEW_ROWS as u16);
    if DOCK_HEIGHT + want > term_rows {
        return 0;
    }
    want
}

/// Message previews the `Queued` area draws before the remainder line.
const QUEUED_PREVIEW_ROWS: usize = 3;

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
    let prev = term.backend_mut().inline_size;
    if prev != Some(screen) {
        let old = term.get_frame().area();
        // A dock pinned to the bottom stays pinned: terminals keep the
        // cursor row anchored to the bottom when they grow (pulling
        // scrollback down) or shrink (pushing lines up), so the old y
        // would leave a gap under the footer and the `clear` in `resize`
        // would wipe the body rows that were pulled down.
        let pinned = prev.is_some_and(|p| old.y.saturating_add(old.height) == p.height);
        let top = if pinned {
            screen.height.saturating_sub(old.height)
        } else {
            old.y.min(screen.height.saturating_sub(old.height))
        };
        // `resize` subtracts (last known cursor y - old viewport top) from
        // the cursor it queries, so record the old top as the last known
        // cursor (offset 0) and put the real cursor at the new top.
        term.set_cursor_position((0, old.y))?;
        ratatui::backend::Backend::set_cursor_position(term.backend_mut(), (0, top))?;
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

/// Does a bracketed paste consist of exactly one path to an existing
/// PNG/JPEG/GIF/WebP file (what a terminal pastes on a file drop or a
/// clipboard-image paste)? Judged by magic bytes, not extension; only the
/// first bytes of the file are read.
fn pasted_image_path(text: &str, cwd: &std::path::Path) -> bool {
    let t = text.trim();
    if t.is_empty() || t.contains(['\n', '\r']) || t.len() > 4096 {
        return false;
    }
    let Some(path) = image_path(t, cwd) else { return false };
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let Ok(file) = opts.open(&path) else { return false };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    use std::io::Read as _;
    let mut head = Vec::new();
    if file.take(64).read_to_end(&mut head).is_err() {
        return false;
    }
    crate::util::image_detect::detect_media_type(&head).is_some()
}

/// Bracketed paste into the main editor: an image path becomes an
/// `[image#N]` chip, a long paste a `[paste#N · N lines]` chip, anything
/// else plain text. The chip expands to the pasted text on submit.
fn paste_into_input(app: &mut App, s: &str) {
    if pasted_image_path(s, &app.cwd) {
        app.input.paste_image(s);
    } else {
        app.input.paste(s);
    }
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
    if let Some(p) = &app.account_panel {
        p.draw(buf, area);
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
    // The Queued area: manual steers the model has not taken yet,
    // directly above the status strip (the chat / thinking / command
    // line) so a waiting message reads as belonging to the input
    // rather than to the scrollback. Above it, the Pending area holds
    // the prompt sent this turn until the first reply commits it —
    // the two stay separate (Pending above, Queued below, each with
    // its own label). Hidden with nothing waiting or while an overlay
    // owns the dock — see `queued_area_rows` / `pending_area_rows`.
    let pending_rows = pending_area_rows(app);
    let queued_rows = queued_area_rows(app);
    // Agents strip height (D-01/D-07/D-08, 05-03-PLAN.md rendering_decision).
    // When an overlay is open the overlay wins the top slack: the strip
    // collapses to its header line only, or hides entirely if there would
    // be under 5 slack rows left (keeps menus from ever shrinking).
    let now = std::time::Instant::now();
    let compact = if overlay_open { None } else { crate::agent::compact_progress::snapshot(now) };
    // How much of the dock's growth belongs to the strip: everything
    // `dock_extra` reports except the Queued/Pending areas' own rows
    // (they grow the dock for their blocks, not for the strip).
    let strip_extra = dock_extra(app, area).saturating_sub(queued_rows + pending_rows);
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
        let height = agents_strip::strip_height(&app.agents_view, app.term_rows, app.agents_strip_expanded) + strip_extra;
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
            .saturating_sub((strip_h.saturating_sub(strip_extra)) as usize + compact_h)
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
    // Paste/image chips are drawn as their `[paste#N · N lines]` labels;
    // the buffer (and what Enter submits) keeps the original text.
    let (shown_lines, shown_cursor) = app.input.display();
    let (lines, cursor) = if secret { (masked.as_slice(), (0, masked[0].len())) }
        else { (shown_lines.as_slice(), shown_cursor) };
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

    // Layout: [overlay/top-slack] + pending(pending_rows) +
    // queued(queued_rows) + status(1) + input(2 border+content) +
    // footer(2) + strip(strip_h). `Min(0)` absorbs the slack at the
    // top so the input box grows upward; when an overlay is open it
    // lands in that same top region. Pending sits above Queued, both
    // directly above the status strip — the chat / thinking / command
    // line — so waiting messages read as part of the input rather
    // than of the scrollback. The agents strip sits at the very
    // bottom, under the footer (Claude Code style), drawn from the row
    // budget the input box would otherwise grow into (ratatui 0.29 cannot
    // grow the fixed inline viewport per frame).
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(0),                      // palette / overlay / slack
            Constraint::Length(pending_rows),        // Pending (this turn's prompt)
            Constraint::Length(queued_rows),         // Queued (hidden when empty)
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
        super::compact_bar::draw(buf, chunks[0], p, now, app.compact_queue.len(), app.compact_queue.back().map(QueuedTurn::text));
    } else if let Some(p) = &dream {
        super::compact_bar::draw_dream(buf, chunks[0], p, now);
    }

    // ── Pending area (this turn's prompt, awaiting its first reply) ─
    // Zero-height (and skipped) without a pending chat or under an
    // overlay; `pending_area_rows` decided that. Sits above the Queued
    // area so the two never blur into one waiting blob: what THIS turn
    // is answering stays the topmost thing in the dock.
    if pending_rows > 0 {
        if let Some(chat) = app.pending_chat.as_ref() {
            draw_pending_area(buf, chunks[1], &chat.preview_text());
        }
    }

    // ── Queued area (waiting manual steers) ──────────────────────
    // Zero-height (and skipped) when nothing waits or an overlay is
    // open; `queued_area_rows` decided that, and the chunk follows.
    if queued_rows > 0 {
        let preview = app.steer_ledger.preview(QUEUED_PREVIEW_ROWS);
        draw_queued_area(buf, chunks[2], &preview);
    }

    // ── Status strip ─────────────────────────────────────────────
    // Priority: tool running (blue bar) > turn thinking > blank.
    draw_status_strip(buf, chunks[3], app);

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
        };
        agents_strip::draw_agents_strip(buf, chunks[7], &app.agents_view, &opts);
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
    input_para.render(chunks[4], buf);

    let width = |row: usize| chunks[row].width as usize;
    let cwd = crate::render::status_line::cwd_display(&app.cwd);
    // Cached: a redraw never touches the filesystem (see `refresh_git_branch`).
    let branch = app.git_branch.branch.as_str();
    Paragraph::new(location_footer(app, &cwd, branch, width(5))).render(chunks[5], buf);
    Paragraph::new(stats_footer(app, width(6))).render(chunks[6], buf);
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

/// Draw the `Queued` area: a header, up to [`QUEUED_PREVIEW_ROWS`]
/// waiting message previews, and a remainder line when more are
/// waiting. `draw_dock` gives it its own chunk directly above
/// [`draw_status_strip`] — the chat / thinking / command line — so a
/// message that has been sent but not yet taken reads as waiting on
/// the input, not as something that already reached the transcript.
/// Nothing is echoed into scrollback for these; the console sees a
/// message only when a turn actually takes it.
fn draw_queued_area(buf: &mut Buffer, area: Rect, preview: &crate::steer_ledger::QueuedPreview) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let mut lines: Vec<Line> = Vec::with_capacity(preview.shown.len() + 2);
    lines.push(Line::from(Span::styled(
        "Queued",
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    )));
    let text_width = (area.width as usize).saturating_sub(2);
    for text in &preview.shown {
        // One display line per message: collapse the line breaks of a
        // multi-line steer so the bounded area stays bounded.
        let merged: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        lines.push(Line::from(vec![
            Span::styled("  ", Style::default().fg(Color::DarkGray)),
            Span::raw(fit_width(&merged, text_width)),
        ]));
    }
    if preview.total > preview.shown.len() {
        lines.push(Line::from(Span::styled(
            format!("  +{} more", preview.total - preview.shown.len()),
            Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
        )));
    }
    buf.set_style(area, Style::default());
    for (i, line) in lines.into_iter().enumerate() {
        if i as u16 >= area.height {
            break;
        }
        buf.set_line(area.x, area.y + i as u16, &line, area.width);
    }
}

/// The dock's Pending area: the prompt this turn is answering, between
/// Enter and the first reply. Gray header `Pending · Esc to edit`,
/// then up to [`QUEUED_PREVIEW_ROWS`] preview lines and a `…(+N lines)`
/// remainder — a preview, not a display, so it is bounded and dim. The
/// form shown is the submitted editor's own rendering (chips keep
/// their `[paste#N · N lines]` labels) when it held chips, else the
/// prompt text; control and bidi characters are sanitized and every
/// line is cut to display width.
fn draw_pending_area(buf: &mut Buffer, area: Rect, preview_text: &str) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let text_width = (area.width as usize).saturating_sub(2);
    let shown: Vec<&str> = preview_text.lines().take(QUEUED_PREVIEW_ROWS).collect();
    let total_lines = preview_text.lines().count().max(1);
    let mut lines: Vec<Line> = Vec::with_capacity(shown.len() + 2);
    lines.push(Line::from(Span::styled(
        "Pending · Esc to edit",
        Style::default().fg(Color::DarkGray).add_modifier(Modifier::BOLD),
    )));
    for text in shown {
        // Gray: a preview of what was sent, not a reply.
        lines.push(Line::from(vec![
            Span::styled("  ", Style::default().fg(Color::DarkGray)),
            Span::styled(fit_width(text, text_width), Style::default().fg(Color::DarkGray)),
        ]));
    }
    if total_lines > QUEUED_PREVIEW_ROWS {
        lines.push(Line::from(Span::styled(
            format!("  …(+{} lines)", total_lines - QUEUED_PREVIEW_ROWS),
            Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
        )));
    }
    buf.set_style(area, Style::default());
    for (i, line) in lines.into_iter().enumerate() {
        if i as u16 >= area.height {
            break;
        }
        buf.set_line(area.x, area.y + i as u16, &line, area.width);
    }
}

/// Draw the 1-row activity strip between palette and input box.
/// - tool running → blue `$ cmd  Elapsed X.Xs` (matches PI's blue bar
///   in img/PI_work_status.jpg)
/// - thinking → `✻ thinking · NNs · <ticker>` — a single-line scroll
///   of the recent thinking stream, gone the moment thinking ends
/// - waiting on the model's first token → `⣷ thinking (X.Xs)` dim
/// - idle → blank row
///
/// The `Queued` area is drawn above this strip by `draw_dock`.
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
    if app.chat_withdrawn || (!app.recovered_chats.is_empty() && app.pending_chat.is_none()) {
        let text = if !app.recovered_chats.is_empty() {
            "Unsent prompt saved · Alt+R in empty editor"
        } else {
            "Withdrawing prompt…"
        };
        buf.set_line(area.x, area.y, &Line::styled(text, Style::default().fg(Color::Yellow)), area.width);
        return;
    }
    // Reports held back while the user types: dock only, not scrollback.
    if let Some(hint) = reports_waiting_hint(app.reports_waiting) {
        buf.set_line(area.x, area.y, &Line::styled(hint, Style::default().fg(Color::Yellow)), area.width);
        return;
    }
    if let Some(started) = app.turn_started_at {
        // Thinking is live: `✻ thinking · NNs` plus the scrolling
        // ticker of the recent stream, recomputed every frame — the
        // strip's 120ms redraw IS the animation (same layer, in
        // place). The ticker lives only on this row; scrollback keeps
        // no trace of thinking.
        //
        // Thinking text wins; when there is none (waiting for the first
        // token, or a thinking block with no text yet) a rotating usage
        // tip fills the row instead. Tips run on the turn clock.
        let turn_elapsed = started.elapsed();
        let tip_style = Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::ITALIC);
        if app.thinking_active {
            let thinking_elapsed = app
                .thinking_started_at
                .map(|t| t.elapsed().as_secs())
                .unwrap_or_else(|| started.elapsed().as_secs());
            let left = format!("✻ thinking · {thinking_elapsed}s");
            let mut spans = vec![Span::styled(
                left.clone(),
                Style::default()
                    .fg(Color::Indexed(108))
                    .add_modifier(Modifier::ITALIC),
            )];
            // No thinking text yet: a tip fills the row. Otherwise (or
            // with tips off / too narrow) the ticker exactly as before.
            let tip = if app.thinking_buf.trim().is_empty() {
                tip_segment(app, turn_elapsed, area.width as usize, &left)
            } else {
                None
            };
            if let Some(seg) = tip {
                spans.push(Span::styled(seg, tip_style));
            } else if area.width >= THINKING_TICKER_MIN_WIDTH {
                // Narrow strip (< THINKING_TICKER_MIN_WIDTH): label + clock only.
                if let Some(t0) = app.thinking_started_at {
                    let window =
                        thinking_ticker_text(&app.thinking_buf, thinking_ticker_offset(t0));
                    spans.push(Span::styled(
                        format!(" · {window}"),
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    ));
                }
            }
            buf.set_line(area.x, area.y, &Line::from(spans), area.width);
            return;
        }
        // Waiting on the model's first token.
        let elapsed = turn_elapsed.as_secs_f64();
        // A pending chat announces itself in the dock's Pending area
        // above (`Pending · Esc to edit`); repeating it here doubled
        // the message and let the two copies drift out of sync.
        let left = format!("{} thinking ({elapsed:.1}s)", BRAILLE[frame]);
        let mut spans = vec![Span::styled(
            left.clone(),
            Style::default()
                .fg(Color::Indexed(108))
                .add_modifier(Modifier::ITALIC),
        )];
        if let Some(seg) = tip_segment(app, turn_elapsed, area.width as usize, &left) {
            spans.push(Span::styled(seg, tip_style));
        }
        buf.set_line(area.x, area.y, &Line::from(spans), area.width);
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
    let start = if vis.len() <= max_rows || sel < max_rows / 2 {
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
    let start = if vis.len() <= max_rows || sel < max_rows / 2 {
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
mod tests;
