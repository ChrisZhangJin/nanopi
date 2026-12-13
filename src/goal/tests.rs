use super::*;
use crate::agent::context::ToolCallBlock;

#[test]
fn args() {
    assert_eq!(parse_args(""), Ok(GoalCmd::Status));
    assert_eq!(parse_args("  "), Ok(GoalCmd::Status));
    for a in ["clear", "stop", "OFF", "reset", "none", "cancel"] {
        assert_eq!(parse_args(a), Ok(GoalCmd::Clear), "{a}");
    }
    assert_eq!(
        parse_args(" all tests pass "),
        Ok(GoalCmd::Set("all tests pass".into()))
    );
    assert!(parse_args(&"x".repeat(MAX_CONDITION_CHARS)).is_ok());
    assert!(parse_args(&"x".repeat(MAX_CONDITION_CHARS + 1)).is_err());
}

#[test]
fn verdicts() {
    let e = parse_verdict(r#"{"verdict":"met","reason":"tests pass"}"#).unwrap();
    assert_eq!(
        e,
        Evaluation {
            verdict: Verdict::Met,
            reason: "tests pass".into()
        }
    );
    let e = parse_verdict(
        "Sure.\n```json\n{\"verdict\": \"not_met\", \"reason\": \"2 tests fail\"}\n```",
    )
    .unwrap();
    assert_eq!(e.verdict, Verdict::NotMet);
    assert_eq!(e.reason, "2 tests fail");
    assert_eq!(
        parse_verdict(r#"{"verdict":"Not met"}"#).unwrap().verdict,
        Verdict::NotMet
    );
    assert_eq!(
        parse_verdict(r#"{"verdict":"impossible","reason":"x"}"#)
            .unwrap()
            .verdict,
        Verdict::Impossible
    );
    // Claude Code's Stop-hook shape.
    assert_eq!(
        parse_verdict(r#"{"ok":true}"#).unwrap().verdict,
        Verdict::Met
    );
    assert_eq!(
        parse_verdict(r#"{"ok":false,"reason":"r"}"#)
            .unwrap()
            .verdict,
        Verdict::NotMet
    );
    assert_eq!(
        parse_verdict(r#"{"ok":false,"impossible":true}"#)
            .unwrap()
            .verdict,
        Verdict::Impossible
    );
    assert!(parse_verdict("the goal is met").is_err());
    assert!(parse_verdict(r#"{"verdict":"maybe"}"#).is_err());
    assert!(parse_verdict("} {").is_err());
}

fn ctx_with(msgs: Vec<ContextMessage>) -> Context {
    Context {
        system: None,
        messages: msgs,
        tools: vec![],
        thinking: None,
    }
}

fn user(t: &str) -> ContextMessage {
    ContextMessage::User {
        content: vec![ContentBlock::Text { text: t.into() }],
    }
}

fn call(name: &str) -> ContextMessage {
    ContextMessage::Assistant {
        content: vec![
            AssistantBlock::Thinking {
                text: "secret thoughts".into(),
            },
            AssistantBlock::ToolCall {
                call: ToolCallBlock {
                    id: "1".into(),
                    name: name.into(),
                    arguments: serde_json::json!({"command": "cargo test"}),
                },
            },
        ],
    }
}

fn tool(t: &str) -> ContextMessage {
    ContextMessage::Tool {
        tool_call_id: "1".into(),
        content: t.into(),
        is_error: false,
        images: vec![],
    }
}

#[test]
fn transcript_shows_work_not_thinking() {
    let c = ctx_with(vec![
        user("Goal: tests pass"),
        call("bash"),
        tool("test result: ok"),
    ]);
    let t = transcript(&c, 0);
    assert!(t.contains("USER: Goal: tests pass"));
    assert!(t.contains("[tool_call bash("));
    assert!(t.contains("TOOL: test result: ok"));
    assert!(!t.contains("secret thoughts"));
    assert!(!t.contains("omitted"));
}

#[test]
fn transcript_keeps_the_tail_and_the_goal_message() {
    let mut msgs = vec![user("old chatter"), user("Goal: the special constraint")];
    for i in 0..200 {
        msgs.push(user(&format!("filler {i} {}", "y".repeat(1000))));
    }
    msgs.push(tool(&format!("{}FINAL SUMMARY", "z".repeat(10_000))));
    let t = transcript(&ctx_with(msgs), 1);
    assert!(t.len() < TRANSCRIPT_BUDGET + 10_000, "{}", t.len());
    assert!(t.starts_with("USER: Goal: the special constraint"));
    assert!(!t.contains("old chatter"));
    assert!(t.contains("filler 199"));
    assert!(!t.contains("filler 0 "));
    // A long tool result keeps its end.
    assert!(t.contains("FINAL SUMMARY"));
    assert!(t.contains("chars omitted"));
}

#[test]
fn a_turn_that_was_refused_a_question_is_blocked_on_the_user() {
    let c = ctx_with(vec![user("Goal: c"), call("read"), tool("some file")]);
    assert_eq!(blocked_on_user(&c, 0), None, "no refusal: not blocked");
    // The refusal is a tool result; the last assistant text says what
    // the turn needs, and the pause note repeats it.
    let refusal = format!("ask_user: {}", crate::tool::ask_user::UNATTENDED_MESSAGE);
    let c = ctx_with(vec![
        user("Goal: c"),
        call("read"),
        ContextMessage::Tool {
            tool_call_id: "1".into(),
            content: refusal,
            is_error: true,
            images: vec![],
        },
        ContextMessage::Assistant {
            content: vec![AssistantBlock::Text {
                text: "I need you to choose which database to use.\nNothing else is left.".into(),
            }],
        },
    ]);
    let what = blocked_on_user(&c, 0).expect("refused question is a blocker");
    assert!(what.contains("which database"), "{what}");
    assert!(!what.contains('\n'), "one line for the pause note: {what}");
    // A refusal from before the goal started does not count.
    assert_eq!(blocked_on_user(&c, 3), None);
    // Nothing said yet: nothing to report.
    let c = ctx_with(vec![
        user("Goal: c"),
        ContextMessage::Tool {
            tool_call_id: "1".into(),
            content: crate::tool::ask_user::UNATTENDED_MESSAGE.into(),
            is_error: true,
            images: vec![],
        },
    ]);
    assert_eq!(blocked_on_user(&c, 0), None);
}

#[test]
fn counts_tool_calls_since_a_point() {
    let c = ctx_with(vec![call("bash"), user("x"), call("read"), call("edit")]);
    assert_eq!(tool_calls_since(&c, 0), 3);
    assert_eq!(tool_calls_since(&c, 1), 2);
    assert_eq!(tool_calls_since(&c, 4), 0);
}

#[test]
fn error_classes() {
    assert_eq!(
        classify_error("API error 401: invalid api key"),
        ErrorKind::Fatal
    );
    assert_eq!(classify_error("model_not_found"), ErrorKind::Fatal);
    assert_eq!(classify_error("context_length_exceeded"), ErrorKind::Fatal);
    assert_eq!(
        classify_error("HTTP 429 Too Many Requests"),
        ErrorKind::Pause
    );
    assert_eq!(
        classify_error("error sending request: connection reset"),
        ErrorKind::Transient
    );
    assert_eq!(
        classify_error("the response stream was closed after 300s"),
        ErrorKind::Transient
    );
    assert_eq!(retry_delay(1), Duration::from_secs(30));
    assert_eq!(retry_delay(2), Duration::from_secs(60));
    assert_eq!(retry_delay(3), Duration::from_secs(120));
}

#[test]
fn prompts_carry_the_condition() {
    assert!(kickoff_prompt_with("C1", None).contains("Goal: C1"));
    let p = continue_prompt_with("C2", "R", None);
    assert!(p.contains("C2") && p.contains("R"));
    assert!(evaluator_request_with("C3", None, "T").contains("<goal>\nC3\n</goal>"));
}

#[test]
fn spent_counts_turns_and_evaluator() {
    let mut g = Goal::new("c".into(), 100, 1);
    g.eval_tokens = 5;
    assert_eq!(g.spent(150), 55);
    g.paused = Some("x".into());
    g.no_progress = 2;
    g.resume_on_user_prompt();
    assert!(g.paused.is_none());
    assert_eq!(g.no_progress, 0);
}

#[test]
fn durations() {
    assert_eq!(format_duration(Duration::from_secs(5)), "5s");
    assert_eq!(format_duration(Duration::from_secs(125)), "2m05s");
    assert_eq!(format_duration(Duration::from_secs(3725)), "1h02m");
}

// ── the preflight alignment agreement ───────────────────────────

fn sample_agreement() -> Agreement {
    Agreement {
        outcome: "make the build fast".into(),
        out_of_scope: vec!["commits and pushes".into()],
        assumptions: vec!["tests may be updated".into()],
        criteria: vec![
            Criterion {
                requirement: "make the build fast".into(),
                evidence: "`cargo build` under 10s".into(),
            },
            Criterion {
                requirement: "nothing broken".into(),
                evidence: "`cargo test`: 0 failed".into(),
            },
        ],
        confirmed: true,
    }
}

#[test]
fn the_same_criteria_reach_the_model_and_the_evaluator() {
    let a = sample_agreement();
    assert!(a.is_complete());
    for text in [
        kickoff_prompt_with("make the build fast", Some(&a)),
        continue_prompt_with("make the build fast", "still slow", Some(&a)),
        evaluator_request_with("make the build fast", Some(&a), "TRANSCRIPT"),
    ] {
        for c in &a.criteria {
            assert!(
                text.contains(&c.requirement),
                "missing requirement in {text}"
            );
            assert!(text.contains(&c.evidence), "missing evidence in {text}");
        }
        assert!(
            text.contains("commits and pushes"),
            "out of scope must ride along: {text}"
        );
    }
    let eval = evaluator_request_with("c", Some(&a), "T");
    assert!(eval.contains("<acceptance_criteria>") && eval.contains("</acceptance_criteria>"));
    assert!(eval.contains("T"));
    // No agreement: the old prompt shape, with no empty sections.
    assert!(!kickoff_prompt_with("c", None).contains("Goal agreement"));
    assert!(!evaluator_request_with("c", None, "T").contains("acceptance_criteria"));
}

#[test]
fn an_incomplete_agreement_is_never_used() {
    let mut a = sample_agreement();
    a.criteria.clear();
    assert!(!a.is_complete());
    assert!(!kickoff_prompt_with("c", Some(&a)).contains("Goal agreement"));
    a.criteria.push(Criterion {
        requirement: "x".into(),
        evidence: "  ".into(),
    });
    assert!(!a.is_complete());
}

#[test]
fn questions_ask_only_what_the_condition_leaves_open() {
    // A named check settles "what proves it"; a named file settles
    // "how far".
    let no_scout = Scout::default();
    let qs = questions(
        "fix the flaky retry test in src/provider/retry.rs",
        &no_scout,
        None,
    );
    let ids: Vec<&str> = qs.iter().map(|q| q.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["check", "constraints"],
        "the area is named, the check is not: {ids:?}"
    );
    let ids: Vec<String> = questions(
        "make `cargo test provider::retry` pass for src/provider/retry.rs",
        &no_scout,
        None,
    )
    .iter()
    .map(|q| q.id.clone())
    .collect();
    assert_eq!(
        ids,
        vec!["constraints"],
        "both settled: only the rules remain"
    );
    // Nothing settled: the check is asked (with the scouting fact as
    // the recommendation) and the scope is asked.
    let scouted = Scout::facts_only(vec![
        "Rust project `nanopi`: `cargo test`, `cargo build`".to_string()
    ]);
    let qs = questions("make the build fast", &scouted, None);
    let ids: Vec<&str> = qs.iter().map(|q| q.id.as_str()).collect();
    assert_eq!(ids, vec!["check", "scope", "constraints"]);
    assert_eq!(qs[0].recommended, vec!["tests"]);
    assert!(qs[0].allow_other);
    assert!(qs[2].multi_select);
    // Round two marks what was answered before.
    let mut prior = Answers::new();
    prior.insert(
        "scope".into(),
        ask_user::Answer {
            selected: vec!["thorough".into()],
            other: None,
        },
    );
    let again = questions("make the build fast", &scouted, Some(&prior));
    assert_eq!(again[1].recommended, vec!["thorough"]);
    assert!(named_check("all cargo test cases pass").is_some());
    assert!(named_check("fix `cargo test --lib`").is_some());
    assert!(named_check("make it nicer").is_none());
    assert!(names_an_area("update docs/design/x.md"));
    assert!(!names_an_area("make the build fast"));
}

#[test]
fn answers_become_criteria_with_evidence_and_limits() {
    let mut a = Answers::new();
    a.insert(
        "check".into(),
        ask_user::Answer {
            selected: vec!["tests".into()],
            other: None,
        },
    );
    a.insert(
        "scope".into(),
        ask_user::Answer {
            selected: vec!["minimal".into()],
            other: None,
        },
    );
    a.insert(
        "constraints".into(),
        ask_user::Answer {
            selected: vec!["no-commit".into(), "keep-green".into()],
            other: None,
        },
    );
    let ag = agreement_from("make the build fast", &Scout::default(), &a);
    assert!(ag.is_complete());
    assert!(ag.confirmed);
    assert_eq!(ag.outcome, "make the build fast");
    assert!(
        ag.criteria[0].evidence.contains("test result"),
        "{:?}",
        ag.criteria
    );
    assert!(ag.out_of_scope.iter().any(|s| s.contains("commits")));
    assert!(ag.out_of_scope.iter().any(|s| s.contains("refactors")));
    assert!(ag.assumptions.iter().any(|s| s.contains("transcript")));
    // Free text anywhere is kept, and never silently dropped.
    let mut a = Answers::new();
    a.insert(
        "check".into(),
        ask_user::Answer {
            selected: vec![],
            other: Some("the API returns under 50ms".into()),
        },
    );
    a.insert(
        "constraints".into(),
        ask_user::Answer {
            selected: vec![],
            other: Some("keep the public API".into()),
        },
    );
    let ag = agreement_from("make it fast", &Scout::default(), &a);
    assert!(ag.criteria[0].evidence.contains("under 50ms"));
    assert!(ag
        .assumptions
        .iter()
        .any(|s| s.contains("keep the public API")));
    // The confirmation question may start the goal, and only it.
    let q = confirm_question(&ag);
    assert_eq!(q.id, "confirm");
    let ids: Vec<&str> = q.options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, vec!["start", "adjust", "cancel"]);
    assert_eq!(q.recommended, vec!["start"]);
    assert!(!q.allow_other);
    assert!(q.options[0]
        .preview
        .as_deref()
        .unwrap()
        .contains("evidence:"));
    // What the overlay will draw: the questions must pass the same
    // validation as a model's arguments.
    for q in questions("make it nicer", &Scout::default(), None)
        .iter()
        .chain([confirm_question(&ag)].iter())
    {
        ask_user::parse_questions(&serde_json::json!({"questions": [q.to_json()]})).unwrap();
    }
}

#[test]
fn a_headless_agreement_is_derived_complete_and_marked_assumed() {
    let facts = vec!["Rust project `nanopi`: `cargo test`, `cargo build`".to_string()];
    let a = implicit_agreement("make the build fast", &facts, None);
    assert!(a.is_complete());
    assert!(!a.confirmed);
    assert!(a.lines().join("\n").contains("derived from the condition"));
    assert!(a.criteria.len() >= 2, "{:?}", a.criteria);
    let supplied = parse_criteria("# what counts\nfast => `cargo build` under 10s\n\n").unwrap();
    let a = implicit_agreement("make the build fast", &facts, Some(supplied));
    assert_eq!(a.criteria.len(), 1);
    assert_eq!(a.criteria[0].evidence, "`cargo build` under 10s");
    assert!(parse_criteria("no arrow here")
        .unwrap_err()
        .contains("requirement => evidence"));
    assert!(parse_criteria(" => ev").unwrap_err().contains("empty side"));
}

#[test]
fn strict_mode_refuses_to_derive_criteria() {
    let good = "fast => `cargo build` under 10s";
    // Off (unset, empty, falsy words): behaviour is exactly as before.
    for off in [
        None,
        Some(""),
        Some("  "),
        Some("0"),
        Some("false"),
        Some("No"),
        Some("OFF"),
    ] {
        assert!(!require_criteria_enabled(off), "{off:?}");
        assert_eq!(
            headless_criteria(None, off),
            Ok(None),
            "{off:?} + no criteria derives as before"
        );
        assert_eq!(headless_criteria(Some("  \n"), off), Ok(None));
        assert_eq!(
            headless_criteria(Some(good), off).unwrap().unwrap().len(),
            1
        );
        assert!(headless_criteria(Some("no arrow"), off)
            .unwrap_err()
            .contains("requirement => evidence"));
    }
    // On: refused without criteria, including comment-only ones.
    for on in ["1", "true", "yes", "on", "anything"] {
        let on = Some(on);
        assert!(require_criteria_enabled(on));
        for none in [None, Some(""), Some("   "), Some("# just a comment\n\n")] {
            let e = headless_criteria(none, on).unwrap_err();
            assert!(
                e.contains("NANOPI_GOAL_REQUIRE_CRITERIA") && e.contains("NANOPI_GOAL_CRITERIA"),
                "{e}"
            );
        }
        // Supplied criteria pass through unchanged; a malformed line still errors as before.
        assert_eq!(headless_criteria(Some(good), on).unwrap().unwrap().len(), 1);
        assert!(headless_criteria(Some("no arrow"), on)
            .unwrap_err()
            .contains("requirement => evidence"));
    }
}

#[test]
fn scouting_reads_a_cargo_project_without_a_shell() {
    let dir = std::env::temp_dir().join(format!(
        "nanopi-scout-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/feat/x\n").unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let facts = scout(&dir);
    let text = facts.join("\n");
    assert!(text.contains("feat/x"), "{text}");
    assert!(text.contains("`demo`"), "{text}");
    assert!(text.contains("cargo test"), "{text}");
    assert!(facts.len() <= 4);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn conversation_scouting_settles_what_it_already_names() {
    // A conversation that names a check and a file: neither is asked
    // about, and the check is what the evidence will demand.
    let c = ctx_with(vec![
        user("please fix the retry test"),
        ContextMessage::Assistant {
            content: vec![AssistantBlock::Text {
                text:
                    "I will run `cargo test provider::retry` and then look at src/provider/retry.rs"
                        .into(),
            }],
        },
    ]);
    let scouted = scout_conversation(&c, 12);
    assert_eq!(scouted.check.as_deref(), Some("cargo test"));
    assert_eq!(scouted.area.as_deref(), Some("src/provider/retry.rs"));
    let shown = scouted.facts.join("\n");
    assert!(
        shown.contains("already names the check `cargo test`"),
        "{shown}"
    );
    assert!(
        shown.contains("works on `src/provider/retry.rs`"),
        "{shown}"
    );
    let ids: Vec<String> = questions("make the retry test pass", &scouted, None)
        .iter()
        .map(|q| q.id.clone())
        .collect();
    assert_eq!(
        ids,
        vec!["constraints"],
        "both settled by the conversation: {ids:?}"
    );
    // The agreement's evidence comes from the conversation's check,
    // not a vague "output that shows".
    let ag = agreement_from("make the retry test pass", &scouted, &Answers::new());
    assert!(
        ag.criteria[0].evidence.contains("`cargo test`"),
        "{:?}",
        ag.criteria
    );

    // A conversation that settles nothing adds context, and still
    // leaves the questions open.
    let c = ctx_with(vec![user("hi, can you make the build faster?")]);
    let scouted = scout_conversation(&c, 12);
    assert!(scouted.check.is_none() && scouted.area.is_none());
    assert!(
        scouted.facts[0].starts_with("recent context: hi, can you"),
        "{:?}",
        scouted.facts
    );
    assert_eq!(questions("make the build fast", &scouted, None).len(), 3);
    // Only the recent turns are read.
    let c = ctx_with(vec![
        user("`cargo clippy` matters here"),
        user("something else entirely"),
    ]);
    assert!(scout_conversation(&c, 1).check.is_none());
    assert_eq!(
        scout_conversation(&c, 2).check.as_deref(),
        Some("cargo clippy")
    );
    // Nothing said at all: nothing claimed.
    let c = ctx_with(vec![]);
    assert_eq!(scout_conversation(&c, 12), Scout::default());
}

#[tokio::test]
async fn the_interview_shows_repository_and_conversation_scouting() {
    let (tool, mut rx) = ask_user::channel();
    let (tx, mut events) = mpsc::unbounded_channel();
    let conversation = Scout {
        facts: vec!["the conversation already names the check `cargo test`".into()],
        check: Some("cargo test".into()),
        area: None,
    };
    let task = tokio::spawn(run_interview(
        tool,
        "make the build fast".into(),
        std::path::PathBuf::from("/tmp"),
        conversation,
        tx,
    ));
    while let Some(req) = rx.recv().await {
        let mut m = BTreeMap::new();
        for q in &req.questions {
            let sel = if q.recommended.is_empty() {
                vec![q.options[0].id.clone()]
            } else {
                q.recommended.clone()
            };
            m.insert(
                q.id.clone(),
                ask_user::Answer {
                    selected: sel,
                    other: None,
                },
            );
        }
        // What was asked: with the check settled by the conversation,
        // the "Proof" question must not appear.
        if req.questions.iter().all(|q| q.id != "confirm") {
            assert!(
                req.questions.iter().all(|q| q.id != "check"),
                "settled checks are not re-asked"
            );
        }
        req.answer(ask_user::AskUserReply::Answered(m));
    }
    task.await.unwrap();
    let mut lines = Vec::new();
    while let Ok(ev) = events.try_recv() {
        if let InterviewEvent::Lines(ls) = ev {
            lines.extend(ls);
        }
    }
    let shown = lines.join("\n");
    assert!(shown.contains("aligning the goal"), "{shown}");
    assert!(
        shown.contains("the conversation already names the check `cargo test`"),
        "{shown}"
    );
    assert!(
        shown.contains("working directory: /tmp"),
        "repository scouting too: {shown}"
    );
}

#[tokio::test]
async fn the_interview_confirms_only_after_an_explicit_start() {
    let (tool, mut rx) = ask_user::channel();
    let (tx, mut events) = mpsc::unbounded_channel();
    let cwd = std::path::PathBuf::from("/tmp");
    let task = tokio::spawn(run_interview(
        tool,
        "make the build fast".into(),
        cwd,
        Scout::default(),
        tx,
    ));
    let mut confirms = 0;
    while let Some(req) = rx.recv().await {
        if req.questions.iter().any(|q| q.id == "confirm") {
            confirms += 1;
            let pick = if confirms == 1 { "adjust" } else { "start" };
            req.answer(ask_user::AskUserReply::Answered(BTreeMap::from([(
                "confirm".into(),
                ask_user::Answer {
                    selected: vec![pick.into()],
                    other: None,
                },
            )])));
        } else {
            let mut m = BTreeMap::new();
            for q in &req.questions {
                let sel = if q.recommended.is_empty() {
                    vec![q.options[0].id.clone()]
                } else {
                    q.recommended.clone()
                };
                m.insert(
                    q.id.clone(),
                    ask_user::Answer {
                        selected: sel,
                        other: None,
                    },
                );
            }
            req.answer(ask_user::AskUserReply::Answered(m));
        }
    }
    task.await.unwrap();
    assert_eq!(
        confirms, 2,
        "an 'adjust' round must come back to the questions and the confirmation"
    );
    let mut lines = Vec::new();
    let mut outcome = None;
    while let Ok(ev) = events.try_recv() {
        match ev {
            InterviewEvent::Lines(ls) => lines.extend(ls),
            InterviewEvent::Done(o) => outcome = Some(o),
        }
    }
    let Some(InterviewOutcome::Confirmed(a)) = outcome else {
        panic!("expected a confirmed agreement, got {outcome:?}")
    };
    assert!(a.confirmed && a.is_complete());
    let shown = lines.join("\n");
    assert!(shown.contains("aligning the goal"), "{shown}");
    assert!(shown.contains("evidence:"), "{shown}");
    assert!(shown.contains("confirmed by you"), "{shown}");
}

#[tokio::test]
async fn cancelling_the_interview_starts_nothing() {
    let (tool, mut rx) = ask_user::channel();
    let (tx, mut events) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_interview(
        tool,
        "make the build fast".into(),
        std::path::PathBuf::from("/tmp"),
        Scout::default(),
        tx,
    ));
    let req = rx.recv().await.unwrap();
    req.answer(ask_user::AskUserReply::Cancelled);
    task.await.unwrap();
    let mut outcome = None;
    while let Ok(ev) = events.try_recv() {
        if let InterviewEvent::Done(o) = ev {
            outcome = Some(o);
        }
    }
    match outcome {
        Some(InterviewOutcome::Cancelled(why)) => assert!(why.contains("cancelled"), "{why}"),
        other => panic!("expected a cancellation, got {other:?}"),
    }
}

#[tokio::test]
async fn an_unattended_interview_reports_unavailable_instead_of_waiting() {
    let (tool, mut rx) = ask_user::channel();
    tool.set_unattended(true);
    let (tx, mut events) = mpsc::unbounded_channel();
    run_interview(
        tool,
        "make the build fast".into(),
        std::path::PathBuf::from("/tmp"),
        Scout::default(),
        tx,
    )
    .await;
    assert!(rx.try_recv().is_err(), "nothing may reach the UI");
    let mut outcome = None;
    while let Ok(ev) = events.try_recv() {
        if let InterviewEvent::Done(o) = ev {
            outcome = Some(o);
        }
    }
    assert!(
        matches!(outcome, Some(InterviewOutcome::Unavailable(_))),
        "{outcome:?}"
    );
}

#[test]
fn an_agreement_survives_serde() {
    let a = sample_agreement();
    let json = serde_json::to_string(&a).unwrap();
    assert_eq!(serde_json::from_str::<Agreement>(&json).unwrap(), a);
    // Old agreements (before a field existed) still load.
    let old: Agreement = serde_json::from_str(r#"{"outcome":"x"}"#).unwrap();
    assert_eq!(old.outcome, "x");
    assert!(old.criteria.is_empty() && !old.confirmed);
}

/// A provider that answers with a fixed reply.
struct Canned(&'static str);

#[async_trait::async_trait]
impl Provider for Canned {
    fn id(&self) -> &'static str {
        "canned"
    }
    async fn stream_turn(
        &self,
        _ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        let _ = tx
            .send(AgentEvent::TextDelta {
                content_index: 0,
                text: self.0.into(),
            })
            .await;
        let usage = Usage {
            input_tokens: 7,
            output_tokens: 3,
            ..Usage::default()
        };
        let _ = tx
            .send(AgentEvent::Done {
                finish_reason: crate::event::FinishReason::Stop,
                usage: usage.clone(),
            })
            .await;
        Ok(usage)
    }
}

#[tokio::test]
async fn evaluate_end_to_end_with_a_canned_provider() {
    let (e, u) = evaluate(&Canned(r#"{"verdict":"met","reason":"ok"}"#), "c", "t")
        .await
        .unwrap();
    assert_eq!(e.verdict, Verdict::Met);
    assert_eq!(u.input_tokens + u.output_tokens, 10);
    assert!(evaluate(&Canned("no idea"), "c", "t").await.is_err());
}
