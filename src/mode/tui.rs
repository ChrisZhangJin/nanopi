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

use crate::mode::theme::SECTION;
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
use crate::session;
use crate::settings;
use crate::tool::ToolRegistry;

mod actions;
mod cards;
mod commands;
mod dock_layout;
mod draw;
mod effort_background;
mod event_loop;
mod follow_up;
mod goal;
mod image;
mod jobs_indicator;
mod keymap;
mod model_picker;
mod panels;
mod panes;
mod profile_cmd;
mod prompts;
mod quit;
mod reattach;
mod reload;
mod routing;
mod scrollback;
mod status_lines;
mod submit;
mod terminal;
mod tool_list;
mod trace_view;
mod turn_policy;
use self::{
    actions::*, cards::*, commands::*, dock_layout::*, draw::*, effort_background::*,
    event_loop::*, follow_up::*, goal::*, image::*, keymap::*, model_picker::*, panels::*,
    panes::*, profile_cmd::*, prompts::*, quit::*, reload::*, routing::*, scrollback::*,
    status_lines::*, submit::*, terminal::*, trace_view::*,
};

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
    /// also `model-response`, `outcomes`, `difficulty`, `backfill-outcomes`.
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
    /// `/jobs [<id> | cancel <id|all> | clean]`: background jobs of this
    /// session (design §5).
    Jobs,
    /// `/watch [list] | pause|resume <name|all> | run <name>`: the
    /// `[[watch]]` sidecar (docs/design/watch-sidecar.md §8.2).
    Watch,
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
    /// `/personality [efficient|cautious|off]`: the session work
    /// personality (todo-0.19.1 #7), shown or set. Prompt-level
    /// strategy only: never changes routing `WorkPreference`, tool
    /// permissions or confirmations. Persisted per session.
    Personality,
    // Not here: /thinking. PI exposes thinking-budget control as a
    // keybinding (Shift+Tab cycle), not a slash command — see
    // packages/coding-agent/src/core/keybindings.ts:73-76.
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsRow {
    Thinking,
    HideThinking,
    ShowTips,
    TipsLang,
    AutoCompact,
    DefaultTrust,
    OnQuitWithWork,
    Keybindings,
}

/// `tips_lang` as shown in /settings: "en" / "zh", anything else "auto".
fn tips_lang_label(sf: &crate::settings_toml::SettingsFile) -> &'static str {
    match sf
        .tips_lang
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("en") => "en",
        Some("zh") => "zh",
        _ => "auto",
    }
}

fn settings_row_label(sf: &crate::settings_toml::SettingsFile, row: SettingsRow) -> String {
    match row {
        SettingsRow::Thinking => format!(
            "Effort (thinking)       {}",
            sf.thinking_level
                .map(|l| l.to_string())
                .unwrap_or_else(|| "auto".into())
        ),
        SettingsRow::HideThinking => format!(
            "Hide thinking output    {}",
            if sf.hide_thinking.unwrap_or(false) {
                "on"
            } else {
                "off"
            }
        ),
        SettingsRow::ShowTips => format!(
            "Show tips               {}",
            if sf.show_tips.unwrap_or(true) {
                "on"
            } else {
                "off"
            }
        ),
        SettingsRow::TipsLang => format!("Tips language           {}", tips_lang_label(sf)),
        SettingsRow::AutoCompact => format!(
            "Auto-compact            {}",
            if sf.auto_compact.unwrap_or(true) {
                "on"
            } else {
                "off"
            }
        ),
        SettingsRow::DefaultTrust => format!(
            "Default project trust   {}",
            match sf
                .default_project_trust
                .unwrap_or(crate::settings_toml::TrustLevelSer::Ask)
            {
                crate::settings_toml::TrustLevelSer::Ask => "ask",
                crate::settings_toml::TrustLevelSer::Trusted => "trusted",
                crate::settings_toml::TrustLevelSer::Distrusted => "distrusted",
            }
        ),
        SettingsRow::OnQuitWithWork => format!(
            "On quit with work       {}",
            match quit_policy(sf) {
                QuitPolicy::Ask => "ask",
                QuitPolicy::Keep => "keep",
                QuitPolicy::Stop => "stop",
            }
        ),
        SettingsRow::Keybindings => "Keybindings             >".into(),
    }
}

fn build_settings_menu(sf: &crate::settings_toml::SettingsFile) -> MenuState<SettingsRow> {
    let rows = [
        SettingsRow::Thinking,
        SettingsRow::HideThinking,
        SettingsRow::ShowTips,
        SettingsRow::TipsLang,
        SettingsRow::AutoCompact,
        SettingsRow::DefaultTrust,
        SettingsRow::OnQuitWithWork,
        SettingsRow::Keybindings,
    ];
    MenuState::new(
        rows.iter()
            .map(|r| MenuItem::new(settings_row_label(sf, *r), "Enter/Space to change", *r))
            .collect(),
    )
}

fn build_keybindings_menu(bindings: &crate::keys::KeyBindings) -> MenuState<crate::keys::ActionId> {
    let items: Vec<_> = crate::keys::ActionId::all()
        .iter()
        .map(|a| {
            let spec = bindings
                .get(*a)
                .map(|s| s.to_string())
                .unwrap_or_else(|| "(unbound)".into());
            MenuItem::new(
                format!("{:<32} {}", a.label(), spec),
                "Enter to rebind, Esc to cancel",
                *a,
            )
        })
        .collect();
    MenuState::new(items)
}

fn cycle_settings_row(app: &mut App, row: SettingsRow) {
    use crate::agent::thinking::ThinkingLevel as L;
    use crate::settings_toml::TrustLevelSer as T;
    match row {
        SettingsRow::Thinking => {
            let next = match app.settings_file.thinking_level {
                None => Some(L::Minimal),
                Some(L::Minimal) => Some(L::Low),
                Some(L::Low) => Some(L::Medium),
                Some(L::Medium) => Some(L::High),
                Some(L::High) => Some(L::Xhigh),
                Some(L::Xhigh) => Some(L::Max),
                Some(L::Max) => None,
            };
            app.settings_file.thinking_level = next;
        }
        SettingsRow::HideThinking => {
            let c = app.settings_file.hide_thinking.unwrap_or(false);
            app.settings_file.hide_thinking = Some(!c);
        }
        SettingsRow::ShowTips => {
            let c = app.settings_file.show_tips.unwrap_or(true);
            app.settings_file.show_tips = Some(!c);
        }
        SettingsRow::TipsLang => {
            // auto → en → zh → auto; "auto" is written explicitly so the
            // file documents the choice.
            let next = match tips_lang_label(&app.settings_file) {
                "auto" => "en",
                "en" => "zh",
                _ => "auto",
            };
            app.settings_file.tips_lang = Some(next.into());
            refresh_tips_lang(app);
        }
        SettingsRow::AutoCompact => {
            let c = app.settings_file.auto_compact.unwrap_or(true);
            app.settings_file.auto_compact = Some(!c);
            let cfg_on = crate::config::load_config(&app.cwd).map_or(true, |c| c.auto_compact());
            crate::agent::compact::set_auto_compact(cfg_on && !c);
        }
        SettingsRow::DefaultTrust => {
            let c = app.settings_file.default_project_trust.unwrap_or(T::Ask);
            app.settings_file.default_project_trust = Some(match c {
                T::Ask => T::Trusted,
                T::Trusted => T::Distrusted,
                T::Distrusted => T::Ask,
            });
        }
        SettingsRow::OnQuitWithWork => {
            // ask → keep → stop → ask. Off unix "keep" behaves as ask
            // (nothing can be detached; see `quit::request_quit`).
            let next = match quit_policy(&app.settings_file) {
                QuitPolicy::Ask => "keep",
                QuitPolicy::Keep => "stop",
                QuitPolicy::Stop => "ask",
            };
            app.settings_file.on_quit_with_work = Some(next.into());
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
    app.tips_start =
        crate::mode::tips::first_index(raw, crate::mode::tips::TIPS.len(), app.tips_prev_first);
    app.tips_prev_first = Some(app.tips_start);
}

/// Right-hand tip segment for the thinking strip, or None (§3.1).
/// `left` is the text the strip branch actually draws before it.
fn tip_segment(
    app: &App,
    elapsed: std::time::Duration,
    width: usize,
    left: &str,
) -> Option<String> {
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
            "Statistics: tools [--all] [filter] (tool call durations per command class, this repo or all) | model-response [filter] (response times per model, all sessions) | outcomes [filter] (smoothed dispatch success per model × difficulty) | difficulty [history | set | apply | dismiss | rollback] (task difficulty points and calibration) | backfill-outcomes [dir] (import agent archives)",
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
            "Agents: pick one to watch live (Enter) | <id> | list | close-panel | continue <id|name> [message] | stop <id|name|all> | clean [--older <days> | --keep <n>]",
            SlashCmd::Agents,
        ),
        MenuItem::new(
            "/jobs",
            "Background jobs: list | <id> (output tail) | cancel <id|all> | clean",
            SlashCmd::Jobs,
        ),
        MenuItem::new(
            "/watch",
            "[[watch]] pollers: list (state, last poll, notices, pending) | pause <name|all> | resume <name|all> | run <name>",
            SlashCmd::Watch,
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
            "List callable tools by group: /tools [name] (details of one tool)",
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
            "/personality",
            "Work personality: /personality efficient | cautious | off (bare: show current)",
            SlashCmd::Personality,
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
        Style::default().fg(SECTION).add_modifier(Modifier::BOLD),
    )])];
    for (plugin, events) in subs {
        lines.push(Line::from(vec![
            Span::styled(format!("  {plugin:<20} "), Style::default().fg(Color::Cyan)),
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
        Style::default().fg(SECTION).add_modifier(Modifier::BOLD),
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

/// Longest wait for the compaction before a quit or a profile switch.
/// Esc ends it sooner; past it the full history is kept.
const LEAVE_COMPACT_LIMIT: std::time::Duration = std::time::Duration::from_secs(90);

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
        return OrchestratorDecision {
            on: wanted,
            note: None,
        };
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
    OrchestratorDecision {
        on: false,
        note: None,
    }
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
    registry.make_jobs_interactive();
    Ok(registry)
}

/// The registry for a mid-session rebuild. The one thing the
/// rebuild sites call, so that none of them can forget MCP.
fn rebuild_registry(app: &App) -> ToolRegistry {
    tui_registry(&app.tools_allow, Some(&app.mcp)).unwrap_or_else(|_| {
        let mut r = crate::tool::ToolRegistry::standard_with_control();
        r.make_jobs_interactive();
        r
    })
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
    // Startup trust decision: project-level hooks load only when true,
    // and `/reload` keeps using it.
    project_trusted: bool,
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
    // Watches this session runs (already filtered for trust and the
    // `--no-watch` / `--no-hooks` switches).
    watch_configs: Vec<crate::config::WatchConfig>,
) -> Result<i32> {
    let permission = PermissionGate::from_cli(no_hooks, approve);

    let crate::session_startup::OpenedStartup {
        path: session_path,
        header,
        resumed,
    } = crate::session_startup::open_startup_session(
        &cwd,
        model,
        base_url,
        crate::session_startup::StartupTarget::Flags {
            continue_session,
            session_id: session_id.clone(),
            fork_id: fork_id.clone(),
            exact_session_id: exact_session_id.clone(),
        },
        // Runs before the terminal enters raw mode, so a debug line
        // from it lands on a normal stderr. Never fails startup.
        crate::session_startup::PruneMode::SpawnBlocking,
    )
    .await?;
    // todo 0.19.1 #3: backfill historical goal tags (trusted outcome tags
    // and archived plan goal tags) so `/account` offers them after an
    // upgrade without any user action. Detached thread, idempotent, never
    // overwrites newer rows, never blocks or fails startup.
    if let Some(home) = crate::paths::nanopi_home() {
        crate::stats::outcome_archive::backfill_goal_tags_in_background(&home, &cwd);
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
        crate::account::vision_override(crate::paths::nanopi_home().as_deref(), &account_id, model),
    );
    let provider =
        crate::provider::latency::wrap(provider, crate::paths::nanopi_home(), &account_id, model);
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
    crate::agent::compact::set_resume_min_tokens(cfg_for_build.resume_min_tokens());
    // See the matching comment in `mode/print.rs`: a settings error is
    // always a user-config mistake, and the old `HooksConfig::default()`
    // fallback silently disarmed every hook in the file.
    let (hooks, ignored_hooks) = settings::load_settings_report(&cwd, project_trusted)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if ignored_hooks > 0 {
        eprintln!(
            "nanopi: {}",
            settings::ignored_project_message(ignored_hooks)
        );
    }

    use crate::agent::build::{print_skill_diagnostics, AgentBuildInputs};
    let skill_load_for_rebuilds = skill_load.clone();
    let prompt_overrides_for_rebuilds = prompt_overrides.clone();
    let settings_file = crate::settings_toml::load();
    let agent: Agent = if resumed {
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
        // todo-0.19.1 #7: a resumed session restores the personality its
        // entries recorded. `hydrate_resumed` composed the base WITHOUT
        // it (the Agent starts unset), so append the strategy section to
        // whatever base the resume path ended with — through
        // `set_system_base`, never a direct `context.system` write.
        if a.system_base.is_some() {
            let base = a.system_base.clone().expect("checked above");
            a.set_system_base(append_personality_to_base(&base, a.personality));
        }
        a
    };

    let agent_slot: Arc<Mutex<Option<Agent>>> = Arc::new(Mutex::new(Some(agent)));

    // todo-0.19.1 #7: pin the session personality into the dispatch
    // launch spec, AFTER the agent (and its restored value) exists.
    // Agents dispatched from here carry this mode in their brief;
    // `/personality` updates it through `update_launch_spec`.
    {
        let g = agent_slot.lock().await;
        if let Some(p) = g.as_ref().and_then(|a| a.personality) {
            crate::tool::agent::update_launch_spec(|spec| spec.personality = Some(p));
        }
    }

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
    println!();
    let logo_printed = *inline_image::init_support() == Support::Iterm2 && print_startup_logo();
    print_startup_banner(model, &header.id, &loaded_skills, logo_printed);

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
        crate::paths::history_path(&cwd)
            .unwrap_or_else(|| session_path.with_extension("history.txt")),
    );
    // v0.9.3: apply settings.toml (keybindings, hide_thinking, etc.).
    app.bindings = crate::settings_toml::bindings_from(&settings_file);
    app.settings_file = settings_file;
    refresh_tips_lang(&mut app);
    // v0.9.3: remember vendor pick for footer + future rebuilds. The
    // `config.provider` override has to be stashed on App too — every
    // later pick_vendor() (model swap, /new, /fork) reads it from there,
    // and it used to sit at None forever, silently ignoring the field.
    app.cfg_provider = cfg_provider.clone();
    app.project_trusted = project_trusted;
    app.account_id = account_id;
    app.max_replay_entries = cfg_for_build
        .max_replay_entries
        .unwrap_or(DEFAULT_MAX_REPLAY_ENTRIES);
    app.inline_think_tags = inline_think_tags;
    app.idle_compact_after = cfg_for_build.experimental.idle_compact_after();
    // ISSUE #5: opening a session is activity; only quiet time from here
    // on counts toward idle compaction.
    app.last_activity = std::time::Instant::now();
    app.mcp = mcp;
    // After the app exists and before the loop: the sidecar polls from
    // here on and every exit below goes through `shutdown_watch`.
    app.start_watch(&watch_configs, &cwd);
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
    if resumed {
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
                    Style::default().fg(SECTION).add_modifier(Modifier::BOLD),
                )]),
            )?;
            insert_line(&mut terminal, Line::from(""))?;
            replay_history(&mut terminal, &mut app, &entries, &header.model)?;
            show_quit_resume_hint(&mut terminal, &entries)?;
            reattach::reattach_on_resume(&mut terminal, &mut app, &entries)?;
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
            open_profile_setup(
                &mut terminal,
                &mut app,
                &home,
                crate::profile::current(),
                false,
            )?;
        }
    }
    let mut result = run_app(
        &mut terminal,
        &mut app,
        agent_slot.clone(),
        &mut exit_signals,
        &mut discovery_refresh,
    )
    .await;
    // SIGHUP means the terminal is gone, so the next draw usually fails
    // before the signal arm gets a turn and `run_app` returns that error.
    // The signal is the real reason; report it rather than a draw error.
    if result.is_err() {
        if let Some(code) = exit_signals.try_recv() {
            result = Ok(code);
        }
    }
    // Every way out of `run_app` — /quit (stop or keep), a signal, a
    // base move, a hand-off to the background, an error — lands here.
    // The watch sidecar dies first and unconditionally: its commands run
    // in their own process groups and `process::exit` below drops
    // nothing (design §12.1). Not `live_work`, never kept.
    app.shutdown_watch();
    // Leave the panel's alternate screen (a signal can end the loop with
    // it open) and write what it held back to the real scrollback.
    app.model_probe = None;
    let _ = close_agent_panel(&mut terminal, &mut app);
    if let Some(t) = app.reattach_cancel.take() {
        t.cancel();
    }
    // A signal exit never went through `/quit`: SIGHUP keeps the live
    // agents (detached before `kill_all`), SIGTERM stops them.
    if let Ok(code) = &result {
        quit::quit_on_signal(&mut app, &agent_slot, *code);
    }
    // TUI quit: stop every live agent child before anything else.
    crate::agent_registry::kill_all_global();
    quit::stop_compact_task(&mut app).await;
    // A confirmed quit compacts a large conversation while its prompt
    // cache is warm. After the agents are stopped, before the terminal is
    // restored: it shows progress and reads the skip key.
    if matches!(result, Ok(0)) {
        let signal = quit::compact_on_quit(
            &mut terminal,
            &mut app,
            &agent_slot,
            EventStream::new(),
            exit_signals.recv(),
            LEAVE_COMPACT_LIMIT,
        )
        .await;
        if let Some(code) = signal {
            result = Ok(code);
        }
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
fn print_startup_logo() -> bool {
    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let Some((width, height)) = inline_image::image_box(
        cols.min(40),
        rows,
        0,
        inline_image::dimensions(inline_image::LOGO_PNG),
    ) else {
        return false;
    };
    let Ok(sequence) = inline_image::encode(inline_image::LOGO_PNG, width, height) else {
        return false;
    };
    let mut out = io::stdout();
    let _ = write!(
        out,
        "{}\x1b7\x1b[{height}A\x1b[3G{sequence}\x1b8",
        "\n".repeat(usize::from(height))
    );
    let _ = out.flush();
    true
}

fn print_startup_banner(
    model: &str,
    session_id: &str,
    skills: &[crate::resources::Skill],
    logo_printed: bool,
) {
    let width = crossterm::terminal::size()
        .map(|s| usize::from(s.0))
        .unwrap_or(80);
    print!(
        "{}",
        render_startup_banner(model, session_id, skills, logo_printed, width)
    );
}

fn render_startup_banner(
    model: &str,
    session_id: &str,
    skills: &[crate::resources::Skill],
    logo_printed: bool,
    width: usize,
) -> String {
    use crate::mode::agents_strip::{display_width, sanitize, truncate_to_width};
    let width = width.max(1);
    let clip = |s: &str, n: usize| truncate_to_width(&sanitize(s), n);
    let mut out = String::new();
    let mark = if logo_printed {
        ""
    } else {
        "\x1b[36m◆\x1b[0m\x1b[33m▪\x1b[0m "
    };
    let mark_width = if logo_printed { 0 } else { 3 };
    let title = clip("nanopi", width.saturating_sub(mark_width));
    out.push_str(&format!("{mark}\x1b[1;96m{title}\x1b[0m\n"));
    let version = format!("v{} ({})", env!("CARGO_PKG_VERSION"), crate::build_id());
    out.push_str(&format!("\x1b[2m{}\x1b[0m\n", clip(&version, width)));
    for (label, value) in [
        ("Model", model),
        ("Session", &session_id.chars().take(8).collect::<String>()),
    ] {
        let prefix = format!("{label:<7} ");
        if width > display_width(&prefix) {
            out.push_str(&format!(
                "\x1b[36m{prefix}\x1b[0m\x1b[97m{}\x1b[0m\n",
                clip(value, width - display_width(&prefix))
            ));
        } else {
            out.push_str(&format!("{}\n", clip(label, width)));
        }
    }
    if !skills.is_empty() {
        out.push_str(&format!(
            "\x1b[36m{}\x1b[0m\n",
            clip(&format!("Skills ({})", skills.len()), width)
        ));
        let mut groups = std::collections::BTreeMap::<&str, Vec<&str>>::new();
        for skill in skills {
            groups
                .entry(skill.source.label())
                .or_default()
                .push(&skill.name);
        }
        for (source, names) in groups {
            for name in names {
                let prefix = format!("  {source}: ");
                let prefix = clip(&prefix, width.saturating_sub(1));
                let remaining = width.saturating_sub(display_width(&prefix));
                out.push_str(&format!(
                    "\x1b[36m{prefix}\x1b[0m{}\n",
                    clip(name, remaining)
                ));
            }
        }
    }
    let mut used = 0;
    for (key, description) in [
        ("Ctrl-C", "interrupt"),
        ("Ctrl-D", "exit"),
        ("/", "commands"),
        ("/skills", "to relist"),
        ("Enter", "submit"),
    ] {
        let item = format!("{key} {description}");
        let item = clip(&item, width);
        let item_width = display_width(&item);
        if used > 0 && used + 3 + item_width > width {
            out.push('\n');
            used = 0;
        }
        if used > 0 {
            out.push_str(" · ");
            used += 3;
        }
        let key = clip(key, item_width);
        let rest = item.strip_prefix(&key).unwrap_or("");
        out.push_str(&format!("\x1b[33m{key}\x1b[0m{rest}"));
        used += item_width;
    }
    out.push_str("\x1b[0m\n\n");
    out
}

#[cfg(test)]
mod startup_banner_tests {
    use super::*;
    use crate::resources::{Skill, SkillSource};

    fn plain(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                for next in chars.by_ref() {
                    if next == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn startup_banner_examples_and_widths() {
        let skill = Skill {
            name: "workbench".into(),
            description: String::new(),
            file_path: Default::default(),
            base_dir: Default::default(),
            source: SkillSource::Cli,
            disable_model_invocation: false,
            when_files: vec![],
        };
        for width in [40, 100] {
            let rendered = render_startup_banner(
                "anthropic/claude-opus-5-6",
                "01a2a898-1234",
                std::slice::from_ref(&skill),
                false,
                width,
            );
            let text = plain(&rendered);
            println!("{width} columns:\n{text}");
            assert_eq!(text.matches("workbench").count(), 1);
            assert!(text.contains("cli: workbench"));
            assert!(text.contains("01a2a898"));
            assert!(text
                .lines()
                .all(|line| crate::mode::agents_strip::display_width(line) <= width));
            assert!(rendered.contains("\x1b[0m"));
        }
        let long = render_startup_banner(&"模型".repeat(100), "会话编号长", &[], true, 40);
        let text = plain(&long);
        println!("40 columns, Unicode/no skills:\n{text}");
        assert!(!text.contains("Skills"));
        assert!(!text.contains('◆'));
        assert!(text
            .lines()
            .all(|line| crate::mode::agents_strip::display_width(line) <= 40));
    }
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
    /// The rubric version the orchestrator's prompt was built with.
    prompt_rubric: u32,
    /// `/account` changed a vision override: rebuild the session provider
    /// together with that refresh.
    account_vision_stale: bool,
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
    /// Who owns the keyboard while the panel is open (design §4.3);
    /// `Console` whenever it is closed.
    agent_focus: crate::mode::agent_panel::Focus,
    /// The focus-switch hint was already shown once this run (§4.4).
    agent_focus_hint_shown: bool,
    /// When the panel's transient `status_note` (hint) should disappear.
    panel_note_until: Option<std::time::Instant>,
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
    /// "Quit with work still running?" overlay (`quit.rs`; owns every key).
    quit_confirm: Option<QuitConfirm>,
    base_confirm: Option<crate::base::Move>,
    /// A streaming-time `/jobs cancel` waiting for y/N (design §5.6).
    jobs_confirm: Option<JobsCancelTarget>,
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
    /// Watch sidecar (design: docs/design/watch-sidecar.md): the handle,
    /// its event channel, the undelivered notices (one per watch) and
    /// whether the current turn was started by one (unattended, like a
    /// `/loop` iteration). NOT part of `live_work`: it never survives quit,
    /// see `App::shutdown_watch`.
    watch: Option<crate::watch::WatchSet>,
    watch_rx: Option<tokio::sync::mpsc::UnboundedReceiver<crate::watch::WatchEvent>>,
    watch_notices: crate::watch::PendingNotices,
    watch_turn: bool,
    /// `◉ watch …` badge text and its warning flag, recomputed on the
    /// tick; `None` while every watch runs quietly (design §8.2).
    watch_badge: Option<(String, bool)>,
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
    /// Which replies share a `◆ model · time` header.
    reply_group: ReplyGroup,
    /// Manual steering messages typed while a turn runs that the model
    /// has not taken yet: the dock's `Queued` area, retrievable with ↑
    /// on the first editor line. Shared with the running turn by
    /// `Arc` (the channel marker carries a clone), so the turn's take
    /// at a model-call boundary and the user's retrieve can each
    /// succeed at most once for the same message.
    steer_ledger: std::sync::Arc<crate::steer_ledger::SteerLedger>,
    /// The prompt the CURRENT streaming request was started with — the
    /// half of a force-insert (todo-0.19.1 §5) that merges with the
    /// oldest Queued prompt. Set when a turn starts, cleared when it
    /// ends; read only while `status == Streaming`.
    turn_prompt: Option<String>,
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
    /// `/quit` already kept or stopped the live work and wrote its
    /// `quit_state`; the exit teardown must not do it again.
    quit_recorded: bool,
    /// Cancels the report polls of agents re-attached on resume (Q2c);
    /// fired on session switch and at exit.
    reattach_cancel: Option<CancellationToken>,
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
    /// Cached session work personality (`/personality`, todo-0.19.1
    /// #7), for the footer and the command's show output. Synced by
    /// `refresh_status` (or immediately after `/personality`). `None`
    /// = unset: the footer shows nothing and behavior is unchanged.
    personality: Option<crate::personality::Personality>,
    /// Partial assistant text still being streamed on the "current
    /// line". Flushed to scrollback via insert_before on newline / turn
    /// end.
    stream_buf: String,
    /// The think and tools panes of the running turn (`panes.rs`).
    panes: Panes,
    /// Every tool call and thought of the session, for the Trace panel.
    trace: Trace,
    /// `Some` while the Trace panel holds the right column; the split
    /// screen itself is `agent_panel`, with no agent view.
    trace_view: Option<TraceView>,
    /// While true the status strip shows `✻ thinking · NNs`. Set by the
    /// first `ThinkingDelta` of a run; cleared by the first real content
    /// event (text/tool/error/skill), by Esc, and at turn end.
    thinking_active: bool,
    /// When the current thinking run started: the `· NNs` clock on
    /// the status strip. `None` unless `thinking_active`.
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
    /// show the thinking strip in the dock — `✻ thinking · NNs` while
    /// thinking, `⣷ thinking (X.Xs)` while waiting on the model. `None` = idle.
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
    /// Trust decision made at startup (`-a` / `-N` / `~/.nanopi/trust/`),
    /// reused by `/reload` so project hooks stay gated the same way.
    project_trusted: bool,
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
    tools_cache: Vec<(crate::agent::context::ToolSpec, crate::tool::ToolSource)>,
    last_reply: Option<String>,
    session_path: Option<PathBuf>,
    main_usage_cache: Vec<crate::event::EndpointUsage>,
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
    /// ISSUE #5 experiment: `[experimental] idle_compact_after_secs`.
    /// `None` (the default) disables idle compaction entirely.
    idle_compact_after: Option<std::time::Duration>,
    /// Last user/turn activity. Local, in-process metadata only: it is
    /// never written into any message sent to a provider.
    last_activity: std::time::Instant,
    /// Yield token of the idle pass running in `compact_task`, if that
    /// task is one. A user submit cancels it (user input wins).
    idle_compact: Option<CancellationToken>,
    /// A confirmed `/quit` (not a signal, base move or background hand-off)
    /// asked for the exit, so [`compact_on_quit`] may run.
    quit_compact: bool,
    /// The profile switch waiting for the outgoing model's compaction in
    /// `compact_task`.
    pending_switch: Option<PendingSwitch>,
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
    /// `⚙ N jobs` badge state (design §5.5); refreshed on the tick.
    jobs_indicator: jobs_indicator::JobsIndicator,
    /// Ctrl+G toggle (UI-02). When true, `draw_dock` shows each agent's
    /// latest activity in the in-dock rows instead of its description,
    /// and the toggle also prints the full detail block into scrollback
    /// (ratatui 0.29's inline viewport can't grow per-frame, so the
    /// "~40% of screen" expanded view from D-04 lives in scrollback
    /// instead — see 05-03-PLAN.md rendering_decision).
    agents_strip_expanded: bool,
    /// Real terminal row count (NOT the fixed `DOCK_HEIGHT` inline
    /// viewport), used for responsive detail and dock sizing.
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
        self.footer_api_kind =
            crate::provider::effective_kind(self.api_kind, Some(vendor.as_ref()), base_url);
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
        let watchdog_cfg = crate::config::load_config(&cwd)
            .unwrap_or_default()
            .watchdog_config();
        Self {
            input: TextBuffer::with_history(history_path),
            palette: None,
            palette_arg_prefix: None,
            palette_arg_cache: None,
            model_picker: None,
            model_probe: None,
            account_routing_stale: false,
            prompt_rubric: crate::agent::difficulty::active_rubric().version,
            account_vision_stale: false,
            status: Status::Idle,
            session_id,
            model,
            should_exit: false,
            quit_recorded: false,
            reattach_cancel: None,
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
            panes: Panes::default(),
            trace: Trace::default(),
            trace_view: None,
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
            personality: None,
            turn_was_cancelled: false,
            resume_picker: None,
            agents_picker: None,
            agent_panel_id: None,
            agent_focus: crate::mode::agent_panel::Focus::Console,
            agent_focus_hint_shown: false,
            panel_note_until: None,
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
            quit_confirm: None,
            base_confirm: None,
            jobs_confirm: None,
            base_move: None,
            goal: None,
            goal_done: None,
            goal_gen: 0,
            goal_eval: None,
            goal_prep: None,
            goal_kickoff: None,
            loop_state: None,
            loop_turn: false,
            watch: None,
            watch_rx: None,
            watch_notices: Default::default(),
            watch_turn: false,
            watch_badge: None,
            user_typed_turn: false,
            pending_chat: None,
            pending_chat_shown: None,
            reply_group: Default::default(),
            recovered_chats: Default::default(),
            chat_withdrawn: false,
            steer_ledger: Default::default(),
            turn_prompt: None,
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
            project_trusted: false,
            no_context_files,
            prompt_overrides,
            extensions,
            tools_allow,
            last_skill_block: None,
            skills_cache: Vec::new(),
            tools_cache: Vec::new(),
            last_reply: None,
            session_path: None,
            main_usage_cache: Vec::new(),
            commands_cache: Vec::new(),
            subscriptions_cache: Vec::new(),
            plugin_grants_cache: Vec::new(),
            command_task: None,
            dream_task: None,
            compact_task: None,
            compact_queue: Default::default(),
            idle_compact_after: None,
            last_activity: std::time::Instant::now(),
            idle_compact: None,
            quit_compact: false,
            pending_switch: None,
            compact_shown: false,
            collapsed_reports: Default::default(),
            dock_h: DOCK_HEIGHT,
            agents_view: AgentsView::new(),
            jobs_indicator: Default::default(),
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
        raw.lines()
            .map(agents_strip::sanitize)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Debug, PartialEq, Eq)]
enum QueuedTurn {
    Other(String),
    /// Text the user did not type.
    Notice(String),
    Chat {
        text: String,
        draft: String,
        /// When the user sent it (ISO-8601 UTC), not when it starts.
        sent_at: String,
    },
}

impl QueuedTurn {
    fn text(&self) -> &str {
        match self {
            Self::Other(text) | Self::Notice(text) | Self::Chat { text, .. } => text,
        }
    }

    fn into_action(self) -> KeyAction {
        match self {
            Self::Other(text) => KeyAction::StartTurn(text),
            Self::Notice(text) => KeyAction::NoticeTurn(text),
            Self::Chat {
                text,
                draft,
                sent_at,
            } => KeyAction::ChatTurn {
                text,
                draft,
                sent_at,
            },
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
        let named: Vec<String> = list
            .iter()
            .filter_map(|t| {
                t.get("name")
                    .or_else(|| t.get("description"))
                    .and_then(|v| v.as_str())
                    .map(|s| agents_strip::sanitize(s))
            })
            .collect();
        match (named.len(), list.len()) {
            (n, total) if n == total && n > 0 && n <= 3 => named.join(", "),
            (_, 1) => "1 agent".to_string(),
            (_, total) => format!("{total} agents"),
        }
    };
    match name.to_ascii_lowercase().as_str() {
        "agent" => {
            let background = args
                .get("background")
                .and_then(|v| v.as_bool())
                .unwrap_or(bg_default);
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
            args.get("id")
                .and_then(|v| v.as_str())
                .map(|s| agents_strip::sanitize(s))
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
// Tests (unit tests for the pure key mapping)
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod jobs_tests;
#[cfg(test)]
mod leave_compact_tests;
#[cfg(test)]
mod tests;
