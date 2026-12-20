//! The single quit entry (`/quit`, `/exit`, idle Ctrl+C, empty-line Ctrl+D)
//! and the "work is still running" confirmation (design agent-steps §8).
//!
//! Every quit key/command yields [`KeyAction::RequestQuit`]. With nothing in
//! flight it exits exactly as before; otherwise the `on_quit_with_work`
//! setting decides between the [`QuitConfirm`] overlay and stopping at once
//! ([`KeyAction::QuitStop`]). Signal-driven exits do not come through here.

use super::*;

/// Most items named per line of the overlay; the rest become `… +N`.
const QUIT_LIST_MAX: usize = 3;
/// Rows the dock grows by while the overlay is open: the standard 4-row
/// overlay slot plus these holds title + three work lines + two menu rows,
/// with one row left for the agents strip's header.
pub(super) const QUIT_CONFIRM_EXTRA_ROWS: u16 = 3;

/// One agent that is queued or running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::mode::tui) struct LiveAgent {
    pub(in crate::mode::tui) id: String,
    /// What the user knows it as (`AgentRow::name`), control-stripped.
    pub(in crate::mode::tui) label: String,
    /// The agent's archive directory (holds `brief.md`).
    pub(in crate::mode::tui) dir: PathBuf,
    pub(in crate::mode::tui) state: crate::agent_registry::AgentState,
    pub(in crate::mode::tui) pid: Option<u32>,
    pub(in crate::mode::tui) elapsed_secs: u64,
}

/// One scheduled task that has not fired yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::mode::tui) struct LiveTask {
    pub(in crate::mode::tui) id: u32,
    pub(in crate::mode::tui) text: String,
    /// Seconds until it is due (0 when overdue).
    pub(in crate::mode::tui) due_in_secs: u64,
    /// Wall-clock due time, seconds since the Unix epoch.
    pub(in crate::mode::tui) due_unix: u64,
}

/// One background job that has not ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::mode::tui) struct LiveJob {
    pub(in crate::mode::tui) short_id: String,
    pub(in crate::mode::tui) label: Option<String>,
    pub(in crate::mode::tui) elapsed_ms: u64,
}

/// Everything still in flight at quit time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::mode::tui) struct LiveWork {
    pub(in crate::mode::tui) agents: Vec<LiveAgent>,
    pub(in crate::mode::tui) tasks: Vec<LiveTask>,
    pub(in crate::mode::tui) jobs: Vec<LiveJob>,
}

impl LiveWork {
    pub(in crate::mode::tui) fn is_empty(&self) -> bool {
        self.agents.is_empty() && self.tasks.is_empty() && self.jobs.is_empty()
    }
}

/// Collect the in-flight work: non-terminal agents of the global registry,
/// pending scheduled tasks, and jobs that have not ended.
pub(in crate::mode::tui) fn live_work(app: &App) -> LiveWork {
    let now = std::time::Instant::now();
    let agents = match crate::agent_registry::global() {
        Some(reg) => {
            let live: Vec<_> = reg
                .snapshot()
                .into_iter()
                .filter(|e| !e.state.is_terminal())
                .collect();
            let rows = agent_detail::collect_rows(&live, now);
            live.iter()
                .map(|e| LiveAgent {
                    id: e.id.clone(),
                    label: rows
                        .iter()
                        .find(|r| r.id == e.id)
                        .map(|r| r.name())
                        .unwrap_or_else(|| format!("#{}", e.id)),
                    dir: e.dir.clone(),
                    state: e.state,
                    pid: e.pid,
                    elapsed_secs: now.saturating_duration_since(e.started).as_secs(),
                })
                .collect()
        }
        None => Vec::new(),
    };
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let tasks = app
        .schedule
        .pending()
        .into_iter()
        .map(|t| {
            let due_in_secs = t.due.saturating_duration_since(now).as_secs();
            LiveTask {
                id: t.id,
                text: agents_strip::sanitize(t.task.lines().next().unwrap_or("")),
                due_in_secs,
                due_unix: wall + due_in_secs,
            }
        })
        .collect();
    let jobs = crate::tool::job::JobManager::shared_peeked()
        .map(|m| {
            m.views()
                .into_iter()
                .filter(|v| !v.state.is_terminal())
                .map(|v| LiveJob {
                    short_id: v.short_id,
                    label: v.label,
                    elapsed_ms: v.elapsed_ms,
                })
                .collect()
        })
        .unwrap_or_default();
    LiveWork {
        agents,
        tasks,
        jobs,
    }
}

/// What `on_quit_with_work` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::mode::tui) enum QuitPolicy {
    Ask,
    Keep,
    Stop,
}

/// `on_quit_with_work`: "ask" | "keep" | "stop"; anything else (or unset)
/// is ask.
pub(in crate::mode::tui) fn quit_policy(sf: &crate::settings_toml::SettingsFile) -> QuitPolicy {
    match sf
        .on_quit_with_work
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("stop") => QuitPolicy::Stop,
        Some("keep") => QuitPolicy::Keep,
        _ => QuitPolicy::Ask,
    }
}

/// The overlay's choices, in menu order; the first is the default.
/// `Keep` exists only where agents can be detached (unix). Everything here
/// is driven by [`QuitChoice::ALL`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::mode::tui) enum QuitChoice {
    #[cfg(unix)]
    Keep,
    Stop,
    Cancel,
}

impl QuitChoice {
    #[cfg(unix)]
    pub(in crate::mode::tui) const ALL: &'static [QuitChoice] =
        &[QuitChoice::Keep, QuitChoice::Stop, QuitChoice::Cancel];
    #[cfg(not(unix))]
    pub(in crate::mode::tui) const ALL: &'static [QuitChoice] =
        &[QuitChoice::Stop, QuitChoice::Cancel];

    fn label(self) -> &'static str {
        match self {
            #[cfg(unix)]
            QuitChoice::Keep => "Keep them running and quit (resume this session to collect them)",
            QuitChoice::Stop => "Stop everything and quit",
            QuitChoice::Cancel => "Don't quit (Esc)",
        }
    }

    fn description(self) -> &'static str {
        match self {
            #[cfg(unix)]
            QuitChoice::Keep => "agents finish and write their reports; tasks and jobs stop",
            QuitChoice::Stop => "agents, tasks and jobs end with nanopi",
            QuitChoice::Cancel => "keep working",
        }
    }
}

/// The open "quit with work running?" overlay.
pub(in crate::mode::tui) struct QuitConfirm {
    pub(in crate::mode::tui) work: LiveWork,
    pub(in crate::mode::tui) menu: MenuState<QuitChoice>,
}

impl QuitConfirm {
    pub(in crate::mode::tui) fn new(work: LiveWork) -> Self {
        let menu = MenuState::new(
            QuitChoice::ALL
                .iter()
                .map(|c| MenuItem::new(c.label(), c.description(), *c))
                .collect(),
        );
        Self { work, menu }
    }
}

/// Decide what a quit request does given the in-flight `work`. Returns the
/// action to carry out now (`Exit`, `QuitKeep` or `QuitStop`), or `None`
/// after opening the confirmation overlay.
pub(in crate::mode::tui) fn request_quit(app: &mut App, work: LiveWork) -> Option<KeyAction> {
    if work.is_empty() {
        return Some(KeyAction::Exit);
    }
    match quit_policy(&app.settings_file) {
        QuitPolicy::Stop => Some(KeyAction::QuitStop(work)),
        #[cfg(unix)]
        QuitPolicy::Keep => Some(KeyAction::QuitKeep(work)),
        // Off unix nothing can be detached: "keep" asks, like the default.
        #[cfg(not(unix))]
        QuitPolicy::Keep => {
            app.input.clear();
            app.palette = None;
            app.quit_confirm = Some(QuitConfirm::new(work));
            None
        }
        QuitPolicy::Ask => {
            app.input.clear();
            app.palette = None;
            app.quit_confirm = Some(QuitConfirm::new(work));
            None
        }
    }
}

/// Keys while the overlay is open. Esc / Cancel close it and do nothing;
/// Ctrl+C (a second "quit") is the same as choosing Stop.
pub(in crate::mode::tui) fn quit_confirm_key(app: &mut App, k: KeyEvent) -> KeyAction {
    let Some(confirm) = app.quit_confirm.as_mut() else {
        return KeyAction::Nothing;
    };
    if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
        let work = app.quit_confirm.take().unwrap().work;
        return KeyAction::QuitStop(work);
    }
    match confirm.menu.handle_key(k) {
        #[cfg(unix)]
        MenuAction::Chosen(QuitChoice::Keep) => {
            KeyAction::QuitKeep(app.quit_confirm.take().unwrap().work)
        }
        MenuAction::Chosen(QuitChoice::Stop) => {
            KeyAction::QuitStop(app.quit_confirm.take().unwrap().work)
        }
        MenuAction::Chosen(QuitChoice::Cancel) | MenuAction::Cancel => {
            app.quit_confirm = None;
            KeyAction::Nothing
        }
        _ => KeyAction::Nothing,
    }
}

/// The exit every quit path ends in (formerly the body of `KeyAction::Exit`).
pub(in crate::mode::tui) fn exit_now(term: &mut Term, app: &mut App) -> Result<()> {
    app.model_probe = None;
    // Watch never outlives the quit, whichever choice was made.
    app.shutdown_watch();
    close_agent_panel(term, app)?;
    app.should_exit = true;
    Ok(())
}

/// Quit after the user chose to stop the in-flight work (or the setting
/// said so): mark each live agent `stop_by: user`, record what was
/// stopped as a `quit_state` session entry, then exit as before. The
/// agents, jobs and MCP children are stopped by the normal exit teardown
/// (`kill_all`). Recording is best-effort and never blocks the exit.
pub(in crate::mode::tui) fn quit_stop(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    work: LiveWork,
) -> Result<()> {
    record_stop(app, agent_slot, &work);
    exit_now(term, app)
}

/// Quit leaving the live agents running (overlay "Keep", the default, or
/// `on_quit_with_work = "keep"`): detach them so they outlive nanopi and
/// still write their reports, record a `mode: "keep"` `quit_state`, then
/// exit as usual. The exit teardown's `kill_all` skips detached agents;
/// scheduled tasks and jobs still end with the process.
pub(in crate::mode::tui) fn quit_keep(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    work: LiveWork,
) -> Result<()> {
    record_keep(app, agent_slot, &work);
    exit_now(term, app)
}

/// The stop half of [`quit_stop`], shared with the SIGTERM exit: mark each
/// live agent `stop_by: user` and record the `quit_state`.
pub(in crate::mode::tui) fn record_stop(
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    work: &LiveWork,
) {
    app.quit_recorded = true;
    if let Some(reg) = crate::agent_registry::global() {
        for a in &work.agents {
            reg.mark_stop_source(&a.id, "user");
        }
    }
    append_quit_state(
        agent_slot,
        &quit_state_entry(work, &chrono::Utc::now().to_rfc3339()),
    );
}

/// The keep half of [`quit_keep`], shared with the SIGHUP exit: detach the
/// running agents and record the `quit_state`.
pub(in crate::mode::tui) fn record_keep(
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    work: &LiveWork,
) {
    app.quit_recorded = true;
    let detached = crate::agent_registry::global()
        .map(|reg| reg.detach_all(&app.session_id))
        .unwrap_or_default();
    append_quit_state(
        agent_slot,
        &quit_keep_entry(work, &detached, &chrono::Utc::now().to_rfc3339()),
    );
}

/// Best-effort append of a `quit_state`. The slot is free unless a turn
/// holds it; a busy slot skips the record rather than waiting at quit time.
fn append_quit_state(agent_slot: &Arc<Mutex<Option<Agent>>>, entry: &session::SessionEntry) {
    let session_path = agent_slot
        .try_lock()
        .ok()
        .and_then(|g| g.as_ref().map(|a| a.session_path.clone()));
    if let Some(path) = session_path {
        if let Err(e) = session::append_entry(&path, entry) {
            crate::note!("nanopi: debug: quit_state({}): {e}", path.display());
        }
    }
}

/// What a signalled exit does with the work still in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(in crate::mode::tui) enum SignalQuit {
    Keep,
    Stop,
}

/// SIGHUP (the terminal went away) keeps the work running; SIGTERM (an
/// explicit `kill`) stops it; any other exit code is not a signal. Pure.
pub(in crate::mode::tui) fn signal_quit_mode(code: i32) -> Option<SignalQuit> {
    #[cfg(unix)]
    {
        use crate::mode::exit_signal::{EXIT_SIGHUP, EXIT_SIGTERM};
        match code {
            EXIT_SIGHUP => Some(SignalQuit::Keep),
            EXIT_SIGTERM => Some(SignalQuit::Stop),
            _ => None,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = code;
        None
    }
}

/// Exit teardown, before `kill_all`: a signal-driven exit (which never
/// goes through [`request_quit`]) keeps or stops the live work per
/// [`signal_quit_mode`] and records it. Nothing happens when `/quit`
/// already recorded the quit, or when no work is in flight.
pub(in crate::mode::tui) fn quit_on_signal(
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    code: i32,
) {
    if app.quit_recorded {
        return;
    }
    let Some(mode) = signal_quit_mode(code) else {
        return;
    };
    let work = live_work(app);
    if work.is_empty() {
        return;
    }
    match mode {
        SignalQuit::Keep => record_keep(app, agent_slot, &work),
        SignalQuit::Stop => record_stop(app, agent_slot, &work),
    }
}

fn quit_tasks(work: &LiveWork) -> Vec<session::QuitTask> {
    work.tasks
        .iter()
        .map(|t| session::QuitTask {
            id: t.id,
            text: t.text.clone(),
            due_unix: t.due_unix,
        })
        .collect()
}

/// The `quit_state` entry for keeping `work` running at `timestamp`, given
/// what [`crate::agent_registry::AgentRegistry::detach_all`] returned.
/// Detached agents carry its pid and dir and `state: "detached"` (or
/// `"detach_failed"` without an ack); live agents it did not detach (not
/// yet running) are `"stopped"` by the exit. Pure.
pub(in crate::mode::tui) fn quit_keep_entry(
    work: &LiveWork,
    detached: &[crate::agent_registry::DetachedAgent],
    timestamp: &str,
) -> session::SessionEntry {
    session::SessionEntry::QuitState {
        timestamp: timestamp.to_string(),
        mode: "keep".into(),
        agents: work
            .agents
            .iter()
            .map(|a| match detached.iter().find(|d| d.id == a.id) {
                Some(d) => session::QuitAgent {
                    id: a.id.clone(),
                    label: a.label.clone(),
                    dir: d.dir.display().to_string(),
                    state: if d.acked { "detached" } else { "detach_failed" }.into(),
                    pid: Some(d.pid),
                },
                None => session::QuitAgent {
                    id: a.id.clone(),
                    label: a.label.clone(),
                    dir: a.dir.display().to_string(),
                    state: "stopped".into(),
                    pid: a.pid,
                },
            })
            .collect(),
        tasks: quit_tasks(work),
        jobs_stopped: work.jobs.len(),
    }
}

/// The `quit_state` entry for stopping `work` at `timestamp`. Pure.
pub(in crate::mode::tui) fn quit_state_entry(
    work: &LiveWork,
    timestamp: &str,
) -> session::SessionEntry {
    session::SessionEntry::QuitState {
        timestamp: timestamp.to_string(),
        mode: "stop".into(),
        agents: work
            .agents
            .iter()
            .map(|a| session::QuitAgent {
                id: a.id.clone(),
                label: a.label.clone(),
                dir: a.dir.display().to_string(),
                state: a.state.as_str().to_string(),
                pid: a.pid,
            })
            .collect(),
        tasks: quit_tasks(work),
        jobs_stopped: work.jobs.len(),
    }
}

/// The resume hint for the last quit of a session: the kept (mode
/// "keep") or stopped agents
/// and the scheduled tasks that never ran, from the last `quit_state`
/// entry — but only when no message follows it, so the hint shows for
/// the quit just before this resume and never again once the session
/// moves on. Empty when there is nothing to say. Pure.
///
/// `/agents continue` only adopts agents of this process's run (a new
/// process has a new run id), so the hint names each brief instead.
pub(in crate::mode::tui) fn quit_resume_hint(entries: &[session::SessionEntry]) -> Vec<String> {
    let Some(pos) = entries
        .iter()
        .rposition(|e| matches!(e, session::SessionEntry::QuitState { .. }))
    else {
        return Vec::new();
    };
    if entries[pos + 1..]
        .iter()
        .any(|e| matches!(e, session::SessionEntry::Message { .. }))
    {
        return Vec::new();
    }
    let session::SessionEntry::QuitState {
        agents,
        tasks,
        mode,
        ..
    } = &entries[pos]
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if mode == "keep" && !agents.is_empty() {
        // Re-attaching them is the resume's job; the hint only names them.
        let items: Vec<String> = agents
            .iter()
            .map(|a| agents_strip::sanitize(&format!("{} {}", a.id, a.label)))
            .collect();
        out.push(format!(
            "◐ Last quit kept running: {} — they are re-attached below",
            list_line(items)
        ));
    } else if !agents.is_empty() {
        let items: Vec<String> = agents
            .iter()
            .map(|a| {
                let brief = std::path::Path::new(&a.dir).join("brief.md");
                agents_strip::sanitize(&format!(
                    "{} {} (brief: {})",
                    a.id,
                    a.label,
                    brief.display()
                ))
            })
            .collect();
        out.push(format!("◐ Last quit stopped: {}", list_line(items)));
    }
    if !tasks.is_empty() {
        let items: Vec<String> = tasks
            .iter()
            .map(|t| format!("#{} {}", t.id, agents_strip::sanitize(&t.text)))
            .collect();
        out.push(format!(
            "◐ Scheduled tasks that never ran: {}",
            list_line(items)
        ));
    }
    out
}

/// Print [`quit_resume_hint`] in yellow to scrollback. Display only: it
/// never reaches the model.
pub(in crate::mode::tui) fn show_quit_resume_hint(
    term: &mut Term,
    entries: &[session::SessionEntry],
) -> Result<()> {
    for line in quit_resume_hint(entries) {
        goal_line(term, &line, Color::Yellow)?;
    }
    Ok(())
}

/// `a, b, c … +N` from at most [`QUIT_LIST_MAX`] items; `none` when empty.
fn list_line(items: Vec<String>) -> String {
    if items.is_empty() {
        return "none".into();
    }
    let extra = items.len().saturating_sub(QUIT_LIST_MAX);
    let mut s = items
        .into_iter()
        .take(QUIT_LIST_MAX)
        .collect::<Vec<_>>()
        .join(", ");
    if extra > 0 {
        s.push_str(&format!(" … +{extra}"));
    }
    s
}

/// The three work lines of the overlay: agents, tasks, jobs.
pub(in crate::mode::tui) fn quit_confirm_lines(work: &LiveWork) -> [String; 3] {
    let short = |s: &str| {
        let t = agents_strip::truncate_to_width(s, 24);
        if t.len() < s.len() {
            format!("{t}…")
        } else {
            t
        }
    };
    let agents = list_line(
        work.agents
            .iter()
            .map(|a| {
                format!(
                    "{} ({})",
                    short(&a.label),
                    agents_strip::format_elapsed(a.elapsed_secs)
                )
            })
            .collect(),
    );
    let tasks = list_line(
        work.tasks
            .iter()
            .map(|t| {
                format!(
                    "#{} {} (in {})",
                    t.id,
                    short(&t.text),
                    agents_strip::format_elapsed(t.due_in_secs)
                )
            })
            .collect(),
    );
    let mut jobs = list_line(
        work.jobs
            .iter()
            .map(|j| match &j.label {
                Some(l) => format!("{} {}", j.short_id, short(&agents_strip::sanitize(l))),
                None => j.short_id.clone(),
            })
            .collect(),
    );
    if !work.jobs.is_empty() {
        jobs.push_str("  (jobs stop on quit)");
    }
    [
        format!("  agents: {agents}"),
        format!("  tasks:  {tasks}"),
        format!("  jobs:   {jobs}"),
    ]
}

pub(in crate::mode::tui) fn draw_quit_confirm(buf: &mut Buffer, area: Rect, confirm: &QuitConfirm) {
    let rows = Layout::vertical([Constraint::Length(4), Constraint::Min(2)]).split(area);
    let mut lines = vec![Line::styled(
        "  Quit nanopi? Work is still running",
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )];
    lines.extend(quit_confirm_lines(&confirm.work).into_iter().map(Line::raw));
    Paragraph::new(lines).render(rows[0], buf);
    draw_menu(buf, rows[1], &confirm.menu, "quit");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mode::tui::tests::mkapp;

    fn work(agents: usize, tasks: usize, jobs: usize) -> LiveWork {
        LiveWork {
            agents: (0..agents)
                .map(|i| LiveAgent {
                    id: format!("a{i}"),
                    label: format!("agent{i}"),
                    dir: PathBuf::from("/tmp"),
                    state: crate::agent_registry::AgentState::Running,
                    pid: Some(1),
                    elapsed_secs: 65,
                })
                .collect(),
            tasks: (0..tasks)
                .map(|i| LiveTask {
                    id: i as u32 + 1,
                    text: format!("task{i}"),
                    due_in_secs: 30,
                    due_unix: 0,
                })
                .collect(),
            jobs: (0..jobs)
                .map(|i| LiveJob {
                    short_id: format!("j-{i}"),
                    label: None,
                    elapsed_ms: 0,
                })
                .collect(),
        }
    }

    fn key(code: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, m)
    }

    #[test]
    fn quit_without_work_exits_directly() {
        let mut app = mkapp();
        assert!(matches!(
            request_quit(&mut app, LiveWork::default()),
            Some(KeyAction::Exit)
        ));
        assert!(app.quit_confirm.is_none());
    }

    #[test]
    fn quit_with_work_asks_by_default() {
        for setting in [None, Some("ask"), Some("bogus")] {
            let mut app = mkapp();
            app.settings_file.on_quit_with_work = setting.map(Into::into);
            assert!(
                request_quit(&mut app, work(1, 0, 0)).is_none(),
                "{setting:?}"
            );
            assert!(app.quit_confirm.is_some());
            assert!(dock_overlay_open(&app));
        }
    }

    #[cfg(unix)]
    #[test]
    fn quit_with_keep_setting_keeps_without_overlay() {
        let mut app = mkapp();
        app.settings_file.on_quit_with_work = Some("keep".into());
        let w = work(1, 1, 0);
        match request_quit(&mut app, w.clone()) {
            Some(KeyAction::QuitKeep(got)) => assert_eq!(got, w),
            other => panic!("{other:?}"),
        }
        assert!(app.quit_confirm.is_none());
    }

    #[test]
    fn quit_with_stop_setting_skips_overlay() {
        let mut app = mkapp();
        app.settings_file.on_quit_with_work = Some("stop".into());
        let w = work(0, 1, 0);
        match request_quit(&mut app, w.clone()) {
            Some(KeyAction::QuitStop(got)) => assert_eq!(got, w),
            other => panic!("{other:?}"),
        }
        assert!(app.quit_confirm.is_none());
    }

    #[test]
    fn overlay_keys_esc_cancel_and_ctrl_c_stop() {
        let mut app = mkapp();
        request_quit(&mut app, work(1, 1, 1));
        assert!(matches!(
            interpret_key(&mut app, key(KeyCode::Esc, KeyModifiers::NONE)),
            KeyAction::Nothing
        ));
        assert!(app.quit_confirm.is_none());

        request_quit(&mut app, work(1, 1, 1));
        assert!(matches!(
            interpret_key(&mut app, key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            KeyAction::QuitStop(_)
        ));
        assert!(app.quit_confirm.is_none());

        // Enter on the default (first) item keeps on unix, stops
        // elsewhere; the item after it stops; the last cancels.
        request_quit(&mut app, work(1, 0, 0));
        let enter = interpret_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE));
        #[cfg(unix)]
        assert!(matches!(enter, KeyAction::QuitKeep(_)), "{enter:?}");
        #[cfg(not(unix))]
        assert!(matches!(enter, KeyAction::QuitStop(_)), "{enter:?}");
        #[cfg(unix)]
        {
            request_quit(&mut app, work(1, 0, 0));
            interpret_key(&mut app, key(KeyCode::Down, KeyModifiers::NONE));
            assert!(matches!(
                interpret_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE)),
                KeyAction::QuitStop(_)
            ));
        }
        request_quit(&mut app, work(1, 0, 0));
        for _ in 1..QuitChoice::ALL.len() {
            interpret_key(&mut app, key(KeyCode::Down, KeyModifiers::NONE));
        }
        assert!(matches!(
            interpret_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE)),
            KeyAction::Nothing
        ));
        assert!(app.quit_confirm.is_none());
    }

    #[test]
    fn overlay_lines_cap_at_three_and_note_jobs() {
        let [a, t, j] = quit_confirm_lines(&work(5, 0, 2));
        assert_eq!(
            a,
            "  agents: agent0 (1m05s), agent1 (1m05s), agent2 (1m05s) … +2"
        );
        assert_eq!(t, "  tasks:  none");
        assert_eq!(j, "  jobs:   j-0, j-1  (jobs stop on quit)");
        let [_, t, _] = quit_confirm_lines(&work(0, 1, 0));
        assert_eq!(t, "  tasks:  #1 task0 (in 30s)");
    }

    #[test]
    fn quit_menu_lists_keep_stop_cancel() {
        let c = QuitConfirm::new(work(1, 0, 0));
        let labels: Vec<_> = c.menu.visible().iter().map(|i| i.label.clone()).collect();
        #[cfg(unix)]
        assert_eq!(
            labels,
            [
                "Keep them running and quit (resume this session to collect them)",
                "Stop everything and quit",
                "Don't quit (Esc)"
            ]
        );
        #[cfg(not(unix))]
        assert_eq!(labels, ["Stop everything and quit", "Don't quit (Esc)"]);
    }

    #[test]
    fn signals_route_hup_to_keep_and_term_to_stop() {
        #[cfg(unix)]
        {
            use crate::mode::exit_signal::{EXIT_SIGHUP, EXIT_SIGTERM};
            assert_eq!(signal_quit_mode(EXIT_SIGHUP), Some(SignalQuit::Keep));
            assert_eq!(signal_quit_mode(EXIT_SIGTERM), Some(SignalQuit::Stop));
        }
        assert_eq!(signal_quit_mode(0), None);
        assert_eq!(signal_quit_mode(1), None);
    }

    /// A signal exit after `/quit` already recorded, or with no work in
    /// flight, writes nothing.
    #[test]
    fn quit_on_signal_skips_recorded_or_idle_exits() {
        let home = crate::TempNanopiHome::new();
        let path = home.path().join("s.jsonl");
        session::open_or_create_at(&path, home.path(), "m", "http://x").unwrap();
        let slot: Arc<Mutex<Option<Agent>>> = Arc::new(Mutex::new(None));
        let mut app = mkapp();
        quit_on_signal(&mut app, &slot, 129);
        quit_on_signal(&mut app, &slot, 143);
        assert!(!app.quit_recorded, "no work: nothing kept or stopped");
        app.quit_recorded = true;
        app.schedule
            .add(
                std::time::Duration::from_secs(600),
                "t",
                None,
                std::time::Instant::now(),
            )
            .unwrap();
        quit_on_signal(&mut app, &slot, 143);
        let (_, entries) = session::read_session(&path).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn quit_keep_entry_takes_detach_results() {
        let mut w = work(3, 1, 2);
        w.tasks[0].due_unix = 1_800_000_000;
        let detached = vec![
            crate::agent_registry::DetachedAgent {
                id: "a0".into(),
                label: Some("x".into()),
                dir: PathBuf::from("/d/a0"),
                pid: 4242,
                acked: true,
            },
            crate::agent_registry::DetachedAgent {
                id: "a1".into(),
                label: None,
                dir: PathBuf::from("/d/a1"),
                pid: 4343,
                acked: false,
            },
        ];
        let entry = quit_keep_entry(&w, &detached, "t");
        let json = serde_json::to_value(&entry).unwrap();
        let back: session::SessionEntry = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), json);
        let session::SessionEntry::QuitState {
            mode,
            agents,
            tasks,
            jobs_stopped,
            ..
        } = entry
        else {
            panic!()
        };
        assert_eq!(mode, "keep");
        assert_eq!(
            (
                agents[0].state.as_str(),
                agents[0].pid,
                agents[0].dir.as_str()
            ),
            ("detached", Some(4242), "/d/a0")
        );
        assert_eq!(
            (agents[1].state.as_str(), agents[1].pid),
            ("detach_failed", Some(4343))
        );
        assert_eq!(agents[2].state, "stopped", "not detached → dies on exit");
        assert_eq!(tasks[0].due_unix, 1_800_000_000);
        assert_eq!(jobs_stopped, 2);
    }

    #[test]
    fn resume_hint_for_keep_names_kept_agents() {
        let mut w = work(2, 1, 0);
        w.agents[0].id = "a3".into();
        w.agents[0].label = "Curie".into();
        let entries = vec![quit_keep_entry(&w, &[], "t")];
        assert_eq!(
            quit_resume_hint(&entries),
            [
                "◐ Last quit kept running: a3 Curie, a1 agent1 — they are re-attached below",
                "◐ Scheduled tasks that never ran: #1 task0",
            ]
        );
    }

    #[test]
    fn on_quit_with_work_cycles_in_settings() {
        let _home = crate::TempNanopiHome::new();
        let mut app = mkapp();
        let label = |app: &App| {
            build_settings_menu(&app.settings_file)
                .visible()
                .iter()
                .map(|i| i.label.clone())
                .find(|l| l.starts_with("On quit with work"))
                .expect("row")
        };
        assert!(label(&app).ends_with(" ask"), "{}", label(&app));
        cycle_settings_row(&mut app, SettingsRow::OnQuitWithWork);
        assert_eq!(app.settings_file.on_quit_with_work.as_deref(), Some("keep"));
        cycle_settings_row(&mut app, SettingsRow::OnQuitWithWork);
        assert_eq!(app.settings_file.on_quit_with_work.as_deref(), Some("stop"));
        assert!(label(&app).ends_with(" stop"));
        cycle_settings_row(&mut app, SettingsRow::OnQuitWithWork);
        assert_eq!(app.settings_file.on_quit_with_work.as_deref(), Some("ask"));
        assert_eq!(
            crate::settings_toml::load().on_quit_with_work.as_deref(),
            Some("ask"),
            "saved"
        );
    }

    /// Every quit key/command yields RequestQuit; with nothing in flight
    /// that exits directly.
    #[test]
    fn quit_paths_without_work_exit_directly() {
        let keys = [
            key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            key(KeyCode::Char('d'), KeyModifiers::CONTROL),
        ];
        for k in keys {
            let mut app = mkapp();
            assert!(matches!(interpret_key(&mut app, k), KeyAction::RequestQuit));
            assert!(matches!(
                request_quit(&mut app, LiveWork::default()),
                Some(KeyAction::Exit)
            ));
        }
        for cmd in ["/quit", "/exit"] {
            let mut app = mkapp();
            crate::mode::tui::tests::seed_input(&mut app, cmd);
            assert!(
                matches!(
                    interpret_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE)),
                    KeyAction::RequestQuit
                ),
                "{cmd}"
            );
            assert!(matches!(
                request_quit(&mut app, LiveWork::default()),
                Some(KeyAction::Exit)
            ));
        }
    }

    /// A pending scheduled task is live work: the overlay opens and
    /// names it.
    #[test]
    fn scheduled_task_opens_overlay() {
        let mut app = mkapp();
        let now = std::time::Instant::now();
        app.schedule
            .add(std::time::Duration::from_secs(600), "check CI", None, now)
            .unwrap();
        let tasks = live_work(&app).tasks;
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].text, "check CI");
        assert!(tasks[0].due_unix > 0);
        let w = LiveWork {
            tasks,
            ..LiveWork::default()
        };
        assert!(request_quit(&mut app, w).is_none());
        let c = app.quit_confirm.as_ref().expect("overlay");
        assert!(quit_confirm_lines(&c.work)[1].contains("#1 check CI"));
        assert!(matches!(
            interpret_key(&mut app, key(KeyCode::Esc, KeyModifiers::NONE)),
            KeyAction::Nothing
        ));
        assert!(app.quit_confirm.is_none());
        assert_eq!(app.schedule.len(), 1, "Esc leaves the work alone");
    }

    #[test]
    fn quit_state_round_trips_through_session_file() {
        let home = crate::TempNanopiHome::new();
        let path = home.path().join("s.jsonl");
        session::open_or_create_at(&path, home.path(), "m", "http://x").unwrap();
        let mut w = work(2, 1, 3);
        w.tasks[0].due_unix = 1_800_000_000;
        let entry = quit_state_entry(&w, "2026-12-14T00:00:00+00:00");
        session::append_entry(&path, &entry).unwrap();
        let (_, entries) = session::read_session(&path).unwrap();
        let json = |e: &session::SessionEntry| serde_json::to_value(e).unwrap();
        assert_eq!(entries.last().map(json), Some(json(&entry)));
        match entry {
            session::SessionEntry::QuitState {
                mode,
                agents,
                tasks,
                jobs_stopped,
                ..
            } => {
                assert_eq!(mode, "stop");
                assert_eq!(agents[1].id, "a1");
                assert_eq!(agents[1].state, "running");
                assert_eq!(agents[1].pid, Some(1));
                assert_eq!(tasks[0].due_unix, 1_800_000_000);
                assert_eq!(jobs_stopped, 3);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn old_session_without_quit_state_reads_and_has_no_hint() {
        let home = crate::TempNanopiHome::new();
        let path = home.path().join("old.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"session","version":2,"id":"x","timestamp":"t","cwd":"/","model":"m","base_url":"u"}"#,
                "\n",
                r#"{"type":"message","id":"1","timestamp":"t","role":"user","content":"hi"}"#,
                "\n",
            ),
        )
        .unwrap();
        let (_, entries) = session::read_session(&path).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(quit_resume_hint(&entries).is_empty());
        // A quit_state written by a version with fewer fields still reads.
        let e: session::SessionEntry = serde_json::from_str(r#"{"type":"quit_state"}"#).unwrap();
        assert!(matches!(e, session::SessionEntry::QuitState { .. }));
    }

    fn msg(role: &str) -> session::SessionEntry {
        session::SessionEntry::Message {
            id: "m".into(),
            timestamp: "t".into(),
            role: role.into(),
            content: "x".into(),
        }
    }

    #[test]
    fn resume_hint_text() {
        let mut w = work(4, 2, 1);
        w.agents[0].id = "a3".into();
        w.agents[0].label = "Curie".into();
        w.agents[0].dir = PathBuf::from("/p/.nanopi/agents/r/a3");
        w.tasks[0].id = 4;
        w.tasks[0].text = "check CI".into();
        let entries = vec![msg("user"), quit_state_entry(&w, "t")];
        let hint = quit_resume_hint(&entries);
        assert_eq!(
            hint,
            [
                "◐ Last quit stopped: a3 Curie (brief: /p/.nanopi/agents/r/a3/brief.md), \
                 a1 agent1 (brief: /tmp/brief.md), a2 agent2 (brief: /tmp/brief.md) … +1",
                "◐ Scheduled tasks that never ran: #4 check CI, #2 task1",
            ]
        );
        // Only the parts with content.
        let only_tasks = vec![quit_state_entry(&work(0, 1, 2), "t")];
        assert_eq!(
            quit_resume_hint(&only_tasks),
            ["◐ Scheduled tasks that never ran: #1 task0"]
        );
        assert!(quit_resume_hint(&[quit_state_entry(&work(0, 0, 2), "t")]).is_empty());
        assert!(quit_resume_hint(&[msg("user")]).is_empty());
    }

    #[test]
    fn resume_hint_gone_once_a_message_follows() {
        let w = work(1, 1, 0);
        let entries = vec![quit_state_entry(&w, "t"), msg("user")];
        assert!(quit_resume_hint(&entries).is_empty());
        // A later quit brings it back, for that quit only.
        let entries = vec![
            quit_state_entry(&w, "t"),
            msg("user"),
            quit_state_entry(&work(0, 1, 0), "t2"),
        ];
        assert_eq!(
            quit_resume_hint(&entries),
            ["◐ Scheduled tasks that never ran: #1 task0"]
        );
    }
}
