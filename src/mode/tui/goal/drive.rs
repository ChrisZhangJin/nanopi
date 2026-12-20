use crate::mode::tui::*;

pub(in crate::mode::tui) fn handle_loop_cmd(
    term: &mut Term,
    app: &mut App,
    cmd: crate::loops::LoopCmd,
) -> Result<()> {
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
                goal_line(
                    term,
                    &format!("⟳ loop stopped after {} iteration(s)", l.iterations),
                    Color::Magenta,
                )?;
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
pub(in crate::mode::tui) fn end_goal_and_loop(
    term: &mut Term,
    app: &mut App,
    why: &str,
) -> Result<()> {
    abort_goal_eval(app);
    app.goal_gen += 1;
    if app.goal_prep.take().is_some() {
        close_open_ask_user(app);
        goal_line(
            term,
            &format!("Goal alignment cancelled ({why})"),
            Color::Magenta,
        )?;
    }
    app.goal_kickoff = None;
    if let Some(g) = app.goal.take() {
        goal_line(
            term,
            &format!("Goal cleared ({why}): {}", g.condition),
            Color::Magenta,
        )?;
    }
    if app.loop_state.take().is_some() {
        let _ = crate::loops::take_wakeup();
        goal_line(term, &format!("⟳ loop stopped ({why})"), Color::Magenta)?;
    }
    app.loop_turn = false;
    // So do the report polls of agents re-attached on resume (Q2c).
    if let Some(t) = app.reattach_cancel.take() {
        t.cancel();
    }
    // Scheduled tasks belong to their conversation too.
    let n = app.schedule.cancel_all();
    if n > 0 {
        goal_line(
            term,
            &format!("⏲ {n} scheduled task(s) dropped ({why})"),
            Color::Magenta,
        )?;
    }
    app.schedule_turn = false;
    // A watch notice's dedup and undelivered notices belong to the old
    // conversation too (`/new`, `/resume`, fork).
    app.watch_turn = false;
    app.reset_watch();
    Ok(())
}

/// A loop iteration ended: schedule the next one, or end the loop.
pub(in crate::mode::tui) fn after_loop_iteration(
    term: &mut Term,
    app: &mut App,
    cancelled: bool,
    error: Option<&str>,
) -> Result<()> {
    // `stop_loop`, from any turn — an iteration, or the user asking for
    // it in chat.
    if let Some(reason) = crate::loops::take_stop_request() {
        app.loop_turn = false;
        let _ = crate::loops::take_wakeup();
        if let Some(l) = app.loop_state.take() {
            let why = reason.map(|r| format!(" — {r}")).unwrap_or_default();
            return goal_line(
                term,
                &format!(
                    "⟳ loop ended by the model after {} iteration(s){why}",
                    l.iterations
                ),
                Color::Magenta,
            );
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
        return goal_line(
            term,
            &format!("⟳ loop stopped: iteration {n} was interrupted"),
            Color::Magenta,
        );
    }
    if let Some(e) = error {
        dim_line(term, &format!("⟳ iteration {} failed: {e}", l.iterations))?;
    }
    match l.pace {
        crate::loops::Pace::Fixed(_) => {
            let left = l
                .next_fire
                .map(|t| t.saturating_duration_since(now))
                .unwrap_or_default();
            dim_line(
                term,
                &format!("⟳ next iteration in {}", crate::goal::format_duration(left)),
            )
        }
        crate::loops::Pace::SelfPaced => {
            let req = crate::loops::take_wakeup();
            if l.after_self_paced_iteration(req, now) {
                let left = l
                    .next_fire
                    .map(|t| t.saturating_duration_since(now))
                    .unwrap_or_default();
                let reason = l.last_reason.clone().unwrap_or_default();
                dim_line(
                    term,
                    &format!(
                        "⟳ next iteration in {} — {reason}",
                        crate::loops::human(std::time::Duration::from_secs(left.as_secs()))
                    ),
                )
            } else {
                let n = l.iterations;
                let reason = l.last_reason.clone();
                app.loop_state = None;
                let why = reason.map(|r| format!(" — {r}")).unwrap_or_default();
                goal_line(
                    term,
                    &format!("⟳ loop ended after {n} iteration(s){why}"),
                    Color::Magenta,
                )
            }
        }
    }
}

/// Automatic retries of one interactive user prompt after transient
/// provider errors.
pub(in crate::mode::tui) const MAX_TURN_RETRIES: u32 = 2;
/// Longest wait before an automatic turn retry.
pub(in crate::mode::tui) const TURN_RETRY_CAP: std::time::Duration =
    std::time::Duration::from_secs(60);
pub(in crate::mode::tui) const TURN_RETRY_NOTE_PREFIX: &str = "provider unavailable — retrying in ";
/// Sent as the retry turn. The failed turn already put the user's
/// message (and any finished tool rounds) into context, so the retry
/// continues from there instead of repeating the message.
pub(in crate::mode::tui) const TURN_RETRY_NUDGE: &str =
    "[The previous request failed with a temporary provider error and is being \
     retried automatically. Continue where you left off; if you had not started yet, respond to \
     my last message above.]";

/// A failed interactive turn waiting to be retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::mode::tui) struct TurnRetry {
    pub(in crate::mode::tui) at: std::time::Instant,
    /// 1-based number of this retry.
    pub(in crate::mode::tui) attempt: u32,
}

/// Whether a failed turn's error is worth retrying unattended: rate
/// limits, server errors, timeouts, network trouble, a model that is
/// temporarily unavailable. Not auth, billing, bad requests, context
/// overflow, hooks, local I/O, or a stuck tool loop.
pub(in crate::mode::tui) fn turn_error_is_transient(e: &str) -> bool {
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
pub(in crate::mode::tui) fn turn_retry_hint(e: &str) -> Option<std::time::Duration> {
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
pub(in crate::mode::tui) fn plan_turn_retry(
    e: &str,
    done: u32,
    now: std::time::Instant,
) -> Option<TurnRetry> {
    if done >= MAX_TURN_RETRIES || !turn_error_is_transient(e) {
        return None;
    }
    let attempt = done + 1;
    let d = turn_retry_hint(e)
        .unwrap_or_else(|| crate::goal::retry_delay(attempt))
        .min(TURN_RETRY_CAP);
    Some(TurnRetry {
        at: now + d,
        attempt,
    })
}

pub(in crate::mode::tui) fn turn_retry_note(r: &TurnRetry, now: std::time::Instant) -> String {
    let left = r.at.saturating_duration_since(now);
    let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
    format!("{TURN_RETRY_NOTE_PREFIX}{secs}s (Esc cancels)")
}

pub(in crate::mode::tui) fn is_turn_retry_note(n: &str) -> bool {
    n.starts_with(TURN_RETRY_NOTE_PREFIX)
}

pub(in crate::mode::tui) fn clear_turn_retry_note(app: &mut App) {
    if app.status_note.as_deref().is_some_and(is_turn_retry_note) {
        app.status_note = None;
    }
}

pub(in crate::mode::tui) fn cancel_turn_retry(app: &mut App) {
    app.turn_retry = None;
    clear_turn_retry_note(app);
}

/// A turn ended with a goal set: triage it, or retry / pause / clear on
/// a failure.
pub(in crate::mode::tui) async fn after_goal_turn(
    term: &mut Term,
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    cancelled: bool,
    error: Option<String>,
) -> Result<()> {
    use crate::goal::{classify_error, retry_delay, ErrorKind, MAX_RETRIES};
    let Some(g) = app.goal.as_mut() else {
        return Ok(());
    };
    if g.paused.is_some() {
        return Ok(());
    }
    if cancelled {
        g.paused = Some("the turn was interrupted".into());
        return goal_line(
            term,
            "◎ goal paused (turn interrupted) — send a message to resume, or /goal clear",
            Color::Yellow,
        );
    }
    if let Some(e) = error {
        match classify_error(&e) {
            ErrorKind::Fatal => {
                let c = g.condition.clone();
                app.goal = None;
                app.goal_gen += 1;
                goal_line(
                    term,
                    &format!("Goal cleared after an unrecoverable error: {e}"),
                    Color::Red,
                )?;
                return dim_line(
                    term,
                    &format!("  goal was: {c} — fix the cause, then run /goal again to continue"),
                );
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
                    &format!(
                        "◎ Goal still active — retrying in {} ({}/{MAX_RETRIES})",
                        crate::goal::format_duration(d),
                        g.retries
                    ),
                    Color::Yellow,
                );
            }
        }
    }
    // Background agents still running: their reports arrive as a new
    // turn, which is judged when it ends.
    let live = live_agents(crate::agent_registry::global().as_deref());
    if live > 0 {
        return dim_line(
            term,
            &format!(
                "◎ goal check deferred: {} still running",
                agents_phrase(live)
            ),
        );
    }
    spawn_goal_eval(app, agent_slot).await;
    Ok(())
}

pub(in crate::mode::tui) async fn spawn_goal_eval(
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) {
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
    let model = std::env::var("NANOPI_GOAL_MODEL")
        .ok()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or(model);
    let provider = session_provider(app, &base_url, &api_key, &model);
    let tool_calls = app.turn_tool_calls;
    app.goal_eval = Some(tokio::spawn(async move {
        let r = crate::goal::evaluate_with(
            provider.as_ref(),
            &condition,
            agreement.as_ref(),
            &transcript,
        )
        .await;
        (generation, tool_calls, blocked, r)
    }));
    app.status_note = Some("◎ checking the goal…".into());
}

/// Called on every tick. Returns the prompt of a turn to start: a goal
/// continuation or retry, or a loop iteration.
pub(in crate::mode::tui) async fn poll_goal_and_loop(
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
            let Ok((generation, tool_calls, blocked, result)) = task.await else {
                return Ok(None);
            };
            let Some(g) = app.goal.as_mut() else {
                return Ok(None);
            };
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
                    let reason = if eval.reason.is_empty() {
                        "(no reason given)".to_string()
                    } else {
                        eval.reason.clone()
                    };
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
                                goal_line(
                                    term,
                                    &format!("◎ Goal achieved: {}", g.condition),
                                    Color::Green,
                                )?;
                            } else {
                                goal_line(
                                    term,
                                    &format!("◎ Goal failed — judged impossible: {}", g.condition),
                                    Color::Red,
                                )?;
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
                            g.no_progress = if tool_calls == 0 {
                                g.no_progress + 1
                            } else {
                                0
                            };
                            if g.no_progress >= NO_PROGRESS_LIMIT {
                                g.paused = Some(format!(
                                    "{NO_PROGRESS_LIMIT} turns in a row without tool use"
                                ));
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
        || app.profile_editor.is_some()
        || app.account_panel.is_some()
        || app.profile_picker.is_some()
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
            goal_line(
                term,
                &format!("⟳ loop expired after 7 days ({n} iterations)"),
                Color::Magenta,
            )?;
            Ok(None)
        }
        LoopPoll::Nothing => Ok(None),
    }
}

/// The next scheduled task's user message, if one is due and the user
/// is not writing (a draft or a key within the last few seconds holds
/// it, like agent reports: [`App::hold_unsolicited`]). Marks the turn
/// as a scheduled one, which runs unattended.
pub(in crate::mode::tui) fn take_due_scheduled(
    app: &mut App,
    now: std::time::Instant,
) -> Option<String> {
    if app.hold_unsolicited(now) {
        return None;
    }
    let t = app.schedule.take_due(now)?;
    app.schedule_turn = true;
    Some(crate::schedule::fire_prompt(&t, now))
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::mode::tui) enum LoopPoll {
    Nothing,
    /// The loop ran out its seven days after this many iterations.
    Expired(u32),
    Fire(String),
}

/// The `/loop` part of the idle tick: expire it, or fire an iteration
/// that is due — unless the user is writing ([`App::hold_unsolicited`]),
/// in which case it stays due and fires once the editor is quiet.
pub(in crate::mode::tui) fn poll_loop(
    app: &mut App,
    now: std::time::Instant,
    want_tool: bool,
) -> LoopPoll {
    let hold = app.hold_unsolicited(now);
    let Some(l) = app.loop_state.as_mut() else {
        return LoopPoll::Nothing;
    };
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
pub(in crate::mode::tui) fn sync_wakeup_tool(
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    pace: Option<crate::loops::Pace>,
) {
    if pace.is_none() && !app.wakeup_tool_on {
        return;
    }
    let Ok(mut guard) = agent_slot.try_lock() else {
        return;
    };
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
pub(in crate::mode::tui) fn poll_agent_timelines(
    app: &mut App,
    snapshot: &[crate::agent_registry::AgentEntry],
) {
    let visible: std::collections::HashSet<String> = app
        .agents_view
        .agents()
        .iter()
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
        p.view.tool_expect = snapshot
            .iter()
            .any(|e| e.id == p.view.id && !e.state.is_terminal())
            .then(|| app.watchdog.expect_line(&p.view.id))
            .flatten();
    }
}

/// Called on every tick: run the deterministic watchdog scan
/// (`watchdog::scan`) and queue its lines; they are printed only when idle,
/// so a report never cuts into a streaming reply. Only warnings reach the
/// scrollback, and each warning's first report also goes to the
/// orchestrator's outbox through the registry; info findings are shown on
/// the agent's strip row and panel instead (`poll_agent_timelines`).
pub(in crate::mode::tui) fn poll_watchdog(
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
    let snap = crate::agent_registry::global()
        .map(|r| r.snapshot())
        .unwrap_or_default();
    let idle_secs = std::env::var("NANOPI_STREAM_IDLE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok());
    // A line still waiting for an idle prompt belongs to an agent that may
    // have ended meanwhile: its old notice is dropped, not printed late.
    crate::watchdog::drop_ended_lines(&mut app.agent_watch_lines, &snap);
    let scanned_before = app.watchdog.scan_at();
    let now = std::time::Instant::now();
    let out = crate::watchdog::scan(&mut app.watchdog, &snap, now, idle_secs);
    // The strip's watchdog row shows the newest result, or a heartbeat
    // after a real scan that found nothing. Display only: the lines below
    // and the orchestrator notes are unchanged.
    if !snap
        .iter()
        .any(|e| e.state == crate::agent_registry::AgentState::Running)
    {
        // Nothing running: the row hides, and a later run starts afresh.
        *app.agents_view.watch_mut() = Default::default();
    } else if app.watchdog.scan_at() != scanned_before {
        let checked = snap
            .iter()
            .filter(|e| e.state == crate::agent_registry::AgentState::Running)
            .count();
        let clock = chrono::Local::now().format("%H:%M").to_string();
        let (info, active) = (app.watchdog.first_info(), app.watchdog.has_findings());
        app.agents_view
            .watch_mut()
            .record(&out.lines, info, active, checked, now, &clock);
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
