//! The TUI's `/goal` alignment interview, driven by what is still open
//! rather than by a fixed number of rounds.
//!
//! Each round asks only the branches that would still change how the
//! work is done or what counts as done (`crate::goal::opening_questions`
//! drafts them from the condition, the scouting and every answer so
//! far). Answered branches are never asked again. The summary and the
//! start confirmation come only once nothing is open — there is no
//! preset round count.
//!
//! A runaway guard remains: after [`SAFETY_ROUNDS`] question rounds
//! with branches still open, the interview stops and *tells the user*,
//! who picks: keep clarifying, summarize now (the open branches are
//! written into the agreement as left open), or cancel. Nothing is cut
//! off silently.
//!
//! The start confirmation is `crate::goal::confirm_question`
//! (`allow_other: false`): only its explicit "start" option starts the
//! goal. Free text, an empty answer or anything else is not a start
//! and not a safety authorization — the confirmation is asked again.

use std::collections::BTreeMap;

use crate::agent::loop_::Provider;
use crate::goal::{Answers, InterviewEvent, InterviewOutcome, Scout};
use crate::tool::ask_user;
use tokio::sync::mpsc;

/// Question rounds with branches still open before the user is asked
/// whether to go on. Far above what a real goal needs (the old fixed
/// limit was 4); it only stops a clarifier that never converges.
pub(in crate::mode::tui) const SAFETY_ROUNDS: usize = 12;

/// The id of the question asked when [`SAFETY_ROUNDS`] is reached.
pub(in crate::mode::tui) const SAFETY_QUESTION_ID: &str = "keep_clarifying";

fn option(id: &str, label: &str, description: &str) -> ask_user::AskOption {
    ask_user::AskOption {
        id: id.into(),
        label: label.into(),
        description: Some(description.into()),
        preview: None,
    }
}

async fn ask(
    tool: &ask_user::AskUserTool,
    qs: &[ask_user::Question],
) -> Result<Option<Answers>, String> {
    let args =
        serde_json::json!({ "questions": qs.iter().map(|q| q.to_json()).collect::<Vec<_>>() });
    match tool.ask(&args).await? {
        ask_user::AskUserReply::Cancelled => Ok(None),
        ask_user::AskUserReply::Answered(a) => Ok(Some(a)),
    }
}

/// An answer that actually settles its branch: an option picked, or
/// the user's own words. An empty answer leaves the branch open.
fn settles(a: &ask_user::Answer) -> bool {
    !a.selected.is_empty() || a.other.as_deref().is_some_and(|o| !o.trim().is_empty())
}

/// The safety-limit question: the user decides, never the limit.
/// `allow_other: false` — this is a control choice, not a requirement.
pub(in crate::mode::tui) fn safety_question(
    rounds: usize,
    open: &[ask_user::Question],
) -> ask_user::Question {
    let titles: Vec<&str> = open.iter().map(|q| q.title.as_str()).collect();
    ask_user::Question {
        id: SAFETY_QUESTION_ID.into(),
        title: "Keep going?".into(),
        question: format!(
            "{rounds} clarification rounds so far and these branches are still open: {}. \
             Keep clarifying, summarize now with them left open, or cancel?",
            titles.join(", ")
        ),
        multi_select: false,
        options: vec![
            option(
                "continue",
                "Keep clarifying",
                "ask the open branches; you are asked again after another round limit",
            ),
            option(
                "summarize",
                "Summarize now",
                "show the agreement with these branches marked as left open, then confirm",
            ),
            option("cancel", "Cancel", "nothing runs and the goal is not set"),
        ],
        recommended: vec!["continue".into()],
        allow_other: false,
    }
}

/// What one confirmation answer means. Only the explicit "start" option
/// starts; free text or nothing is never read as consent.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::mode::tui) enum ConfirmChoice {
    Start,
    Adjust,
    Cancel,
    /// No option chosen (or only free text): ask the confirmation again.
    Unclear,
}

pub(in crate::mode::tui) fn confirm_choice(answers: &Answers) -> ConfirmChoice {
    let Some(a) = answers.get("confirm") else {
        return ConfirmChoice::Unclear;
    };
    match a.selected.as_slice() {
        [one] if one == "start" => ConfirmChoice::Start,
        [one] if one == "adjust" => ConfirmChoice::Adjust,
        [one] if one == "cancel" => ConfirmChoice::Cancel,
        _ => ConfirmChoice::Unclear,
    }
}

/// The interview. Same contract as `crate::goal::run_interview` (events
/// on `tx`, a `Done` at the end), without its fixed round limit.
pub(in crate::mode::tui) async fn run_interview(
    tool: ask_user::AskUserTool,
    condition: String,
    cwd: std::path::PathBuf,
    conversation: Scout,
    provider: Option<&dyn Provider>,
    tx: mpsc::UnboundedSender<InterviewEvent>,
) {
    let send = |e: InterviewEvent| {
        let _ = tx.send(e);
    };
    let done = |o: InterviewOutcome| send(InterviewEvent::Done(o));
    let scouted = Scout::merge(crate::goal::scout(&cwd), conversation);
    let mut head = vec![format!(
        "◎ aligning the goal (read-only, nothing runs yet): {condition}"
    )];
    head.extend(scouted.facts.iter().map(|f| format!("  · {f}")));
    send(InterviewEvent::Lines(head));

    let mut settled = Answers::new();
    // Every question asked, by id, so "adjust" can show them again with
    // the user's answers preselected.
    let mut asked: BTreeMap<String, ask_user::Question> = BTreeMap::new();
    // Question rounds since the start or since the user chose to go on.
    let mut rounds = 0usize;
    let mut total_rounds = 0usize;
    let mut left_open: Vec<String> = Vec::new();
    // Set by "adjust": the next round re-asks these instead of drafting.
    let mut revisit: Option<Vec<ask_user::Question>> = None;

    loop {
        let mut qs = match revisit.take() {
            Some(qs) => qs,
            None => {
                let mut qs =
                    crate::goal::opening_questions(&condition, &scouted, Some(&settled), provider)
                        .await;
                // Already answered: confirmed content is never asked again,
                // whatever the drafter came up with.
                qs.retain(|q| !settled.contains_key(&q.id));
                qs
            }
        };

        if !qs.is_empty() && rounds >= SAFETY_ROUNDS {
            send(InterviewEvent::Lines(vec![format!(
                "◎ safety limit: {total_rounds} clarification rounds and {} branch(es) still open — your call",
                qs.len()
            )]));
            let pick = match ask(&tool, &[safety_question(total_rounds, &qs)]).await {
                Err(e) => return done(InterviewOutcome::Unavailable(e)),
                Ok(None) => {
                    return done(InterviewOutcome::Cancelled(
                        "cancelled at the clarification limit: nothing ran".into(),
                    ))
                }
                Ok(Some(a)) => a
                    .get(SAFETY_QUESTION_ID)
                    .and_then(|x| x.selected.first().cloned())
                    .unwrap_or_default(),
            };
            match pick.as_str() {
                "cancel" => {
                    return done(InterviewOutcome::Cancelled(
                        "cancelled at the clarification limit: nothing ran".into(),
                    ))
                }
                "summarize" => {
                    left_open = qs.iter().map(|q| q.question.clone()).collect();
                    qs.clear();
                }
                // "continue" (or no clear pick: keep asking rather than
                // deciding for the user).
                _ => rounds = 0,
            }
        }

        if !qs.is_empty() {
            rounds += 1;
            total_rounds += 1;
            let answers = match ask(&tool, &qs).await {
                Err(e) => return done(InterviewOutcome::Unavailable(e)),
                Ok(None) => {
                    return done(InterviewOutcome::Cancelled(
                        "the alignment questions were cancelled".into(),
                    ))
                }
                Ok(Some(a)) => a,
            };
            for q in qs {
                asked.insert(q.id.clone(), q);
            }
            for (id, a) in answers {
                if settles(&a) {
                    settled.insert(id, a);
                }
            }
            // Next round: whatever these answers opened (or left open).
            continue;
        }

        // Nothing open: the summary, then the one question that starts.
        let mut agreement = crate::goal::agreement_from(&condition, &scouted, &settled);
        for q in &left_open {
            agreement
                .assumptions
                .push(format!("left open at your choice (not clarified): {q}"));
        }
        send(InterviewEvent::Lines(agreement.lines()));
        let confirm = crate::goal::confirm_question(&agreement);
        let answers = match ask(&tool, &[confirm]).await {
            Err(e) => return done(InterviewOutcome::Unavailable(e)),
            Ok(None) => {
                return done(InterviewOutcome::Cancelled(
                    "cancelled before confirming: nothing ran".into(),
                ))
            }
            Ok(Some(a)) => a,
        };
        match confirm_choice(&answers) {
            ConfirmChoice::Start => return done(InterviewOutcome::Confirmed(agreement)),
            ConfirmChoice::Cancel => {
                return done(InterviewOutcome::Cancelled(
                    "cancelled at the confirmation: nothing ran".into(),
                ))
            }
            ConfirmChoice::Adjust => {
                left_open.clear();
                rounds = 0;
                if asked.is_empty() {
                    // Nothing was asked: draft from scratch, ignoring
                    // nothing the user said (there is nothing yet).
                    let qs =
                        crate::goal::opening_questions(&condition, &scouted, None, provider).await;
                    revisit = (!qs.is_empty()).then_some(qs);
                } else {
                    revisit = Some(
                        asked
                            .values()
                            .cloned()
                            .map(|mut q| {
                                if let Some(a) = settled.get(&q.id) {
                                    if !a.selected.is_empty() {
                                        q.recommended = a.selected.clone();
                                    }
                                }
                                q
                            })
                            .take(ask_user::MAX_QUESTIONS)
                            .collect(),
                    );
                }
            }
            ConfirmChoice::Unclear => {
                send(InterviewEvent::Lines(vec![
                    "  not started: only the Confirm option starts the goal — free text is not a confirmation"
                        .into(),
                ]));
            }
        }
    }
}

#[cfg(test)]
mod tests;
