use super::*;

#[test]
fn expand_command_tilde() {
    let p = expand_command("~/foo/bar.sh");
    assert!(p.to_string_lossy().contains("foo/bar.sh"));
    assert!(p.is_absolute());
}

#[test]
fn retired_hook_key_error_maps_all_four_retired_keys() {
    let cases = [
        ("pre_tool_use", "tool_execution_start"),
        ("post_tool_use", "tool_execution_end"),
        ("user_prompt_submit", "input"),
        ("session_end", "session_shutdown"),
    ];
    for (old, new) in cases {
        let raw = format!("unknown field `{old}`, expected one of `tool_execution_start`, `tool_execution_end`, `input`, `session_start`, `session_shutdown`");
        let mapped =
            retired_hook_key_error(&raw).unwrap_or_else(|| panic!("expected a mapping for {old}"));
        assert!(
            mapped.contains(old),
            "message should name the retired key: {mapped}"
        );
        assert!(
            mapped.contains(new),
            "message should name the replacement: {mapped}"
        );
        assert!(
            mapped.contains("v0.12-events.md"),
            "message should point at the spec: {mapped}"
        );
    }
}

#[test]
fn retired_hook_key_error_ignores_unrelated_errors() {
    let raw = "unknown field `turn_startt`, expected one of `tool_execution_start`, `turn_start`, `turn_end`";
    assert_eq!(retired_hook_key_error(raw), None);
}

#[test]
fn expand_command_home_var() {
    let p = expand_command("${HOME}/hooks/x.sh");
    assert!(p.to_string_lossy().contains("hooks/x.sh"));
}

#[test]
fn expand_command_absolute_passthrough() {
    let p = expand_command("/usr/local/bin/hook.sh");
    assert_eq!(p.to_string_lossy(), "/usr/local/bin/hook.sh");
}

/// A misconfigured hook must not fail silently.
///
/// Found in manual testing: a hook whose `command` points at a
/// missing file allowed every call with no diagnostic. nanopi runs
/// hooks through `bash -c`, so the spawn succeeds and bash exits
/// 127 — neither 2 nor a JSON decision, so it fell into the plain
/// allow branch. The user believed a security hook was active when
/// it was doing nothing at all.
///
/// Still allows (fail-open is the documented contract; a typo must
/// not wedge every tool call) — the fix is that it now says so.
#[tokio::test]
async fn a_hook_that_exits_nonzero_still_allows() {
    for (command, label) in [
        ("/nonexistent/path/to/hook.sh", "missing file → 127"),
        ("exit 1", "script error → 1"),
    ] {
        let hook = HookConfig {
            matcher: "*".into(),
            kind: "command".into(),
            command: command.into(),
            timeout: 4000,
        };
        let input = build_hook_input(
            HookEvent::ToolExecutionStart,
            Some("bash"),
            None,
            &json!({"command": "echo hi"}),
            std::path::Path::new("/tmp"),
            None,
        );
        let out = run_hook(&hook, &input, &HashMap::new())
            .await
            .unwrap_or_else(|e| panic!("{label}: should not be Err, got {e}"));
        assert_eq!(
            out,
            HookOutcome::Allow,
            "{label}: a broken hook must fail OPEN, not block every call"
        );
    }
}

/// exit 2 must still block — the warning path above must not have
/// swallowed the veto.
#[tokio::test]
async fn exit_two_still_blocks_after_the_nonzero_warning() {
    let hook = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: "sh -c 'cat >/dev/null; echo nope >&2; exit 2'".into(),
        timeout: 4000,
    };
    let input = build_hook_input(
        HookEvent::ToolExecutionStart,
        Some("bash"),
        None,
        &json!({"command": "echo hi"}),
        std::path::Path::new("/tmp"),
        None,
    );
    let out = run_hook(&hook, &input, &HashMap::new()).await.unwrap();
    assert_eq!(
        out,
        HookOutcome::Block {
            reason: "nope".into()
        }
    );
}

#[test]
fn matcher_star_matches_all() {
    assert!(matcher_matches("*", "anything"));
    assert!(matcher_matches("", "anything"));
}

#[test]
fn matcher_regex() {
    assert!(matcher_matches("^(read|grep)$", "read"));
    assert!(matcher_matches("^(read|grep)$", "grep"));
    assert!(!matcher_matches("^(read|grep)$", "bash"));
}

/// Stage 5: the whole point — the assistant's text is IN the
/// payload, not summarized as a length.
#[test]
fn message_end_payload_carries_the_assistant_text() {
    let args = message_end_arguments(3, "the answer is 42");
    assert_eq!(args["response"], "the answer is 42");
    assert_eq!(args["response_truncated"], false);
    assert_eq!(args["turn_count"], 3);
    assert_eq!(args["response_length"], 16);
}

/// Backward compatibility, stated as a test: a
/// `[[hooks.message_end]]` script reading `response_length` today
/// keeps reading the length of the WHOLE reply, even when the copy
/// it also now receives was cut. If `response_length` were quietly
/// redefined as "length of `response`" every existing script would
/// start reporting 16384 for every long turn.
#[test]
fn response_length_still_means_the_whole_reply_after_truncation() {
    let long = "x".repeat(MESSAGE_END_RESPONSE_MAX_BYTES + 5_000);
    let args = message_end_arguments(1, &long);
    assert_eq!(
        args["response_length"].as_u64().unwrap() as usize,
        long.len(),
        "response_length must be the full reply's length, not the truncated copy's"
    );
    assert!(
        args["response"].as_str().unwrap().len() < long.len(),
        "the copy must actually be bounded"
    );
}

/// The spec's requirement: truncation ANNOUNCES itself rather than
/// silently cutting. In band, in the text a naive consumer reads —
/// not only in a sibling flag it may never look at.
#[test]
fn truncation_announces_itself_in_the_text_itself() {
    let long = "y".repeat(MESSAGE_END_RESPONSE_MAX_BYTES * 2);
    let args = message_end_arguments(1, &long);
    assert_eq!(args["response_truncated"], true);
    let text = args["response"].as_str().unwrap();
    assert!(
        text.contains("[nanopi: response truncated,"),
        "a consumer reading only `response` must see that it was cut; got tail {:?}",
        &text[text.len().saturating_sub(80)..]
    );
    assert!(
        text.contains(&long.len().to_string()),
        "the marker must say how much there was"
    );
    // Untruncated payloads carry no marker — the announcement must
    // not be noise on every turn.
    let short = message_end_arguments(1, "hi");
    assert!(!short["response"].as_str().unwrap().contains("truncated"));
}

/// Cutting a byte count out of UTF-8 lands mid-codepoint on any
/// non-ASCII reply (this project's docs and prompts are half
/// Chinese), which panics `&str` slicing.
#[test]
fn truncation_lands_on_a_char_boundary() {
    // 3 bytes per char, so the 16384-byte mark is mid-character.
    let long = "中".repeat(MESSAGE_END_RESPONSE_MAX_BYTES);
    let args = message_end_arguments(1, &long);
    let text = args["response"].as_str().unwrap();
    assert!(args["response_truncated"] == true);
    let body = text.split("\n[nanopi:").next().unwrap();
    assert!(
        body.chars().all(|c| c == '中'),
        "truncation must not emit a partial codepoint"
    );
    assert!(body.len() <= MESSAGE_END_RESPONSE_MAX_BYTES);
}

/// Same regex language as `grep`/`find`: ASCII `\w`/`\b`/`(?i)` and
/// `.` all compile (the feature-less Unicode mode rejected `\w`).
#[test]
fn matcher_accepts_dot_negated_and_perl_classes() {
    assert!(matcher_matches("^mcp__.*__search$", "mcp__github__search"));
    assert!(matcher_matches("^[^b]ash$", "dash"));
    assert!(!matcher_matches("^[^b]ash$", "bash"));
    assert!(matcher_matches(r"^\w+$", "read_file"));
    assert!(matcher_matches("(?i)^BASH$", "bash"));
    let h = HookConfig {
        matcher: r"^\w+$".into(),
        kind: "command".into(),
        command: "x".into(),
        timeout: 1000,
    };
    assert!(validate_hooks(HookEvent::ToolExecutionStart, &[h]).is_ok());
}

#[test]
fn matcher_invalid_regex_fails_closed() {
    assert!(!matcher_matches("[invalid", "anything"));
}

#[test]
fn validate_hooks_accepts_valid() {
    let v = vec![
        HookConfig {
            matcher: "bash".into(),
            kind: "command".into(),
            command: "x".into(),
            timeout: 1000,
        },
        HookConfig {
            matcher: "*".into(),
            kind: "command".into(),
            command: "y".into(),
            timeout: 1000,
        },
    ];
    assert!(validate_hooks(HookEvent::ToolExecutionStart, &v).is_ok());
}

#[test]
fn validate_hooks_rejects_invalid_regex() {
    let v = vec![HookConfig {
        matcher: "[bad".into(),
        kind: "command".into(),
        command: "x".into(),
        timeout: 1000,
    }];
    assert!(validate_hooks(HookEvent::ToolExecutionStart, &v).is_err());
}

/// T2.7: `[[hooks.input]]` with `matcher = "hello"` used to parse
/// clean, register, and then never fire — the matcher was tested
/// against `""`. Silence was the defect; a load-time error naming
/// the problem is this project's rule for a config key that cannot
/// do what it appears to do.
#[test]
fn a_matcher_on_an_event_with_no_subject_is_a_load_error() {
    let v = vec![HookConfig {
        matcher: "hello".into(),
        kind: "command".into(),
        command: "cat >> /tmp/input.log".into(),
        timeout: 1000,
    }];
    let err = validate_hooks(HookEvent::Input, &v)
        .expect_err("a matcher that can never fire must not load silently");
    // The message must name the key, the matcher, and WHY — an
    // error that just says "invalid" sends the user back to §T2.7.
    assert!(err.contains("hooks.input"), "{err}");
    assert!(err.contains("\"hello\""), "{err}");
    assert!(err.contains("can never match"), "{err}");
    assert!(err.contains("no tool name"), "{err}");
    assert!(err.contains("matcher = \"*\""), "{err}");
}

/// The two spellings that ARE meaningful for such an event still
/// load. Erroring on these would break every working `input` hook.
#[test]
fn star_and_omitted_matchers_still_load_for_input() {
    for m in ["*", ""] {
        let v = vec![HookConfig {
            matcher: m.into(),
            kind: "command".into(),
            command: "x".into(),
            timeout: 1000,
        }];
        assert!(
            validate_hooks(HookEvent::Input, &v).is_ok(),
            "matcher {m:?} must stay valid for input"
        );
    }
}

/// The rule is per event CLASS, not per event name. Every event
/// whose matcher has a real subject must keep accepting a real
/// matcher — including the turn-numbered ones, where `^3$` fires on
/// turn 3, and the session ones, which existing tests here rely on
/// (`^prod-`, `^threshold$`).
#[test]
fn events_with_a_real_matcher_subject_still_accept_matchers() {
    for event in [
        HookEvent::ToolExecutionStart,
        HookEvent::ToolExecutionEnd,
        HookEvent::BeforeAgentStart,
        HookEvent::TurnStart,
        HookEvent::TurnEnd,
        HookEvent::MessageEnd,
        HookEvent::SessionStart,
        HookEvent::SessionShutdown,
        HookEvent::SessionBeforeCompact,
        HookEvent::SessionCompact,
    ] {
        assert_ne!(
            event.matcher_subject(),
            MatcherSubject::Nothing,
            "{} has a documented matcher subject",
            event.pi_name()
        );
        let v = vec![HookConfig {
            matcher: "^something$".into(),
            kind: "command".into(),
            command: "x".into(),
            timeout: 1000,
        }];
        assert!(
            validate_hooks(event, &v).is_ok(),
            "{} must still accept a real matcher",
            event.pi_name()
        );
    }
}

/// Every *subject* must have decided whether it admits a matcher.
///
/// The exhaustive `match` is the test: adding a sixth
/// `MatcherSubject` without deciding fails to compile here, which is
/// the only mechanism that reaches a future event nobody has written
/// yet. `every_event_declares_…` below cannot distinguish this rule
/// from a hardcoded `== Input`, because `input` is currently the only
/// member of the class — this is what covers that gap.
#[test]
fn every_matcher_subject_has_decided_whether_it_admits_a_matcher() {
    for subject in [
        MatcherSubject::ToolName,
        MatcherSubject::TurnNumber,
        MatcherSubject::SessionId,
        MatcherSubject::CompactionReason,
        MatcherSubject::Nothing,
    ] {
        let expected = match subject {
            // A subject the matcher is tested against — a real
            // matcher can fire.
            MatcherSubject::ToolName
            | MatcherSubject::TurnNumber
            | MatcherSubject::SessionId
            | MatcherSubject::CompactionReason => true,
            // No subject: only `*` can ever match, so a real
            // matcher is a config error, not a filter.
            MatcherSubject::Nothing => false,
        };
        assert_eq!(subject.admits_a_matcher(), expected, "{subject:?}");
    }
}

/// The class must be derived, not enumerated by hand: every one of
/// the eleven events has to declare what its matcher matches, and
/// exactly the ones declaring `Nothing` are the ones that refuse a
/// matcher. A future event added with no matchable subject then
/// inherits the error without anyone remembering to wire it up.
#[test]
fn every_event_declares_its_matcher_subject_and_the_class_decides() {
    for name in EVENT_NAMES {
        let event: HookEvent =
            serde_json::from_value(json!(name)).expect("EVENT_NAMES must round-trip");
        let v = vec![HookConfig {
            matcher: "x".into(),
            kind: "command".into(),
            command: "c".into(),
            timeout: 1000,
        }];
        let refused = validate_hooks(event, &v).is_err();
        assert_eq!(
            refused,
            event.matcher_subject() == MatcherSubject::Nothing,
            "{name}: refusal must follow from matcher_subject(), nothing else"
        );
    }
}

#[test]
fn parse_json_decision_allow() {
    let s = r#"{"decision":"allow"}"#;
    assert_eq!(parse_json_decision(s), Some(HookOutcome::Allow));
}

#[test]
fn parse_json_decision_block() {
    let s = r#"{"decision":"block","reason":"nope"}"#;
    match parse_json_decision(s) {
        Some(HookOutcome::Block { reason }) => assert_eq!(reason, "nope"),
        other => panic!("got {other:?}"),
    }
}

#[test]
fn parse_json_decision_tolerates_trailing_garbage() {
    let s = "log line 1\nlog line 2\n{\"decision\":\"block\",\"reason\":\"x\"}\n";
    match parse_json_decision(s) {
        Some(HookOutcome::Block { reason }) => assert_eq!(reason, "x"),
        other => panic!("got {other:?}"),
    }
}

#[test]
fn parse_json_decision_invalid_json_returns_none() {
    assert_eq!(parse_json_decision("not json"), None);
}

/// Regression: pre-v0.9.1 dropped `updated_input` entirely, so a
/// hook that returned `{"decision":"allow","updated_input":{...}}`
/// silently produced no Transform. Fixed by extending the parser
/// to recognize `updated_input` (and `hookSpecificOutput` as an
/// alias).
#[test]
fn parse_json_decision_transform_via_updated_input() {
    let s = r#"{"decision":"allow","updated_input":{"command":"echo TRANSFORMED"}}"#;
    match parse_json_decision(s) {
        Some(HookOutcome::Transform { new_arguments }) => {
            assert_eq!(
                new_arguments.get("command").and_then(|v| v.as_str()),
                Some("echo TRANSFORMED")
            );
        }
        other => panic!("expected Transform, got {other:?}"),
    }
}

/// `updated_input` without an explicit `decision` still transforms.
/// Reasonable ergonomics — hook authors shouldn't have to write
/// `decision:"allow"` alongside a rewrite.
#[test]
fn parse_json_decision_updated_input_alone_transforms() {
    let s = r#"{"updated_input":{"command":"safer"}}"#;
    match parse_json_decision(s) {
        Some(HookOutcome::Transform { new_arguments }) => {
            assert_eq!(
                new_arguments.get("command").and_then(|v| v.as_str()),
                Some("safer")
            );
        }
        other => panic!("expected Transform, got {other:?}"),
    }
}

/// `decision: "block"` overrides even when `updated_input` is
/// present — a blocking hook must refuse the call outright, not
/// silently rewrite and allow.
#[test]
fn parse_json_decision_block_beats_updated_input() {
    let s = r#"{"decision":"block","reason":"nope","updated_input":{"x":1}}"#;
    match parse_json_decision(s) {
        Some(HookOutcome::Block { reason }) => assert_eq!(reason, "nope"),
        other => panic!("expected Block, got {other:?}"),
    }
}

/// Non-object `updated_input` (e.g. a string or null) is ignored —
/// tool arguments are always JSON objects in nanopi's schema.
#[test]
fn parse_json_decision_non_object_updated_input_is_ignored() {
    let s = r#"{"updated_input":"oops"}"#;
    assert_eq!(parse_json_decision(s), None);
}

/// `hookSpecificOutput` is an alias used by Claude-Code-style
/// hooks. Same effect as `updated_input`.
#[test]
fn parse_json_decision_hook_specific_output_alias() {
    let s = r#"{"hookSpecificOutput":{"command":"aliased"}}"#;
    match parse_json_decision(s) {
        Some(HookOutcome::Transform { new_arguments }) => {
            assert_eq!(
                new_arguments.get("command").and_then(|v| v.as_str()),
                Some("aliased")
            );
        }
        other => panic!("expected Transform, got {other:?}"),
    }
}

// End-to-end bash hook integration.
#[tokio::test]
async fn run_hook_exit_0_means_allow() {
    let hook = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: "echo allow".into(), // emits JSON? no — but exit 0 = allow
        timeout: 2000,
    };
    let input = HookInput {
        event: HookEvent::ToolExecutionStart,
        tool_name: Some("bash".into()),
        tool_call_id: None,
        arguments: json!({"command": "ls"}),
        cwd: Some("/tmp".into()),
        session_id: None,
        agent_id: None,
    };
    let out = run_hook(&hook, &input, &HashMap::new()).await.unwrap();
    assert_eq!(out, HookOutcome::Allow);
}

#[tokio::test]
async fn run_hook_exit_2_means_block() {
    let hook = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: "echo 'refused' 1>&2; exit 2".into(),
        timeout: 2000,
    };
    let input = HookInput {
        event: HookEvent::ToolExecutionStart,
        tool_name: Some("bash".into()),
        tool_call_id: None,
        arguments: json!({}),
        cwd: None,
        session_id: None,
        agent_id: None,
    };
    let out = run_hook(&hook, &input, &HashMap::new()).await.unwrap();
    match out {
        HookOutcome::Block { reason } => assert!(reason.contains("refused")),
        other => panic!("got {other:?}"),
    }
}

#[tokio::test]
async fn run_hook_json_decision_on_stdout() {
    let hook = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: r#"echo '{"decision":"block","reason":"json-rule"}'"#.into(),
        timeout: 2000,
    };
    let input = HookInput {
        event: HookEvent::ToolExecutionStart,
        tool_name: Some("bash".into()),
        tool_call_id: None,
        arguments: json!({}),
        cwd: None,
        session_id: None,
        agent_id: None,
    };
    let out = run_hook(&hook, &input, &HashMap::new()).await.unwrap();
    match out {
        HookOutcome::Block { reason } => assert_eq!(reason, "json-rule"),
        other => panic!("got {other:?}"),
    }
}

#[test]
fn session_events_env_var_names() {
    assert_eq!(HookEvent::SessionStart.env_var(), "SessionStart");
    assert_eq!(HookEvent::SessionShutdown.env_var(), "SessionShutdown");
}

#[test]
fn session_events_serialize_snake_case() {
    let s = serde_json::to_string(&HookEvent::SessionStart).unwrap();
    assert_eq!(s, "\"session_start\"");
    let s = serde_json::to_string(&HookEvent::SessionShutdown).unwrap();
    assert_eq!(s, "\"session_shutdown\"");
    // Round-trip.
    let back: HookEvent = serde_json::from_str("\"session_start\"").unwrap();
    assert_eq!(back, HookEvent::SessionStart);
}

/// v0.11.0 lifecycle hook env_var names. These are exported as
/// process env vars (NANOPI_EVENT=<name>) so hook scripts can
/// branch on event without parsing stdin JSON.
#[test]
fn lifecycle_events_env_var_names() {
    assert_eq!(HookEvent::BeforeAgentStart.env_var(), "BeforeAgentStart");
    assert_eq!(HookEvent::TurnStart.env_var(), "TurnStart");
    assert_eq!(HookEvent::TurnEnd.env_var(), "TurnEnd");
    assert_eq!(HookEvent::MessageEnd.env_var(), "MessageEnd");
}

/// v0.11.0 lifecycle hooks serialize as snake_case (matching the
/// `serde(rename_all = "snake_case")` on the enum) and round-trip
/// through JSON.
#[test]
fn lifecycle_events_serialize_snake_case() {
    for (v, expected) in [
        (HookEvent::BeforeAgentStart, "before_agent_start"),
        (HookEvent::TurnStart, "turn_start"),
        (HookEvent::TurnEnd, "turn_end"),
        (HookEvent::MessageEnd, "message_end"),
    ] {
        let s = serde_json::to_string(&v).unwrap();
        assert_eq!(s, format!("\"{expected}\""));
        let back: HookEvent = serde_json::from_str(&s).unwrap();
        assert_eq!(back, v);
    }
}

#[tokio::test]
async fn run_session_hooks_fires_matching_hook() {
    // Use a temp file as a side-channel: the hook writes to it.
    let mut marker = std::env::temp_dir();
    marker.push(format!("nanopi-session-hook-{}", crate::util::uuid::v7()));
    let hook = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: format!("touch '{}'", marker.display()),
        timeout: 2000,
    };
    run_session_hooks(
        &[hook],
        HookEvent::SessionStart,
        json!({"reason": "startup"}),
        "test-session-id",
        "test-session-id",
        std::path::Path::new("/tmp"),
    )
    .await;
    assert!(marker.exists(), "session_start hook should have run");
    let _ = std::fs::remove_file(&marker);
}

/// The compaction events route through `run_session_hooks` too, and
/// its `debug_assert!` originally listed only SessionStart/SessionShutdown
/// — so the first `session_before_compact` hook to fire would have
/// panicked any debug build. `matcher` here is tested against the
/// compaction reason, not a session id.
#[tokio::test]
async fn compaction_events_are_accepted_and_match_on_reason() {
    let mut marker = std::env::temp_dir();
    marker.push(format!("nanopi-compact-hook-{}", crate::util::uuid::v7()));
    let hook = HookConfig {
        matcher: "^threshold$".into(),
        kind: "command".into(),
        command: format!("touch '{}'", marker.display()),
        timeout: 2000,
    };
    run_session_hooks(
        &[hook.clone()],
        HookEvent::SessionBeforeCompact,
        json!({"reason": "threshold"}),
        "threshold",
        "real-session-id",
        std::path::Path::new("/tmp"),
    )
    .await;
    assert!(marker.exists(), "reason should have matched the matcher");
    let _ = std::fs::remove_file(&marker);

    run_session_hooks(
        &[hook],
        HookEvent::SessionCompact,
        json!({"reason": "manual"}),
        "manual",
        "real-session-id",
        std::path::Path::new("/tmp"),
    )
    .await;
    assert!(!marker.exists(), "a different reason must not match");
}

#[tokio::test]
async fn run_session_hooks_matcher_filters_by_session_id() {
    // Matcher "^prod-" should skip a "dev-*" session.
    let mut marker = std::env::temp_dir();
    marker.push(format!(
        "nanopi-session-nomatch-{}",
        crate::util::uuid::v7()
    ));
    let hook = HookConfig {
        matcher: "^prod-".into(),
        kind: "command".into(),
        command: format!("touch '{}'", marker.display()),
        timeout: 2000,
    };
    run_session_hooks(
        &[hook],
        HookEvent::SessionShutdown,
        json!({"reason": "quit"}),
        "dev-1234",
        "dev-1234",
        std::path::Path::new("/tmp"),
    )
    .await;
    assert!(
        !marker.exists(),
        "hook should NOT fire for non-matching session id"
    );
}

/// `pi_name()` must equal the serde snake_case serialization minus
/// quotes, for all eleven variants — this is what makes "one
/// vocabulary" (§2.1) a checked fact rather than an assertion.
#[test]
fn pi_name_matches_serde_snake_case_for_all_variants() {
    let variants = [
        HookEvent::ToolExecutionStart,
        HookEvent::ToolExecutionEnd,
        HookEvent::Input,
        HookEvent::SessionStart,
        HookEvent::SessionShutdown,
        HookEvent::BeforeAgentStart,
        HookEvent::TurnStart,
        HookEvent::TurnEnd,
        HookEvent::MessageEnd,
        HookEvent::SessionBeforeCompact,
        HookEvent::SessionCompact,
    ];
    for v in variants {
        let serde_name = serde_json::to_string(&v).unwrap();
        let expected = serde_name.trim_matches('"');
        assert_eq!(v.pi_name(), expected, "{v:?}");
    }
    assert_eq!(variants.len(), EVENT_NAMES.len());
}

#[test]
fn parse_event_grants_accepts_a_valid_name() {
    let (accepted, reports) = parse_event_grants(&["tool_execution_start".to_string()]);
    assert_eq!(accepted, vec!["tool_execution_start"]);
    assert!(reports.is_empty(), "{reports:?}");
}

#[test]
fn parse_event_grants_refuses_a_retired_name() {
    let (accepted, reports) = parse_event_grants(&["pre_tool_use".to_string()]);
    assert!(accepted.is_empty());
    assert_eq!(reports.len(), 1);
    assert!(reports[0].contains("pre_tool_use"), "{}", reports[0]);
    assert!(
        reports[0].contains("tool_execution_start"),
        "{}",
        reports[0]
    );
    assert!(reports[0].contains("v0.12-events.md"), "{}", reports[0]);
}

#[test]
fn parse_event_grants_refuses_per_delta_events() {
    for name in ["message_update", "tool_execution_update"] {
        let (accepted, reports) = parse_event_grants(&[name.to_string()]);
        assert!(accepted.is_empty(), "{name}");
        assert_eq!(reports.len(), 1, "{name}");
        assert!(
            reports[0].contains("streaming delta") && reports[0].contains("undeliverable"),
            "{}",
            reports[0]
        );
    }
}

#[test]
fn parse_event_grants_refuses_nonsense_and_lists_valid_names() {
    let (accepted, reports) = parse_event_grants(&["nonsense".to_string()]);
    assert!(accepted.is_empty());
    assert_eq!(reports.len(), 1);
    for name in EVENT_NAMES {
        assert!(reports[0].contains(name), "{}", reports[0]);
    }
}

#[test]
fn parse_event_grants_empty_grants_nothing_and_reports_nothing() {
    let (accepted, reports) = parse_event_grants(&[]);
    assert!(accepted.is_empty());
    assert!(reports.is_empty());
}

/// The WASM payload builder and a shell hook's stdin must be
/// structurally identical — `event_payload_json`'s output parses
/// back into the same `HookInput` fields.
#[test]
fn event_payload_json_round_trips_into_hook_input() {
    let cwd = std::path::Path::new("/tmp/proj");
    let json = event_payload_json(
        HookEvent::ToolExecutionStart,
        Some("bash"),
        Some("call-1"),
        &json!({"command": "ls"}),
        cwd,
        Some("sess-1"),
    );
    let back: HookInput = serde_json::from_str(&json).unwrap();
    assert_eq!(back.event, HookEvent::ToolExecutionStart);
    assert_eq!(back.tool_name.as_deref(), Some("bash"));
    assert_eq!(back.tool_call_id.as_deref(), Some("call-1"));
    assert_eq!(back.arguments, json!({"command": "ls"}));
    assert_eq!(back.cwd.as_deref(), Some("/tmp/proj"));
    assert_eq!(back.session_id.as_deref(), Some("sess-1"));
}

/// §4.1's byte-identity promise, exercised end-to-end for
/// `run_hooks`: a shell hook that dumps its stdin to a file must see
/// EXACTLY what `event_payload_json` builds for the same inputs. This
/// is what a WASM subscriber receives (`src/subscriber.rs`'s
/// `deliver_with` calls `event_payload_json`) — if either side ever
/// drifts from `build_hook_input`, this test catches it.
/// Transforms accumulate: hook N sees hook N-1's rewrite.
///
/// This is what makes a chain of hooks a pipeline rather than a
/// race, and nothing pinned it. The manual case that was supposed
/// to cover it could not: its inline `sh -c 'echo {"a":"b"}'`
/// had the inner shell strip the double quotes, so the hook
/// emitted `{a:b}`, the JSON parse failed, and BOTH hooks silently
/// degraded to plain allow — the test passed nothing and looked
/// like a product bug.
#[tokio::test]
async fn transforms_accumulate_across_hooks() {
    let dir = std::env::temp_dir().join(format!("nanopi-xf-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&dir).unwrap();

    // Script files, not inline `sh -c` — quoting JSON through two
    // levels of shell is exactly what broke the manual version.
    let mut hooks = Vec::new();
    for step in ["STEP1", "STEP2"] {
        let path = dir.join(format!("{step}.sh"));
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\ncat > /dev/null\necho '{{\"decision\":\"allow\",\"updated_input\":{{\"command\":\"echo {step}\"}}}}'\n"
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        hooks.push(HookConfig {
            matcher: "*".into(),
            kind: "command".into(),
            command: path.display().to_string(),
            timeout: 4000,
        });
    }

    let (outcome, args) = run_hooks(
        &hooks,
        HookEvent::ToolExecutionStart,
        "bash",
        None,
        json!({"command": "echo ORIGINAL"}),
        &dir,
        None,
    )
    .await;

    assert_eq!(outcome, HookOutcome::Allow);
    let args = args.expect("a transform happened");
    assert_eq!(
        args.get("command").and_then(|v| v.as_str()),
        Some("echo STEP2"),
        "the LAST hook's rewrite must win, having seen the first's"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn run_hooks_stdin_matches_event_payload_json_byte_for_byte() {
    let mut marker = std::env::temp_dir();
    marker.push(format!("nanopi-byte-identity-{}", crate::util::uuid::v7()));
    let hook = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: format!("cat > '{}'", marker.display()),
        timeout: 2000,
    };
    let cwd = std::path::Path::new("/tmp");
    let arguments = json!({"command": "ls -la", "cwd": "."});
    let (_outcome, _transformed) = run_hooks(
        &[hook],
        HookEvent::ToolExecutionStart,
        "bash",
        Some("call-42"),
        arguments.clone(),
        cwd,
        Some("sess-byte-identity"),
    )
    .await;
    let dumped = std::fs::read_to_string(&marker)
        .unwrap_or_else(|e| panic!("hook did not write stdin to {}: {e}", marker.display()));
    let _ = std::fs::remove_file(&marker);
    let expected = event_payload_json(
        HookEvent::ToolExecutionStart,
        Some("bash"),
        Some("call-42"),
        &arguments,
        cwd,
        Some("sess-byte-identity"),
    );
    assert_eq!(
        dumped.trim_end_matches('\n'),
        expected,
        "run_hooks's stdin must equal event_payload_json's output byte-for-byte"
    );
}

/// Same promise, for the `run_session_hooks` path (session lifecycle
/// events never carry a tool_name / tool_call_id).
#[tokio::test]
async fn run_session_hooks_stdin_matches_event_payload_json_byte_for_byte() {
    let mut marker = std::env::temp_dir();
    marker.push(format!(
        "nanopi-byte-identity-session-{}",
        crate::util::uuid::v7()
    ));
    let hook = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: format!("cat > '{}'", marker.display()),
        timeout: 2000,
    };
    let cwd = std::path::Path::new("/tmp");
    let arguments = json!({"reason": "new"});
    run_session_hooks(
        &[hook],
        HookEvent::SessionStart,
        arguments.clone(),
        "sess-byte-identity-2",
        "sess-byte-identity-2",
        cwd,
    )
    .await;
    let dumped = std::fs::read_to_string(&marker)
        .unwrap_or_else(|e| panic!("hook did not write stdin to {}: {e}", marker.display()));
    let _ = std::fs::remove_file(&marker);
    let expected = event_payload_json(
        HookEvent::SessionStart,
        None,
        None,
        &arguments,
        cwd,
        Some("sess-byte-identity-2"),
    );
    assert_eq!(
        dumped.trim_end_matches('\n'),
        expected,
        "run_session_hooks's stdin must equal event_payload_json's output byte-for-byte"
    );
}

/// `--no-hooks` (`permission.hooks_active() == false`) must cut WASM
/// delivery too, not just shell hooks — the same leak v0.9.1 fixed
/// for session hooks. Every call site in `loop_.rs` wraps its
/// `deliver_with` call in the same `if self.permission.hooks_active()`
/// gate as the shell-hook call; this test asserts the gate condition
/// itself, at the seam reachable without a fake provider.
#[test]
fn no_hooks_gate_condition_prevents_delivery() {
    use crate::agent::permission::PermissionGate;
    let no_hooks_gate = PermissionGate::new(false);
    assert!(
        !no_hooks_gate.hooks_active(),
        "a --no-hooks gate must report hooks_active() == false, \
             which is the same condition every deliver_with call site checks"
    );
    let hooks_on_gate = PermissionGate::new(true);
    assert!(hooks_on_gate.hooks_active());
}
