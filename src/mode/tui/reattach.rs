//! Q2c (design agent-steps §8): on resuming a session whose last quit kept
//! agents running, decide what became of each one and re-attach it.
//!
//! Liveness: `pid_alive` plus, on Linux, `/proc/<pid>/stat` field 22
//! (start time) must equal the `proc_start` recorded in `detached.json`,
//! so a reused pid is not mistaken for the agent. Other unix systems have
//! no start time and rely on `pid_alive` alone (a reused pid reads as
//! running until it exits).

use std::path::Path;

use crate::session::QuitAgent;

/// What the parent recorded in `<dir>/detached.json` at detach time.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub(in crate::mode::tui) struct DetachedInfo {
    pub(in crate::mode::tui) session_id: String,
    pub(in crate::mode::tui) agent_id: String,
    pub(in crate::mode::tui) run_id: String,
    pub(in crate::mode::tui) pid: Option<u32>,
    pub(in crate::mode::tui) proc_start: Option<u64>,
    pub(in crate::mode::tui) acked: bool,
}

/// A kept agent's fate, seen from the resuming process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::mode::tui) enum Reattach {
    /// Still working: poll for its report.
    Running,
    /// `report.md` exists: deliver it now.
    Finished,
    /// Gone without a report.
    Lost,
}

/// `<dir>/detached.json`, if present and parseable.
pub(in crate::mode::tui) fn read_detached(dir: &Path) -> Option<DetachedInfo> {
    let text = std::fs::read_to_string(dir.join(crate::agent_registry::DETACHED_JSON)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Classify one kept agent. A report wins regardless of the process;
/// otherwise the agent runs only if `alive(pid, proc_start)` says its
/// process (pid from `detached.json`, else the quit record) is still the
/// same one. Pure.
pub(in crate::mode::tui) fn classify(
    agent: &QuitAgent,
    detached: Option<&DetachedInfo>,
    report_exists: bool,
    alive: impl Fn(u32, Option<u64>) -> bool,
) -> Reattach {
    if report_exists {
        return Reattach::Finished;
    }
    let pid = detached.and_then(|d| d.pid).or(agent.pid);
    let start = detached.and_then(|d| d.proc_start);
    match pid {
        Some(pid) if alive(pid, start) => Reattach::Running,
        _ => Reattach::Lost,
    }
}

/// The real liveness check: `pid_alive`, and on Linux the recorded start
/// time must match (a missing record is accepted: nothing to compare).
pub(in crate::mode::tui) fn process_alive(pid: u32, proc_start: Option<u64>) -> bool {
    if !crate::background::pid_alive(pid) {
        return false;
    }
    match (proc_start, crate::agent_registry::proc_start(pid)) {
        (Some(want), Some(got)) => want == got,
        _ => true,
    }
}

/// File written into a kept agent's dir once its outcome reached a
/// resumed session, so a later resume never delivers it again.
pub(in crate::mode::tui) const COLLECTED_JSON: &str = "collected.json";
/// Report poll interval for a re-attached agent.
const POLL: std::time::Duration = std::time::Duration::from_secs(2);
/// How long a vanished process gets to have its report land.
const GONE_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// The agents and tasks of the last `quit_state`, if it is a keep-quit
/// and no message follows it (the same rule as the resume hint). Pure.
pub(in crate::mode::tui) fn last_keep_quit(
    entries: &[crate::session::SessionEntry],
) -> Option<(Vec<QuitAgent>, Vec<crate::session::QuitTask>)> {
    use crate::session::SessionEntry;
    let pos = entries
        .iter()
        .rposition(|e| matches!(e, SessionEntry::QuitState { .. }))?;
    if entries[pos + 1..]
        .iter()
        .any(|e| matches!(e, SessionEntry::Message { .. }))
    {
        return None;
    }
    match &entries[pos] {
        SessionEntry::QuitState {
            mode,
            agents,
            tasks,
            ..
        } if mode == "keep" => Some((agents.clone(), tasks.clone())),
        _ => None,
    }
}

/// A non-empty `report.md` (the worker pre-creates it empty, then
/// renames the real one over it).
pub(in crate::mode::tui) fn report_ready(dir: &Path) -> bool {
    std::fs::metadata(dir.join("report.md")).is_ok_and(|m| m.len() > 0)
}

/// Whether this agent's outcome already reached some session.
pub(in crate::mode::tui) fn collected(dir: &Path) -> bool {
    dir.join(COLLECTED_JSON).is_file()
}

/// Deliver `dir`'s `report.md` for re-attached agent `id` exactly once:
/// capped like any background report and queued with `push_report`, so
/// the orchestrator gets it through `take_reports`. The state comes from
/// the report's front matter. Writes `collected.json` (session id, time).
/// `false` when already collected or there is no report.
pub(in crate::mode::tui) fn deliver(
    reg: &crate::agent_registry::AgentRegistry,
    id: &str,
    dir: &Path,
    session_id: &str,
) -> bool {
    use crate::agent_registry::AgentState;
    if collected(dir) {
        return false;
    }
    let path = dir.join("report.md");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    if text.is_empty() {
        return false;
    }
    let state = crate::agent::brief::front_matter_get(&text, "state")
        .and_then(|s| AgentState::from_disk_str(&s))
        .filter(|s| s.is_terminal())
        .unwrap_or(AgentState::Completed);
    mark_collected(dir, session_id, state.as_str());
    // Its own nanopi is gone, so nobody else records the outcome on the
    // brief (`/agents`, `adopt_from_disk` read it there).
    let _ = crate::archive::set_agent_state(dir, state.as_str());
    reg.finish_reattached(id, state);
    reg.push_report(id, state, &crate::tool::agent::cap_report(text, &path));
    true
}

fn mark_collected(dir: &Path, session_id: &str, outcome: &str) {
    let record = serde_json::json!({
        "session_id": session_id,
        "collected_at": chrono::Local::now()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
        "outcome": outcome,
    });
    let path = dir.join(COLLECTED_JSON);
    if let Err(e) =
        crate::util::fsx::atomic_write_private(&path, format!("{record:#}\n").as_bytes())
    {
        crate::note!("nanopi: debug: write {}: {e}", path.display());
    }
}

/// What a resume did with the kept work, for the scrollback.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::mode::tui) struct ReattachOutcome {
    /// `(new id, previous id, label)` of agents still running, now polled.
    pub(in crate::mode::tui) running: Vec<(String, String, String)>,
    /// `(new id, previous id, label)` whose report was delivered now.
    pub(in crate::mode::tui) finished: Vec<(String, String, String)>,
    /// `(previous id, label, dir)` gone without a report.
    pub(in crate::mode::tui) lost: Vec<(String, String, String)>,
    /// Ids of the scheduled tasks brought back, and of the ones skipped
    /// over `MAX_PENDING`.
    pub(in crate::mode::tui) tasks: Vec<u32>,
    pub(in crate::mode::tui) tasks_skipped: Vec<u32>,
}

/// Re-attach the kept agents of a keep-quit: re-register the running ones
/// (returned for polling), deliver finished reports now, mark the lost.
/// Already-collected agents and ones the quit did not detach are skipped.
pub(in crate::mode::tui) fn reattach_agents(
    reg: &crate::agent_registry::AgentRegistry,
    agents: &[QuitAgent],
    session_id: &str,
    alive: impl Fn(u32, Option<u64>) -> bool,
    out: &mut ReattachOutcome,
) -> Vec<(String, std::path::PathBuf, u32)> {
    let mut poll = Vec::new();
    for a in agents {
        if a.state != "detached" && a.state != "detach_failed" {
            continue;
        }
        let dir = std::path::PathBuf::from(&a.dir);
        if a.dir.is_empty() || collected(&dir) {
            continue;
        }
        let info = read_detached(&dir);
        let report = report_ready(&dir);
        let label = crate::mode::agents_strip::sanitize(&a.label);
        match classify(a, info.as_ref(), report, &alive) {
            Reattach::Running => {
                let pid = info.as_ref().and_then(|d| d.pid).or(a.pid).unwrap_or(0);
                let id = reg.reattach(&a.id, dir.clone(), pid);
                out.running.push((id.clone(), a.id.clone(), label));
                poll.push((id, dir, pid));
            }
            Reattach::Finished => {
                let id = reg.reattach(&a.id, dir.clone(), a.pid.unwrap_or(0));
                if deliver(reg, &id, &dir, session_id) {
                    out.finished.push((id, a.id.clone(), label));
                }
            }
            Reattach::Lost => {
                mark_collected(&dir, session_id, "lost");
                let _ = crate::archive::set_agent_state(&dir, "interrupted");
                out.lost.push((a.id.clone(), label, a.dir.clone()));
            }
        }
    }
    poll
}

/// Bring back the kept scheduled tasks. Each is due at its recorded wall
/// time; an overdue one fires on the next idle tick with `[late by X]`
/// prepended. Beyond `MAX_PENDING` they are skipped (and named).
pub(in crate::mode::tui) fn restore_tasks(
    schedule: &crate::schedule::Schedule,
    tasks: &[crate::session::QuitTask],
    wall_now: u64,
    now: std::time::Instant,
    out: &mut ReattachOutcome,
) {
    for t in tasks {
        let text = if t.due_unix < wall_now {
            let late = std::time::Duration::from_secs(wall_now - t.due_unix);
            format!("[late by {}] {}", crate::schedule::coarse(late), t.text)
        } else {
            t.text.clone()
        };
        let due = now + std::time::Duration::from_secs(t.due_unix.saturating_sub(wall_now));
        match schedule.restore(t.id, &text, due, now) {
            Ok(r) => out.tasks.push(r.id),
            Err(_) => out.tasks_skipped.push(t.id),
        }
    }
}

/// Scrollback lines for `out`. Pure.
pub(in crate::mode::tui) fn outcome_lines(out: &ReattachOutcome) -> Vec<String> {
    let mut lines = Vec::new();
    for (id, prev, label) in &out.running {
        lines.push(format!("◐ re-attached {id} (was {prev}) {label}: still running; its report will arrive when it finishes"));
    }
    for (id, prev, label) in &out.finished {
        lines.push(format!(
            "◐ {id} (was {prev}) {label} finished while nanopi was closed: report delivered"
        ));
    }
    for (prev, label, dir) in &out.lost {
        lines.push(format!(
            "✗ kept agent {prev} {label} was lost (process gone, no report; brief: {dir}/brief.md)"
        ));
    }
    if !out.tasks.is_empty() {
        let ids: Vec<String> = out.tasks.iter().map(|i| format!("#{i}")).collect();
        lines.push(format!("⏲ scheduled tasks restored: {}", ids.join(", ")));
    }
    if !out.tasks_skipped.is_empty() {
        let ids: Vec<String> = out.tasks_skipped.iter().map(|i| format!("#{i}")).collect();
        lines.push(format!(
            "⏲ not restored ({} pending is the limit): {}",
            crate::schedule::MAX_PENDING,
            ids.join(", ")
        ));
    }
    lines
}

/// Poll a re-attached agent every [`POLL`] until its report lands (then
/// [`deliver`]) or its process has been gone for [`GONE_GRACE`] without
/// one (then it is lost, noted in scrollback). Ends on `token`.
pub(in crate::mode::tui) fn spawn_poll(
    reg: std::sync::Arc<crate::agent_registry::AgentRegistry>,
    id: String,
    dir: std::path::PathBuf,
    pid: u32,
    session_id: String,
    token: tokio_util::sync::CancellationToken,
) {
    let start = read_detached(&dir).and_then(|d| d.proc_start);
    tokio::spawn(async move {
        let mut gone_at: Option<std::time::Instant> = None;
        loop {
            tokio::select! {
                _ = token.cancelled() => return,
                _ = tokio::time::sleep(POLL) => {}
            }
            if report_ready(&dir) {
                deliver(&reg, &id, &dir, &session_id);
                return;
            }
            if process_alive(pid, start) {
                gone_at = None;
                continue;
            }
            let since = *gone_at.get_or_insert_with(std::time::Instant::now);
            if since.elapsed() >= GONE_GRACE {
                if collected(&dir) {
                    return;
                }
                mark_collected(&dir, &session_id, "lost");
                let _ = crate::archive::set_agent_state(&dir, "interrupted");
                reg.finish_reattached(&id, crate::agent_registry::AgentState::Interrupted);
                crate::note!(
                    "✗ re-attached agent {id} was lost: its process ended without a report (brief: {})",
                    dir.join("brief.md").display()
                );
                return;
            }
        }
    });
}

/// Resume entry (startup resume and `/resume`): re-attach what the last
/// keep-quit left running and restore its scheduled tasks, then print
/// what happened. Earlier polls (previous session) are cancelled first.
pub(in crate::mode::tui) fn reattach_on_resume(
    term: &mut super::Term,
    app: &mut super::App,
    entries: &[crate::session::SessionEntry],
) -> anyhow::Result<()> {
    if let Some(t) = app.reattach_cancel.take() {
        t.cancel();
    }
    let Some((agents, tasks)) = last_keep_quit(entries) else {
        return Ok(());
    };
    let mut out = ReattachOutcome::default();
    if let Some(reg) = crate::agent_registry::global() {
        let token = tokio_util::sync::CancellationToken::new();
        for (id, dir, pid) in
            reattach_agents(&reg, &agents, &app.session_id, process_alive, &mut out)
        {
            spawn_poll(
                reg.clone(),
                id,
                dir,
                pid,
                app.session_id.clone(),
                token.clone(),
            );
        }
        app.reattach_cancel = Some(token);
    }
    restore_tasks(
        &app.schedule,
        &tasks,
        crate::background::unix_now(),
        std::time::Instant::now(),
        &mut out,
    );
    for line in outcome_lines(&out) {
        let color = if line.starts_with('✗') {
            ratatui::style::Color::Red
        } else {
            ratatui::style::Color::Yellow
        };
        super::goal_line(term, &line, color)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
