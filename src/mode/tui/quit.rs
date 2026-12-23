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
    app.quit_compact = true;
    app.should_exit = true;
    Ok(())
}

/// Esc, Ctrl+C or Ctrl+D ends a compaction that a quit or a profile
/// switch is waiting for.
pub(in crate::mode::tui) fn is_skip_key(k: &KeyEvent) -> bool {
    k.code == KeyCode::Esc
        || (k.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(k.code, KeyCode::Char('c') | KeyCode::Char('d')))
}

/// Whether the outgoing account can still pay for a summary: the local
/// balance view, never the network.
pub(in crate::mode::tui) fn summary_budget_ok(app: &App) -> bool {
    crate::paths::nanopi_home()
        .as_deref()
        .is_none_or(|home| !crate::provider::balance::exhausted_for_routing(home, &app.account_id))
}

/// Every exit: end a compaction still running in `compact_task`, so it
/// cannot write behind the teardown. Aborting takes effect at an await
/// point, never inside the checkpoint commit. A profile switch that was
/// waiting for it is still remembered for the next start.
pub(in crate::mode::tui) async fn stop_compact_task(app: &mut App) {
    if let Some(switch) = app.pending_switch.take() {
        app.status_note = None;
        switch.remember();
    }
    if let Some(task) = app.compact_task.take().filter(|t| !t.is_finished()) {
        app.quit_compact = false;
        task.abort();
        let _ = task.await;
    }
}

/// After a confirmed quit: compact an eligible conversation with the model
/// that has it cached, so the next resume starts small. Waits with the
/// progress panel, at most `limit`; a skip key or an exit signal ends it.
/// Returns the signal's exit code, if one arrived. Nothing happens for any
/// other exit, or while a turn or a compaction still owns the agent. The
/// pass runs inside this call, so nothing writes once it returns.
pub(in crate::mode::tui) async fn compact_on_quit(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    mut keys: impl futures_util::Stream<Item = io::Result<Event>> + Unpin,
    signal: impl std::future::Future<Output = i32>,
    limit: std::time::Duration,
) -> Option<i32> {
    use crate::agent::loop_::compact_gate::{LeaveOutcome, QUIT_TRIGGER};
    if !std::mem::take(&mut app.quit_compact)
        || app.status == Status::Streaming
        || app.compact_task.is_some()
    {
        return None;
    }
    let mut slot = agent_slot.try_lock().ok()?;
    let agent = slot.as_mut()?;
    let model = agent.model.clone();
    if !agent.leaving_compact_due(&model) || !summary_budget_ok(app) {
        return None;
    }
    app.input.clear();
    app.palette = None;
    app.status_note = Some("compacting before exit · Esc skips".into());
    let skip = CancellationToken::new();
    let mut code = None;
    let mut keys_open = true;
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(120));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let outcome = {
        let pass = agent.compact_before_leaving(QUIT_TRIGGER, &model, limit, skip.clone());
        tokio::pin!(pass, signal);
        loop {
            tokio::select! {
                biased;
                outcome = &mut pass => break outcome,
                c = &mut signal, if code.is_none() => {
                    code = Some(c);
                    skip.cancel();
                }
                key = keys.next(), if keys_open => match key {
                    Some(Ok(Event::Key(k))) if k.kind == KeyEventKind::Press && is_skip_key(&k) => {
                        skip.cancel();
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => keys_open = false,
                },
                _ = tick.tick() => {
                    // A terminal that cannot be drawn has nobody waiting.
                    if redraw(term, app).is_err() {
                        skip.cancel();
                    }
                }
            }
        }
    };
    app.status_note = None;
    let note = match outcome {
        LeaveOutcome::NotDue => return code,
        LeaveOutcome::Committed => "[compacted before exit]",
        LeaveOutcome::Failed => "[compaction before exit failed; full history kept]",
        LeaveOutcome::Skipped => "[compaction skipped; full history kept]",
        LeaveOutcome::TimedOut => "[compaction before exit timed out; full history kept]",
    };
    let _ = dim_line(term, note);
    code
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
mod tests;
