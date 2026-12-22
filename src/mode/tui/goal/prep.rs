use crate::mode::tui::*;

mod interview;

// ── /goal's preflight alignment interview ───────────────────────────
//
// `/goal <condition>` no longer starts on the condition alone. The
// condition goes through a short, read-only alignment interview
// (`interview::run_interview`) whose answers become a goal agreement:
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
pub(in crate::mode::tui) struct GoalPrep {
    pub(in crate::mode::tui) condition: String,
    /// Text that came with the command (an inline `/goal` line): it goes
    /// out with the kickoff, once confirmed — never before.
    pub(in crate::mode::tui) preamble: String,
    /// The goal this one replaces, restored if the interview is
    /// cancelled. Taken out of `app.goal` meanwhile, so none of it can
    /// drive a turn during the interview.
    pub(in crate::mode::tui) previous: Option<crate::goal::Goal>,
    /// What the conversation already settled when the interview began
    /// (the check it names, the area it is about), so those are not
    /// asked about. Read once, here: the conversation goes on changing
    /// and a mid-interview read would be another moving part.
    pub(in crate::mode::tui) scout: crate::goal::Scout,
    pub(in crate::mode::tui) tx: tokio::sync::mpsc::UnboundedSender<crate::goal::InterviewEvent>,
    pub(in crate::mode::tui) rx: tokio::sync::mpsc::UnboundedReceiver<crate::goal::InterviewEvent>,
}

/// What one tick of the interview did: lines for scrollback, and the
/// kickoff prompt once the goal may start.
#[derive(Default)]
pub(in crate::mode::tui) struct GoalPrepTick {
    pub(in crate::mode::tui) lines: Vec<(String, Color)>,
    pub(in crate::mode::tui) kickoff: Option<String>,
}

pub(in crate::mode::tui) fn prep_color(line: &str) -> Color {
    if line.starts_with('◎') {
        Color::Magenta
    } else {
        Color::DarkGray
    }
}

/// The state half of starting the interview: moves the current goal out
/// of the way (remembered for cancel) and opens the event channel. The
/// caller then spawns `interview::run_interview` on it.
pub(in crate::mode::tui) fn begin_goal_prep(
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
    app.goal_prep = Some(GoalPrep {
        condition: condition.clone(),
        preamble,
        previous,
        scout,
        tx,
        rx,
    });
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
            format!(
                "  it replaces the goal <{}>: that goal waits, and resumes if you cancel",
                g.condition
            ),
            Color::DarkGray,
        ));
    }
    lines
}

/// Answer the open `ask_user` overlay as cancelled. Only the interview
/// path calls this, and only when the interview itself is going away;
/// on a model's question it is a cancelled answer, which the tool
/// already reports as such.
pub(in crate::mode::tui) fn close_open_ask_user(app: &mut App) -> bool {
    match app.ask_user.take() {
        Some(p) => {
            p.request
                .answer(crate::tool::ask_user::AskUserReply::Cancelled);
            true
        }
        None => false,
    }
}

/// The state half of [`poll_goal_prep`]: drain what the interview
/// reported, and — on a confirmation only — install the goal and hand
/// back its kickoff prompt.
pub(in crate::mode::tui) fn goal_prep_tick(app: &mut App, idle: bool) -> GoalPrepTick {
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
    let Some(prep) = app.goal_prep.take() else {
        return out;
    };
    use crate::goal::InterviewOutcome;
    match outcome {
        InterviewOutcome::Confirmed(a) => {
            app.goal_gen += 1;
            let mut g = crate::goal::Goal::new(
                prep.condition.clone(),
                usage_tokens(&app.usage),
                app.goal_gen,
            );
            g.agreement = Some(a.clone());
            app.goal = Some(g);
            out.lines
                .push((format!("◎ goal set: {}", prep.condition), Color::Green));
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
            out.lines
                .push((format!("◎ goal not started — {why}"), Color::Yellow));
            out.lines
                .extend(restore_previous_goal(app, prep.previous, &prep.condition));
        }
        InterviewOutcome::Unavailable(e) => {
            out.lines.push((
                format!("◎ goal not started — the alignment interview needs an interactive session: {e}"),
                Color::Yellow,
            ));
            out.lines
                .extend(restore_previous_goal(app, prep.previous, &prep.condition));
        }
    }
    out
}

/// Put back the goal an interview was replacing.
pub(in crate::mode::tui) fn restore_previous_goal(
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
    let mut out = vec![(
        format!("  the previous goal is still set: {condition}"),
        Color::Magenta,
    )];
    out.push(if paused {
        (
            "  it stays paused — send a message to resume, or /goal clear".into(),
            Color::DarkGray,
        )
    } else {
        (
            "  it is set again — send a message to continue it, or /goal clear".into(),
            Color::DarkGray,
        )
    });
    out
}

/// Print what an interview step produced.
pub(in crate::mode::tui) fn print_prep_lines(
    term: &mut Term,
    lines: Vec<(String, Color)>,
) -> Result<()> {
    for (l, c) in lines {
        goal_line(term, &l, c)?;
    }
    Ok(())
}

/// What the conversation already settled, read off the agent's context
/// without blocking the tick. Read-only; an empty scout when the agent
/// is busy or absent, which only means the interview asks more.
pub(in crate::mode::tui) fn goal_scout(
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) -> crate::goal::Scout {
    let Ok(guard) = agent_slot.try_lock() else {
        return crate::goal::Scout::default();
    };
    match guard.as_ref() {
        Some(a) => crate::goal::scout_conversation(&a.context, 12),
        None => crate::goal::Scout::default(),
    }
}

/// Start the interview task for the prep just begun. From that moment
/// the user is at the keyboard, so a stale "unattended" flag from a
/// goal turn must not refuse every question.
///
/// The interview's clarify call runs on the session's provider (the
/// same endpoint and model the goal turns will run on, honouring
/// `NANOPI_GOAL_MODEL`); without a live agent there is none, and the
/// interview falls back to its static question set.
pub(in crate::mode::tui) fn spawn_goal_interview(
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) {
    let Some(p) = app.goal_prep.as_ref() else {
        return;
    };
    app.ask_user_tool.set_unattended(false);
    let tool = app.ask_user_tool.clone();
    let condition = p.condition.clone();
    let cwd = app.cwd.clone();
    let scout = p.scout.clone();
    let tx = p.tx.clone();
    let slot = agent_slot.clone();
    // Everything the provider build needs from `app`, copied out: the
    // spawned task must not borrow the TUI.
    let cfg_provider = app.cfg_provider.clone();
    let api_kind = app.api_kind;
    let account_id = app.account_id.clone();
    let inline_think_tags = app.inline_think_tags;
    tokio::spawn(async move {
        // Built inside the task off the live agent, so a busy slot
        // cannot block the command handler.
        let provider: Option<Box<dyn crate::agent::loop_::Provider>> = {
            let guard = slot.lock().await;
            match guard.as_ref() {
                Some(a) => {
                    let model = std::env::var("NANOPI_GOAL_MODEL")
                        .ok()
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or_else(|| a.model.clone());
                    Some(build_interview_provider(
                        api_kind,
                        &a.base_url,
                        &a.api_key,
                        &model,
                        cfg_provider.as_deref(),
                        &account_id,
                        inline_think_tags,
                    ))
                }
                None => None,
            }
        };
        // The TUI's own loop: driven by open branches, not a fixed
        // round count (see `interview`).
        interview::run_interview(tool, condition, cwd, scout, provider.as_deref(), tx).await;
    });
}

/// The provider one interview clarify call runs on: the session's
/// endpoint and model, built without borrowing the `App`, wrapped in
/// the same latency recorder the goal evaluator uses.
fn build_interview_provider(
    api_kind: Option<crate::provider::ApiKind>,
    base_url: &str,
    api_key: &str,
    model: &str,
    cfg_provider: Option<&str>,
    account_id: &str,
    inline_think_tags: Option<bool>,
) -> Box<dyn crate::agent::loop_::Provider> {
    let vendor = crate::vendor::pick_vendor(cfg_provider, Some(base_url), model);
    let prompt_cache =
        crate::account::prompt_cache_override(crate::paths::nanopi_home().as_deref(), account_id);
    let provider = crate::provider::build(
        api_kind,
        base_url,
        api_key,
        model,
        Some(vendor),
        inline_think_tags,
        prompt_cache,
        crate::account::vision_override(crate::paths::nanopi_home().as_deref(), account_id, model),
    );
    crate::provider::latency::wrap(provider, crate::paths::nanopi_home(), &account_id, model)
}

/// Called on every tick; prints what the interview reported and hands
/// back the kickoff prompt once the agreement was confirmed.
pub(in crate::mode::tui) fn poll_goal_prep(
    term: &mut Term,
    app: &mut App,
    idle: bool,
) -> Result<Option<String>> {
    let tick = goal_prep_tick(app, idle);
    print_prep_lines(term, tick.lines)?;
    Ok(tick.kickoff)
}

/// `/goal …`. Returns the prompt of a turn to start, if any.
pub(in crate::mode::tui) fn handle_goal_cmd(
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
                goal_line(
                    term,
                    &format!("Goal alignment cancelled: {}", p.condition),
                    Color::Magenta,
                )?;
            }
            match app.goal.take() {
                Some(g) => goal_line(
                    term,
                    &format!("Goal cleared: {}", g.condition),
                    Color::Magenta,
                )?,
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
            spawn_goal_interview(app, agent_slot);
            Ok(None)
        }
    }
}

/// Run a `/schedule` command; the lines to print. Pure so it can be tested.
pub(in crate::mode::tui) fn schedule_cmd_lines(
    app: &App,
    cmd: crate::schedule::ScheduleCmd,
    now: std::time::Instant,
) -> Vec<String> {
    use crate::schedule::{CancelTarget, ScheduleCmd};
    match cmd {
        ScheduleCmd::List => crate::schedule::status_lines(&app.schedule.pending(), now),
        ScheduleCmd::Cancel(CancelTarget::All) => match app.schedule.cancel_all() {
            0 => vec!["No scheduled tasks.".into()],
            n => vec![format!("⏲ cancelled {n} scheduled task(s)")],
        },
        ScheduleCmd::Cancel(CancelTarget::Id(id)) => match app.schedule.cancel(id) {
            Some(t) => vec![format!(
                "⏲ cancelled #{}: {}",
                t.id,
                t.task.split_whitespace().collect::<Vec<_>>().join(" ")
            )],
            None => vec![format!("No scheduled task #{id} (see /schedule)")],
        },
    }
}
