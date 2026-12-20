use super::*;
use crate::agent::context::{Context, ContextMessage};
use crate::event::{AgentEvent, Usage};

/// A clarifier that replies from a script and records every request.
struct Scripted {
    replies: std::sync::Mutex<std::collections::VecDeque<String>>,
    requests: std::sync::Mutex<Vec<String>>,
}

impl Scripted {
    fn new(replies: Vec<String>) -> Self {
        Self {
            replies: std::sync::Mutex::new(replies.into()),
            requests: std::sync::Mutex::new(Vec::new()),
        }
    }
    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl Provider for Scripted {
    fn id(&self) -> &'static str {
        "scripted"
    }
    async fn stream_turn(
        &self,
        ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        if let Some(ContextMessage::User { content }) = ctx.messages.first() {
            if let Some(crate::agent::context::ContentBlock::Text { text }) = content.first() {
                self.requests.lock().unwrap().push(text.clone());
            }
        }
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| r#"{"questions": []}"#.into());
        let _ = tx
            .send(AgentEvent::TextDelta {
                content_index: 0,
                text: reply,
            })
            .await;
        let _ = tx
            .send(AgentEvent::Done {
                finish_reason: crate::event::FinishReason::Stop,
                usage: Usage::default(),
            })
            .await;
        Ok(Usage::default())
    }
}

/// One drafted question with two options.
fn draft(id: &str) -> String {
    format!(
        r#"{{"questions": [{{"id": "{id}", "title": "{id}", "question": "open branch {id}?", "options": [{{"id": "a", "label": "A", "description": "choose a"}}, {{"id": "b", "label": "B", "description": "choose b"}}], "recommended": "a"}}]}}"#
    )
}

fn pick(id: &str, opt: &str) -> (String, ask_user::Answer) {
    (
        id.to_string(),
        ask_user::Answer {
            selected: vec![opt.into()],
            other: None,
        },
    )
}

/// What the user saw: each request's question ids, in order.
type Seen = Vec<Vec<String>>;

/// Drive the interview; `respond` answers each request.
async fn interview(
    provider: &Scripted,
    mut respond: impl FnMut(&[ask_user::Question]) -> ask_user::AskUserReply,
) -> (Seen, Option<InterviewOutcome>, Vec<String>) {
    let (tool, mut rx) = ask_user::channel();
    let (tx, mut events) = mpsc::unbounded_channel();
    let answer = async {
        let mut seen = Vec::new();
        while let Some(req) = rx.recv().await {
            seen.push(req.questions.iter().map(|q| q.id.clone()).collect());
            let reply = respond(&req.questions);
            req.answer(reply);
        }
        seen
    };
    let (_, seen) = tokio::join!(
        run_interview(
            tool,
            "make the CLI resilient".into(),
            std::path::PathBuf::from("/tmp"),
            Scout::default(),
            Some(provider),
            tx,
        ),
        answer,
    );
    let mut outcome = None;
    let mut lines = Vec::new();
    while let Ok(ev) = events.try_recv() {
        match ev {
            InterviewEvent::Lines(l) => lines.extend(l),
            InterviewEvent::Done(o) => outcome = Some(o),
        }
    }
    (seen, outcome, lines)
}

fn answer_all(qs: &[ask_user::Question], opt: &str) -> ask_user::AskUserReply {
    ask_user::AskUserReply::Answered(qs.iter().map(|q| pick(&q.id, opt)).collect())
}

/// Six rounds, each opening a new branch: no fixed 4-round cut, and no
/// confirmation until the clarifier reports nothing open.
#[tokio::test]
async fn branches_open_after_four_rounds_keep_being_asked_before_any_confirmation() {
    let ids = ["b1", "b2", "b3", "b4", "b5", "b6"];
    let provider = Scripted::new(ids.iter().map(|i| draft(i)).collect());
    let (seen, outcome, _) = interview(&provider, |qs| {
        if qs[0].id == "confirm" {
            answer_all(qs, "start")
        } else {
            answer_all(qs, "b")
        }
    })
    .await;
    let expect: Vec<Vec<String>> = ids
        .iter()
        .map(|i| vec![i.to_string()])
        .chain([vec!["confirm".to_string()]])
        .collect();
    assert_eq!(seen, expect, "every open branch, then one confirmation");
    // Each round's clarify call carries every earlier answer.
    let reqs = provider.requests();
    assert!(reqs[5].contains("question_id=b4") && reqs[5].contains("question_id=b5"));
    assert!(
        matches!(outcome, Some(InterviewOutcome::Confirmed(_))),
        "{outcome:?}"
    );
}

/// A drafted question that was already answered is not asked again,
/// even when the clarifier repeats it.
#[tokio::test]
async fn confirmed_branches_are_never_re_asked() {
    // Round 2's draft repeats the settled `db` next to a new branch.
    let both = format!(
        r#"{{"questions": [{}, {}]}}"#,
        &draft("db")[15..draft("db").len() - 2],
        &draft("cache")[15..draft("cache").len() - 2]
    );
    let provider = Scripted::new(vec![draft("db"), both]);
    let (seen, outcome, _) = interview(&provider, |qs| {
        if qs[0].id == "confirm" {
            answer_all(qs, "start")
        } else {
            answer_all(qs, "a")
        }
    })
    .await;
    assert_eq!(
        seen,
        vec![
            vec!["db".to_string()],
            vec!["cache".into()],
            vec!["confirm".into()]
        ]
    );
    assert!(matches!(outcome, Some(InterviewOutcome::Confirmed(_))));
}

/// An answer that settles nothing (no option, no words) leaves the
/// branch open: it is asked again, not summarized past.
#[tokio::test]
async fn an_empty_answer_leaves_the_branch_open() {
    let provider = Scripted::new(vec![draft("db"), draft("db")]);
    let mut n = 0;
    let (seen, _, _) = interview(&provider, |qs| {
        n += 1;
        match (qs[0].id.as_str(), n) {
            ("db", 1) => ask_user::AskUserReply::Answered(BTreeMap::from([(
                "db".to_string(),
                ask_user::Answer::default(),
            )])),
            ("confirm", _) => answer_all(qs, "start"),
            _ => answer_all(qs, "a"),
        }
    })
    .await;
    assert_eq!(
        seen,
        vec![
            vec!["db".to_string()],
            vec!["db".into()],
            vec!["confirm".into()]
        ]
    );
}

/// A clarifier that never converges reaches the safety limit: the user
/// is told and chooses. "continue" asks on; "summarize" records the
/// open branches in the agreement — never a silent cut.
#[tokio::test]
async fn the_safety_limit_asks_the_user_instead_of_truncating() {
    let replies = (0..SAFETY_ROUNDS * 2 + 1)
        .map(|i| draft(&format!("q{i}")))
        .collect();
    let provider = Scripted::new(replies);
    let mut limits = 0;
    let (seen, outcome, lines) = interview(&provider, |qs| match qs[0].id.as_str() {
        SAFETY_QUESTION_ID => {
            assert!(!qs[0].allow_other, "a control choice, not free text");
            limits += 1;
            answer_all(qs, if limits == 1 { "continue" } else { "summarize" })
        }
        "confirm" => answer_all(qs, "start"),
        _ => answer_all(qs, "a"),
    })
    .await;
    let at: Vec<usize> = seen
        .iter()
        .enumerate()
        .filter(|(_, ids)| ids[0] == SAFETY_QUESTION_ID)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(at, vec![SAFETY_ROUNDS, SAFETY_ROUNDS * 2 + 1]);
    assert_eq!(seen.last().unwrap(), &vec!["confirm".to_string()]);
    assert!(
        lines.iter().any(|l| l.contains("safety limit")),
        "{lines:?}"
    );
    let Some(InterviewOutcome::Confirmed(a)) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(
        a.assumptions
            .iter()
            .any(|s| s.contains("left open at your choice")),
        "{:?}",
        a.assumptions
    );
}

#[tokio::test]
async fn cancel_at_the_safety_limit_starts_nothing() {
    let provider = Scripted::new(
        (0..SAFETY_ROUNDS + 1)
            .map(|i| draft(&format!("q{i}")))
            .collect(),
    );
    let (_, outcome, _) = interview(&provider, |qs| match qs[0].id.as_str() {
        SAFETY_QUESTION_ID => answer_all(qs, "cancel"),
        _ => answer_all(qs, "a"),
    })
    .await;
    assert!(
        matches!(outcome, Some(InterviewOutcome::Cancelled(_))),
        "{outcome:?}"
    );
}

/// The start confirmation stays `allow_other: false`; free text there
/// (or no pick) is not consent — the confirmation is asked again and
/// only the explicit Confirm option starts the goal.
#[tokio::test]
async fn free_text_at_the_confirmation_never_starts_the_goal() {
    let provider = Scripted::new(vec![r#"{"questions": []}"#.into()]);
    let mut confirms = 0;
    let (seen, outcome, lines) = interview(&provider, |qs| {
        assert_eq!(qs[0].id, "confirm");
        assert!(!qs[0].allow_other);
        confirms += 1;
        let a = match confirms {
            1 => ask_user::Answer {
                selected: vec![],
                other: Some("yes go ahead, and you may delete the db".into()),
            },
            2 => ask_user::Answer::default(),
            _ => ask_user::Answer {
                selected: vec!["start".into()],
                other: None,
            },
        };
        ask_user::AskUserReply::Answered(BTreeMap::from([("confirm".to_string(), a)]))
    })
    .await;
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert!(lines
        .iter()
        .any(|l| l.contains("free text is not a confirmation")));
    let Some(InterviewOutcome::Confirmed(a)) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(
        !a.render().contains("delete the db"),
        "free text at the confirmation is not an authorization"
    );
}

#[test]
fn confirm_choice_reads_only_explicit_options() {
    let one = |sel: &[&str], other: Option<&str>| {
        BTreeMap::from([(
            "confirm".to_string(),
            ask_user::Answer {
                selected: sel.iter().map(|s| s.to_string()).collect(),
                other: other.map(str::to_string),
            },
        )])
    };
    assert_eq!(confirm_choice(&one(&["start"], None)), ConfirmChoice::Start);
    assert_eq!(
        confirm_choice(&one(&[], Some("start"))),
        ConfirmChoice::Unclear
    );
    assert_eq!(
        confirm_choice(&one(&["start", "cancel"], None)),
        ConfirmChoice::Unclear
    );
    assert_eq!(confirm_choice(&BTreeMap::new()), ConfirmChoice::Unclear);
}

/// "Adjust" goes back to the questions already asked, with the user's
/// answers preselected, and confirms again afterwards.
#[tokio::test]
async fn adjust_revisits_the_answered_questions() {
    let provider = Scripted::new(vec![draft("db")]);
    let mut confirms = 0;
    let (seen, outcome, _) = interview(&provider, |qs| {
        if qs[0].id == "confirm" {
            confirms += 1;
            answer_all(qs, if confirms == 1 { "adjust" } else { "start" })
        } else {
            if confirms == 1 {
                assert_eq!(qs[0].recommended, vec!["b"], "previous answer preselected");
            }
            answer_all(qs, "b")
        }
    })
    .await;
    assert_eq!(
        seen,
        vec![
            vec!["db".to_string()],
            vec!["confirm".into()],
            vec!["db".into()],
            vec!["confirm".into()]
        ]
    );
    assert!(matches!(outcome, Some(InterviewOutcome::Confirmed(_))));
}

/// During execution: a goal turn that hits a new ambiguity is refused
/// `ask_user` (unattended) and the goal pauses on it
/// (`blocked_on_user`). Paused, the next turn is attended again, so the
/// question can reach the user; and every turn prompt still carries
/// the confirmed agreement, so what was settled is not re-asked.
#[test]
fn a_new_ambiguity_mid_goal_pauses_and_the_agreement_rides_along() {
    let mut app = crate::mode::tui::tests::mkapp();
    let agreement = crate::goal::agreement_from(
        "make the CLI resilient",
        &Scout::default(),
        &BTreeMap::from([pick("check", "tests")]),
    );
    let mut g = crate::goal::Goal::new("make the CLI resilient".into(), 0, 1);
    g.agreement = Some(agreement.clone());
    app.goal = Some(g);
    assert!(
        crate::mode::tui::unattended_automation_turn(&app),
        "a running goal is unattended"
    );

    // The turn asked, was refused, and said what it needs.
    let ctx = Context {
        system: None,
        messages: vec![
            ContextMessage::Tool {
                tool_call_id: "1".into(),
                content: crate::tool::ask_user::UNATTENDED_MESSAGE.into(),
                is_error: true,
                images: vec![],
            },
            ContextMessage::Assistant {
                content: vec![crate::agent::context::AssistantBlock::Text {
                    text: "Which retry policy: fixed or exponential?".into(),
                }],
            },
        ],
        tools: vec![],
        thinking: None,
    };
    let what = crate::goal::blocked_on_user(&ctx, 0).expect("blocked on the user");
    assert!(what.contains("retry policy"));
    // What the drive loop does with that verdict.
    let g = app.goal.as_mut().unwrap();
    g.paused = Some(format!("needs your decision: {what}"));
    g.last_reason = Some(format!("blocked: {what}"));
    assert!(
        !crate::mode::tui::unattended_automation_turn(&app),
        "paused: the user is asked, ask_user is available again"
    );
    // Resuming carries the confirmed agreement, not a new interview.
    let g = app.goal.as_mut().unwrap();
    g.resume_on_user_prompt();
    let prompt = g.turn_prompt();
    assert!(prompt.contains(&agreement.block()), "{prompt}");
    assert!(prompt.contains("confirmed by the user"));
}
