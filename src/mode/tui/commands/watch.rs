//! `/watch` (docs/design/watch-sidecar.md §8.2): list the session's
//! `[[watch]]` pollers, pause / resume them, or poll one now. Output is
//! scrollback chrome only; none of it ever reaches the model.

use crate::mode::tui::*;
use crate::watch::{PauseReason, RunState, WatchSet, WatchStatus};

/// `/watch` usage line, shown on any bad argument.
pub(in crate::mode::tui) const WATCH_USAGE: &str =
    "Usage: /watch [list] | /watch pause <name|all> | /watch resume <name|all> | /watch run <name>";

/// A parsed `/watch` command. Names are kept as typed; `all` is the
/// only reserved one (config rejects a watch called `all`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::mode::tui) enum WatchCmd {
    List,
    Pause(String),
    Resume(String),
    Run(String),
}

fn valid_name(word: &str) -> bool {
    !word.is_empty()
        && word.chars().count() <= 32
        && word
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Parse the argument string after `/watch`. Anything unrecognised is
/// `Err(WATCH_USAGE)` and does nothing.
pub(in crate::mode::tui) fn parse_watch_args(arg: &str) -> Result<WatchCmd, String> {
    let words: Vec<&str> = arg.split_whitespace().collect();
    match words.as_slice() {
        [] | ["list"] | ["ls"] => Ok(WatchCmd::List),
        ["pause", n] if valid_name(n) => Ok(WatchCmd::Pause((*n).to_owned())),
        ["resume", n] if valid_name(n) => Ok(WatchCmd::Resume((*n).to_owned())),
        ["run", n] if valid_name(n) && *n != "all" => Ok(WatchCmd::Run((*n).to_owned())),
        _ => Err(WATCH_USAGE.to_string()),
    }
}

/// The state word of the list: `running` (idle or polling), `backoff`,
/// `paused`, `paused (failures)`, `disabled`.
pub(in crate::mode::tui) fn state_word(state: RunState) -> &'static str {
    match state {
        RunState::Idle | RunState::Polling => "running",
        RunState::Backoff => "backoff",
        RunState::Paused(PauseReason::Manual) => "paused",
        RunState::Paused(PauseReason::Failures) => "paused (failures)",
        RunState::Paused(PauseReason::SpawnFailures) => "paused (spawn)",
        RunState::Disabled => "disabled",
    }
}

/// Poll durations: `Nms` under a second, `N.Ns` under ten, then
/// `util::duration::format_duration`. The sub-ten-second tenths make it
/// differ from every shared formatter, so it stays local.
fn short_dur(d: std::time::Duration) -> String {
    if d.as_secs() == 0 {
        format!("{}ms", d.as_millis())
    } else if d.as_secs() < 10 {
        format!("{:.1}s", d.as_secs_f64())
    } else {
        crate::util::duration::format_duration(d)
    }
}

/// One `/watch list` row: name, state, last poll (age and duration),
/// last count, notices this hour / limit, notified-but-pending keys, a
/// held notice, consecutive failures and the redacted command label.
pub(in crate::mode::tui) fn watch_status_line(s: &WatchStatus, held: bool) -> String {
    let last = match (s.last_poll_ago, s.last_duration) {
        (Some(ago), Some(took)) => format!("{} ago ({})", short_dur(ago), short_dur(took)),
        (Some(ago), None) => format!("{} ago", short_dur(ago)),
        _ => "never".to_string(),
    };
    let count = s.last_count.map_or("-".to_string(), |c| c.to_string());
    let mut state = state_word(s.state).to_string();
    if held {
        state.push_str(", held");
    }
    format!(
        " {name:<12} {state:<10} last {last:<18} count {count:<4} notices {n}/{max}/h  pending {pending}  fails {fails}  {label}",
        name = s.name,
        n = s.notices_last_hour,
        max = s.max_notices_per_hour,
        pending = s.notified_pending,
        fails = s.consecutive_failures,
        label = s.command_label,
    )
}

/// Run one `/watch` command against the session's watch set (`None`:
/// no `[[watch]]` configured, or `--no-watch`) and return the lines to
/// print with their colours. Pure of the terminal, so tests drive it.
pub(in crate::mode::tui) fn watch_command_lines(
    cmd: &WatchCmd,
    set: Option<&WatchSet>,
    held: &[&str],
) -> Vec<(String, Color)> {
    let gray = Color::Gray;
    let dim = Color::DarkGray;
    let yellow = Color::Yellow;
    let Some(set) = set else {
        return vec![(
            "no [[watch]] running in this session (none configured, untrusted project, or --no-watch / --no-hooks)"
                .to_string(),
            dim,
        )];
    };
    let statuses = set.status();
    let known = |name: &str| name == "all" || statuses.iter().any(|s| s.name == name);
    match cmd {
        WatchCmd::List => {
            let mut out = Vec::new();
            for s in &statuses {
                let colour = match s.state {
                    RunState::Paused(_) | RunState::Backoff => yellow,
                    RunState::Disabled => dim,
                    _ => gray,
                };
                out.push((
                    watch_status_line(s, held.contains(&s.name.as_str())),
                    colour,
                ));
                if let (Some(err), true) = (&s.last_error, s.consecutive_failures > 0) {
                    out.push((format!("   last error: {err}"), dim));
                }
                if let Some(t) = s.throttled {
                    out.push((format!("   notice held: {t}"), dim));
                }
            }
            if out.is_empty() {
                out.push(("no [[watch]] configured".to_string(), dim));
            }
            out
        }
        WatchCmd::Pause(n) if !known(n) => vec![(format!("no watch named {n}"), yellow)],
        WatchCmd::Resume(n) if !known(n) => vec![(format!("no watch named {n}"), yellow)],
        WatchCmd::Run(n) if !known(n) => vec![(format!("no watch named {n}"), yellow)],
        WatchCmd::Pause(n) => {
            if set.pause(n) {
                vec![(format!("watch {n} paused"), gray)]
            } else {
                vec![(format!("watch {n}: already paused"), dim)]
            }
        }
        WatchCmd::Resume(n) => {
            if set.resume(n) {
                vec![(
                    format!("watch {n} resumed (failure counters cleared, polling now)"),
                    gray,
                )]
            } else {
                vec![(format!("watch {n}: not paused"), dim)]
            }
        }
        WatchCmd::Run(n) => {
            if set.run_now(n) {
                vec![(
                    format!("watch {n}: polling now (cooldown still applies)"),
                    gray,
                )]
            } else {
                vec![(format!("watch {n} is disabled"), yellow)]
            }
        }
    }
}

/// The status-strip badge: `◉ watch 1 held · 1 paused · 1 failing`, or
/// `None` when every watch is quietly running (design §8.2). `held` is
/// the number of undelivered notices. The `bool` asks for the warning
/// colour (something paused or failing).
pub(in crate::mode::tui) fn watch_badge(
    statuses: &[WatchStatus],
    held: usize,
) -> Option<(String, bool)> {
    let paused = statuses
        .iter()
        .filter(|s| matches!(s.state, RunState::Paused(_)))
        .count();
    let failing = statuses
        .iter()
        .filter(|s| !matches!(s.state, RunState::Paused(_)) && s.consecutive_failures > 0)
        .count();
    let mut parts = Vec::new();
    if held > 0 {
        parts.push(format!("{held} held"));
    }
    if paused > 0 {
        parts.push(format!("{paused} paused"));
    }
    if failing > 0 {
        parts.push(format!("{failing} failing"));
    }
    if parts.is_empty() {
        return None;
    }
    Some((
        format!("◉ watch {}", parts.join(" · ")),
        paused > 0 || failing > 0,
    ))
}

/// Print a `/watch` command's output (scrollback only).
pub(in crate::mode::tui) fn watch_commands(
    action: KeyAction,
    app: &mut App,
    term: &mut Term,
) -> Result<()> {
    let lines = match action {
        KeyAction::Watch(cmd) => {
            let held: Vec<String> = app.watch_notices.names().map(str::to_owned).collect();
            let held: Vec<&str> = held.iter().map(String::as_str).collect();
            let lines = watch_command_lines(&cmd, app.watch.as_ref(), &held);
            refresh_watch_badge(app);
            lines
        }
        KeyAction::WatchUsage(msg) => vec![(msg, Color::Yellow)],
        _ => Vec::new(),
    };
    for (text, colour) in lines {
        insert_line(
            term,
            Line::from(Span::styled(text, Style::default().fg(colour))),
        )?;
    }
    Ok(())
}

/// Recompute the badge from the watch set (tick and after `/watch`).
/// Returns whether it changed.
pub(in crate::mode::tui) fn refresh_watch_badge(app: &mut App) -> bool {
    let badge = app
        .watch
        .as_ref()
        .and_then(|w| watch_badge(&w.status(), app.watch_notices.len()));
    let changed = badge != app.watch_badge;
    app.watch_badge = badge;
    changed
}

#[cfg(test)]
mod tests;
