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
mod tests {
    use super::*;
    use crate::watch::{Throttle, WatchOptions, WatchSpec};
    use std::time::Duration;

    fn status(name: &str, state: RunState, failures: u32) -> WatchStatus {
        WatchStatus {
            name: name.into(),
            command_label: "WB_TOKEN=$WB_WATCH_TOKEN wb inbox --watch".into(),
            state,
            interval: Duration::from_secs(5),
            last_poll_ago: Some(Duration::from_secs(3)),
            last_duration: Some(Duration::from_millis(120)),
            last_count: Some(2),
            notified_pending: 2,
            notices_last_hour: 1,
            max_notices_per_hour: 20,
            consecutive_failures: failures,
            last_error: None,
            throttled: None,
        }
    }

    #[test]
    fn parses_every_form_and_rejects_the_rest() {
        assert_eq!(parse_watch_args(""), Ok(WatchCmd::List));
        assert_eq!(parse_watch_args(" list "), Ok(WatchCmd::List));
        assert_eq!(
            parse_watch_args("pause wb"),
            Ok(WatchCmd::Pause("wb".into()))
        );
        assert_eq!(
            parse_watch_args("pause all"),
            Ok(WatchCmd::Pause("all".into()))
        );
        assert_eq!(
            parse_watch_args("resume all"),
            Ok(WatchCmd::Resume("all".into()))
        );
        assert_eq!(
            parse_watch_args("run work_bench-2"),
            Ok(WatchCmd::Run("work_bench-2".into()))
        );
        for bad in [
            "pause",
            "resume",
            "run",
            "run all",
            "pause Wb",
            "pause a b",
            "stop wb",
            "run $(x)",
        ] {
            assert_eq!(parse_watch_args(bad), Err(WATCH_USAGE.to_string()), "{bad}");
        }
    }

    #[test]
    fn slash_watch_dispatches_to_the_watch_actions() {
        assert!(matches!(
            dispatch_slash(SlashCmd::Watch, "pause wb".into()),
            KeyAction::Watch(WatchCmd::Pause(n)) if n == "wb"
        ));
        assert!(matches!(
            dispatch_slash(SlashCmd::Watch, "bogus".into()),
            KeyAction::WatchUsage(_)
        ));
        assert_eq!(
            turn_policy::classify(&KeyAction::Watch(WatchCmd::List)),
            turn_policy::TurnClass::Immediate
        );
    }

    #[test]
    fn status_line_has_every_column() {
        let line = watch_status_line(&status("workbench", RunState::Idle, 0), true);
        for part in [
            "workbench",
            "running, held",
            "last 3.0s ago (120ms)",
            "count 2",
            "notices 1/20/h",
            "pending 2",
            "fails 0",
            "WB_TOKEN=$WB_WATCH_TOKEN wb inbox --watch",
        ] {
            assert!(line.contains(part), "{part:?} missing in {line:?}");
        }
        let never = WatchStatus {
            last_poll_ago: None,
            last_duration: None,
            last_count: None,
            ..status("w", RunState::Paused(PauseReason::Failures), 5)
        };
        let line = watch_status_line(&never, false);
        assert!(
            line.contains("paused (failures)")
                && line.contains("last never")
                && line.contains("count -")
        );
        assert_eq!(state_word(RunState::Backoff), "backoff");
        assert_eq!(state_word(RunState::Polling), "running");
    }

    #[test]
    fn badge_only_when_held_paused_or_failing() {
        let quiet = [
            status("a", RunState::Idle, 0),
            status("b", RunState::Polling, 0),
        ];
        assert_eq!(watch_badge(&quiet, 0), None);
        assert_eq!(watch_badge(&[], 0), None);
        assert_eq!(
            watch_badge(&quiet, 1),
            Some(("◉ watch 1 held".into(), false))
        );
        let mixed = [
            status("a", RunState::Paused(PauseReason::Manual), 0),
            status("b", RunState::Backoff, 2),
            status("c", RunState::Paused(PauseReason::Failures), 5),
        ];
        assert_eq!(
            watch_badge(&mixed, 1),
            Some(("◉ watch 1 held · 2 paused · 1 failing".into(), true))
        );
        // A throttled watch with nothing queued is not news.
        let throttled = WatchStatus {
            throttled: Some(Throttle::Cooldown {
                retry_in: Duration::from_secs(9),
            }),
            ..status("a", RunState::Idle, 0)
        };
        assert_eq!(watch_badge(&[throttled], 0), None);
    }

    #[test]
    fn badge_spans_put_watch_before_jobs_and_hide_when_none() {
        let mut app = crate::mode::tui::tests::mkapp();
        let now = std::time::Instant::now();
        assert!(badge_spans(&app, now).is_empty());
        // No watch set at all: refresh keeps it hidden.
        assert!(!refresh_watch_badge(&mut app));
        assert!(app.watch_badge.is_none());
        app.watch_badge = Some(("◉ watch 1 held".into(), false));
        let spans = badge_spans(&app, now);
        assert_eq!(spans[0].0, "◉ watch 1 held");
        assert_eq!(spans[0].1.fg, Some(Color::Indexed(180)));
        app.watch_badge = Some(("◉ watch 1 paused".into(), true));
        assert_eq!(badge_spans(&app, now)[0].1.fg, Some(Color::Yellow));
    }

    #[test]
    fn without_a_watch_set_every_command_says_so() {
        for cmd in [
            WatchCmd::List,
            WatchCmd::Pause("all".into()),
            WatchCmd::Run("w".into()),
        ] {
            let lines = watch_command_lines(&cmd, None, &[]);
            assert_eq!(lines.len(), 1);
            assert!(lines[0].0.starts_with("no [[watch]] running"));
        }
    }

    #[tokio::test]
    async fn commands_drive_a_real_watch_set() {
        let dir = tempfile::tempdir().unwrap();
        let spec = WatchSpec {
            name: "wb".into(),
            command: r#"echo '{"count":0}'"#.into(),
            interval: Duration::from_secs(3600),
            timeout: Duration::from_secs(10),
            guidance: Some("{count} new".into()),
            cooldown: Duration::ZERO,
            max_notices_per_hour: 20,
            enabled: true,
        };
        let opts = WatchOptions {
            global_max_per_hour: 60,
            kill_grace: Duration::from_millis(300),
        };
        let (set, _rx) = WatchSet::start_with(vec![spec], dir.path(), opts);
        let texts = |cmd: WatchCmd, held: &[&str]| -> Vec<String> {
            watch_command_lines(&cmd, Some(&set), held)
                .into_iter()
                .map(|(t, _)| t)
                .collect()
        };
        let list = texts(WatchCmd::List, &["wb"]);
        assert_eq!(list.len(), 1);
        assert!(
            list[0].contains("wb") && list[0].contains("held"),
            "{list:?}"
        );
        assert_eq!(
            texts(WatchCmd::Pause("nope".into()), &[]),
            ["no watch named nope"]
        );
        assert_eq!(
            texts(WatchCmd::Pause("all".into()), &[]),
            ["watch all paused"]
        );
        assert_eq!(
            texts(WatchCmd::Pause("wb".into()), &[]),
            ["watch wb: already paused"]
        );
        assert!(texts(WatchCmd::List, &[])[0].contains("paused"));
        assert_eq!(
            watch_badge(&set.status(), 0),
            Some(("◉ watch 1 paused".into(), true))
        );
        assert!(texts(WatchCmd::Resume("wb".into()), &[])[0].starts_with("watch wb resumed"));
        assert_eq!(
            texts(WatchCmd::Resume("wb".into()), &[]),
            ["watch wb: not paused"]
        );
        assert!(texts(WatchCmd::Run("wb".into()), &[])[0].contains("polling now"));
        set.shutdown();
    }
}
