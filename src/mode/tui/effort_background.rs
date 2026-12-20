use super::*;

// ── /effort ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EffortCmd {
    Show,
    /// `None` = auto: send nothing, the model's own default.
    Set(Option<crate::agent::thinking::ThinkingLevel>),
}

pub(super) const EFFORT_USAGE: &str = "usage: /effort [low | medium | high | xhigh | max | auto]   (no argument: show the current effort)";

pub(super) fn parse_effort_args(arg: &str) -> Result<EffortCmd, String> {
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
pub(super) fn effort_label(level: Option<crate::agent::thinking::ThinkingLevel>) -> String {
    match level {
        None => "auto".into(),
        Some(crate::agent::thinking::ThinkingLevel::Minimal) => "minimal (= low)".into(),
        Some(l) => l.to_string(),
    }
}

/// Give a fresh TUI session its configured default, and record it so a
/// later resume is independent of changes to the global setting.
pub(super) fn seed_default_effort(
    agent: &mut Agent,
    default: Option<crate::agent::thinking::ThinkingLevel>,
) {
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
pub(super) async fn apply_effort(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    next: Option<crate::agent::thinking::ThinkingLevel>,
) -> Result<()> {
    let model = {
        let mut g = agent_slot.lock().await;
        let Some(a) = g.as_mut() else {
            return goal_line(
                term,
                "the agent is busy; try again when the turn ends",
                Color::Yellow,
            );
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
            Style::default()
                .fg(Color::Indexed(108))
                .add_modifier(Modifier::ITALIC),
        )]),
    )
}

// ── /personality ──────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PersonalityCmd {
    /// Bare `/personality`: show the current mode.
    Show,
    /// `/personality efficient|cautious`; `None` = off (clear).
    Set(Option<crate::personality::Personality>),
}

pub(super) const PERSONALITY_USAGE: &str = "usage: /personality [efficient | cautious | off]   (no argument: show the current personality)";

pub(super) fn parse_personality_args(arg: &str) -> Result<PersonalityCmd, String> {
    let a = arg.trim().to_ascii_lowercase();
    match a.as_str() {
        "" => Ok(PersonalityCmd::Show),
        "off" | "clear" | "default" | "none" => Ok(PersonalityCmd::Set(None)),
        other => {
            let p = crate::personality::Personality::parse(other)
                .ok_or_else(|| format!("unknown personality `{arg}`\n{PERSONALITY_USAGE}"))?;
            Ok(PersonalityCmd::Set(Some(p)))
        }
    }
}

/// Describe what a mode changes, for the command's show/set output.
/// Permissions and routing are named so the user sees what is NOT
/// touched (todo-0.19.1 #7 boundary).
pub(super) fn personality_description(p: crate::personality::Personality) -> &'static str {
    match p {
        crate::personality::Personality::Efficient => {
            "record results and blockers along the way; merge checks and run them once at the end"
        }
        crate::personality::Personality::Cautious => {
            "verifiable evidence at risk boundaries; verify scope and backups before writes/deletes (a backup is not authorization)"
        }
    }
}

/// Apply a `/personality` choice to the live agent: persist the switch
/// as a session entry (so resume restores it), update the agent, and
/// recompose the system prompt through the same `set_system_base` path
/// `/reload` and `/orchestrator` use. The agent must be idle — like
/// `/effort`, a turn in flight refuses, which also keeps the pinned
/// modes of already-dispatched agents untouched by construction.
pub(super) async fn apply_personality(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    next: Option<crate::personality::Personality>,
) -> Result<()> {
    let from = {
        let mut g = agent_slot.lock().await;
        let Some(a) = g.as_mut() else {
            return goal_line(
                term,
                "the agent is busy; try again when the turn ends",
                Color::Yellow,
            );
        };
        let from = a.personality;
        // Persisted so the choice survives /resume and restarts; a
        // failed append only means the choice is not restored later.
        let _ = crate::session::append_personality_change(&a.session_path, from, next);
        a.personality = next;
        from
    };
    // Recompose the prompt base in place, exactly like /reload: the
    // orchestrator-aware composer reads the agent's own fields. Also
    // re-pin the dispatch launch spec so agents dispatched from now on
    // get the new mode; already-running agents are untouched (their
    // briefs carry the mode they were dispatched with).
    {
        let mut g = agent_slot.lock().await;
        if let Some(a) = g.as_mut() {
            let base = orchestrator_aware_base_prompt(a, app.orchestrator);
            a.set_system_base(append_personality_to_base(&base, a.personality));
        }
        crate::tool::agent::update_launch_spec(|spec| spec.personality = next);
    }
    app.personality = next;
    let line = match next {
        None => match from {
            None => "personality: (unset — default behavior)".to_string(),
            Some(f) => format!("personality → unset (was {})", f.label()),
        },
        Some(p) => match from {
            Some(f) if f == p => format!("personality: {} (already set)", p.label()),
            _ => format!(
                "[personality → {} · {}]",
                p.label(),
                personality_description(p)
            ),
        },
    };
    insert_line(
        term,
        Line::from(vec![Span::styled(
            line,
            Style::default()
                .fg(Color::Indexed(108))
                .add_modifier(Modifier::ITALIC),
        )]),
    )?;
    dim_line(
        term,
        "  applies to this session's prompt and to agents dispatched from now on; \
         running agents keep the mode their brief pinned. Routing, permissions and \
         confirmations are unchanged.",
    )
}

/// The system-prompt base with the personality strategy section
/// appended. Absent (byte-identical base) when unset.
pub(super) fn append_personality_to_base(
    base: &str,
    personality: Option<crate::personality::Personality>,
) -> String {
    match personality {
        Some(p) => format!("{base}{}", crate::personality::system_prompt_section(p)),
        None => base.to_owned(),
    }
}

// ── /background ───────────────────────────────────────────────────────

/// What a session back from the background still owes its goal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GoalRestore {
    /// Triage the worker's last turn (it made this many tool calls).
    Triage(usize),
    /// Run this turn next.
    Prompt(String),
}

pub(super) const BACKGROUND_USAGE: &str = "usage: /background (hand the goal / loop to a background worker and quit; waits for running agents) · /background now (stop the agents and go at once) · /background cancel · /background list";

/// `/background now`: stop this run's live agents and describe them for
/// the worker — id and the brief that holds the task.
pub(super) fn stop_agents_for_handoff(reg: &crate::agent_registry::AgentRegistry) -> String {
    let live: Vec<_> = reg
        .snapshot()
        .into_iter()
        .filter(|e| !e.state.is_terminal())
        .collect();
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
pub(super) fn background_refusal(app: &App) -> Option<String> {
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
pub(super) async fn hand_off_to_background(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    needs_eval: bool,
    next_goal_prompt: Option<String>,
) -> Result<()> {
    app.background_pending = false;
    let Some(home) = crate::paths::nanopi_home() else {
        return goal_line(
            term,
            "◐ cannot locate the nanopi home directory",
            Color::Red,
        );
    };
    let (session_id, session_path, cwd, tokens) = {
        let g = agent_slot.lock().await;
        let Some(a) = g.as_ref() else {
            return goal_line(
                term,
                "◐ the session is busy; try /background again",
                Color::Red,
            );
        };
        (
            a.session_id.clone(),
            a.session_path.clone(),
            a.cwd.clone(),
            usage_tokens(&a.usage_total),
        )
    };
    let now = std::time::Instant::now();
    let goal_live = app.goal.as_ref().is_some_and(|g| g.paused.is_none());
    let mut next_goal_prompt = next_goal_prompt.or_else(|| {
        let g = app.goal.as_ref().filter(|_| goal_live && !needs_eval)?;
        g.retry_at.map(|_| {
            crate::goal::retry_prompt(&g.condition, g.last_reason.as_deref().unwrap_or(""))
        })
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
        goal: app
            .goal
            .as_ref()
            .map(|g| crate::background::GoalSnap::of(g, now, tokens)),
        goal_done: app
            .goal_done
            .as_ref()
            .map(crate::background::FinishedSnap::of),
        loop_: app
            .loop_state
            .as_ref()
            .map(|l| crate::background::LoopSnap::of(l, now)),
        needs_eval: needs_eval && goal_live,
        last_tool_calls: app.turn_tool_calls,
        next_goal_prompt,
        worker_turns: 0,
        log_path: crate::background::log_path_in(&home, &session_id),
    };
    if !st.has_work() {
        return goal_line(
            term,
            "◐ nothing left to run in the background",
            Color::Yellow,
        );
    }
    let started =
        crate::background::write_in(&home, &st).and_then(|()| crate::background::spawn_worker(&st));
    match started {
        Err(e) => {
            crate::background::remove_in(&home, &st.session_id);
            goal_line(
                term,
                &format!("◐ could not start the background worker: {e}"),
                Color::Red,
            )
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
                &format!(
                    "◐ working in the background — session {} · worker pid {pid}",
                    st.short_id()
                ),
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
pub(super) fn restore_from_background(
    term: &mut Term,
    app: &mut App,
    st: crate::background::BgState,
) -> Result<()> {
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
        st.next_goal_prompt
            .clone()
            .map(GoalRestore::Prompt)
            .or_else(|| {
                app.goal
                    .as_ref()
                    .filter(|g| g.retry_at.is_none())
                    .map(|g| GoalRestore::Prompt(g.turn_prompt()))
            })
    };
    goal_line(
        term,
        &format!(
            "◐ back from the background: {} after {} turn(s){}",
            st.status.as_str(),
            st.worker_turns,
            st.note
                .as_deref()
                .map(|n| format!(" — {n}"))
                .unwrap_or_default()
        ),
        Color::Magenta,
    )?;
    for l in goal_status_lines(app, now)
        .into_iter()
        .filter(|_| app.goal.is_some())
    {
        dim_line(term, &format!("  {l}"))?;
    }
    if app.loop_state.is_some() {
        for l in loop_status_lines(app, now) {
            dim_line(term, &format!("  {l}"))?;
        }
    }
    dim_line(
        term,
        &format!("  background log: {}", st.log_path.display()),
    )
}
