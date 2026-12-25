use super::*;
use std::path::PathBuf;

fn tools() -> Vec<String> {
    vec![
        "read".into(),
        "write".into(),
        "edit".into(),
        "bash".into(),
        "grep".into(),
        "find".into(),
        "ls".into(),
    ]
}

#[test]
fn worker_roster_shows_success_column() {
    let (home, store, cfg, ep) = crate::worker_routing::tests::fixture();
    let r = crate::worker_routing::WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    let row = crate::stats::outcome::OutcomeAgg {
        account: "beta".into(),
        model: "org/custom".into(),
        difficulty: "easy".into(),
        w_succ: 9.0,
        w_fail: 1.0,
        n: 10,
        avg_turns: 0.0,
        avg_tokens: 0.0,
        avg_duration_ms: 0.0,
        avg_cache_input: 0.0,
    };
    let t = worker_roster_table(&r, "default", &[row]);
    assert!(
        t.contains(
            "| tags | max difficulty | success\n--- | --- | --- | --- | --- | --- | --- | ---\n"
        ),
        "{t}"
    );
    let line = |id: &str| {
        t.lines()
            .find(|l| l.starts_with(&format!("`{id}` |")))
            .unwrap()
            .to_string()
    };
    assert!(line("alpha/gpt-5.4").ends_with(" | -"), "{t}");
    let custom = line("beta/org/custom");
    assert!(
        custom.ends_with(" (n=10)") && custom.contains(" | 0.8"),
        "{custom}"
    );
    assert!(worker_roster(&r).contains("| tags | max difficulty | success\n"));
    // Every row has the header's column count and its effective ceiling.
    let mut capped = r.clone();
    capped.models[0].max_difficulty = crate::agent::difficulty::Difficulty::Easy;
    let t = worker_roster_table(&capped, "default", &[]);
    let rows: Vec<_> = t.lines().filter(|l| l.starts_with('`')).collect();
    assert!(rows.iter().all(|l| l.matches(" | ").count() == 7), "{t}");
    assert!(rows[0].ends_with(" | easy | -"), "{t}");
    assert!(rows[1..].iter().all(|l| l.ends_with(" | hard | -")), "{t}");
}

#[test]
fn worker_roster_omits_globally_disabled_models() {
    let (home, _, cfg, ep) = crate::worker_routing::tests::fixture();
    let path = home.path().join("accounts.toml");
    let body = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        format!("{body}[accounts.beta.models.\"org/custom\"]\nenabled = false\n"),
    )
    .unwrap();
    let store = crate::account::AccountStore::load_in(home.path()).unwrap();
    let r = crate::worker_routing::WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    let t = worker_roster_table(&r, "default", &[]);
    assert!(!t.contains("`beta/org/custom`"), "{t}");
    assert!(
        t.contains("`alpha/gpt-5.4`") && t.contains("1 more model(s) are disabled"),
        "{t}"
    );
}

#[test]
fn build_mentions_all_tools() {
    let p = build(&PathBuf::from("/tmp"), &tools());
    for t in ["read", "write", "edit", "bash", "grep", "find", "ls"] {
        assert!(p.contains(t), "missing tool {t}");
    }
}

/// docs/design/safe-code-editing.md §6: file-mutation guidance is
/// part of the general prompt, including the "re-read, don't force"
/// rule after a version mismatch.
#[test]
fn build_guides_tool_choice_and_re_read_after_version_mismatch() {
    let p = build(&PathBuf::from("/tmp"), &tools());
    let lc = p.to_ascii_lowercase();
    for phrase in [
        "prefer edit for a local change in one file",
        "apply_patch for coordinated changes across several files",
        "many hunks in one file",
        "write for new files or full rewrites",
        "shell-script edits only when the change is mechanical and large",
        "re-read, then retry",
        "do not fall back to write or bash to force the change",
    ] {
        assert!(lc.contains(phrase), "missing {phrase:?}: {p}");
    }
}

#[test]
fn build_includes_cwd() {
    let p = build(&PathBuf::from("/home/user/project"), &tools());
    assert!(p.contains("/home/user/project"), "missing cwd");
}

#[test]
fn build_empty_tools_says_so() {
    let p = build(&PathBuf::from("/tmp"), &[]);
    assert!(p.contains("no tools available"));
}

#[test]
fn build_suggests_rg_when_no_grep() {
    let p = build(&PathBuf::from("/tmp"), &vec!["read".into(), "bash".into()]);
    assert!(p.to_ascii_lowercase().contains("ripgrep"));
}

#[test]
fn build_omits_rg_hint_when_grep_present() {
    let p = build(&PathBuf::from("/tmp"), &tools());
    assert!(!p.to_ascii_lowercase().contains("ripgrep"));
}

/// Regression: v0.9.1 broadened the framing so Claude wouldn't
/// refuse network requests. The first attempt still saw Claude
/// hedge on `curl http://<internal-ip>/` because the phrasing
/// left room for Claude to apply its own "arbitrary hosts" safety
/// heuristic. Second pass tightened the language:
///   (1) drop "in their working directory"
///   (2) explicitly authorize network requests, incl. internal IPs
///   (3) explicitly instruct: "if user's message is a shell
///       command, execute directly — don't offer, don't ask"
///   (4) frame as "trusted developer tool on the user's machine"
///       so Claude's default caution about "arbitrary hosts"
///       doesn't fire.
#[test]
fn build_does_not_sandbox_bash_to_filesystem() {
    let p = build(&PathBuf::from("/tmp"), &tools());
    assert!(
        !p.contains("in their working directory"),
        "prompt still carries the sandbox-implying phrase"
    );
    let lc = p.to_ascii_lowercase();
    assert!(
        lc.contains("network requests") || lc.contains("curl"),
        "prompt must explicitly authorize network requests: {p}"
    );
    assert!(
        lc.contains("unrestricted shell") || lc.contains("real shell"),
        "prompt must state that bash is a real shell: {p}"
    );
    assert!(
        lc.contains("trusted developer")
            || lc.contains("user's own machine")
            || lc.contains("user's machine"),
        "prompt must frame nanopi as a trusted developer tool so \
             Claude's 'arbitrary hosts' caution doesn't fire: {p}"
    );
    assert!(
        lc.contains("don't ask for confirmation") || lc.contains("don't offer to run"),
        "prompt must instruct the model to just execute pasted \
             shell commands directly: {p}"
    );
    assert!(
        lc.contains("pursue the task")
            || lc.contains("chain the follow-ups")
            || lc.contains("obvious next step"),
        "prompt must tell the model to keep going through \
             obvious follow-ups (e.g. 302 redirect) instead of \
             stopping to ask: {p}"
    );
    assert!(
        lc.contains("skip narration") || (lc.contains("don't preface") && lc.contains("tool call")),
        "prompt must tell the model to skip \"Let me…\" \
             preambles before tool calls: {p}"
    );
}

fn orchestrator_tools() -> Vec<String> {
    crate::tool::ToolRegistry::orchestrator().names()
}

/// The prompt and the registry must not drift apart: the prompt
/// may name `write`/`edit` only to say they are absent, and every
/// scouting tool it relies on must actually be registered.
#[test]
fn orchestrator_prompt_never_offers_a_tool_it_does_not_have() {
    let tools = orchestrator_tools();
    let p = build_orchestrator(&PathBuf::from("/tmp"), &tools);

    // Guard the fixture itself: if the registry ever gains a file
    // writing tool, this test must be revisited, not silently
    // weakened.
    for absent in ["write", "edit"] {
        assert!(
            !tools.iter().any(|t| t == absent),
            "registry unexpectedly has `{absent}` — revisit this test"
        );
    }
    for present in ["read", "grep", "find", "ls", "bash"] {
        assert!(
            tools.iter().any(|t| t == present),
            "prompt relies on `{present}` but the registry lacks it"
        );
    }

    let lc = p.to_ascii_lowercase();
    for forbidden in [
        "use write",
        "use edit",
        "edit the file yourself",
        "write the file yourself",
    ] {
        assert!(
            !lc.contains(forbidden),
            "prompt tells the model to use an unregistered tool \
                 ({forbidden:?}): {p}"
        );
    }
    assert!(
        lc.contains("no write or edit tool"),
        "prompt must state it has no write/edit tool: {p}"
    );
    assert!(
        lc.contains("never use bash to modify files"),
        "prompt must confine bash to inspection: {p}"
    );
}

/// Long and later work (job_start with on_done, end the turn) is told to
/// the interactive main agent and orchestrator only, which have no
/// `job_wait`; workers and `-p` keep the job_wait line instead.
#[test]
fn long_job_end_turn_rule_only_for_interactive_main_and_orchestrator() {
    let cwd = PathBuf::from("/tmp");
    let mut solo = tools();
    solo.extend(["agent", "job_start", "job_wait"].map(String::from));
    let mut orch = orchestrator_tools();
    assert!(!build(&cwd, &solo).contains(LONG_JOB_GUIDELINE));
    assert!(build(&cwd, &solo).contains("then job_wait"));
    assert!(!build_orchestrator(&cwd, &orch).contains(LONG_JOB_GUIDELINE));
    solo.retain(|t| t != "job_wait");
    orch.retain(|t| t != "job_wait");
    for p in [build(&cwd, &solo), build_orchestrator(&cwd, &orch)] {
        assert!(p.contains(LONG_JOB_GUIDELINE), "{p}");
        assert!(!p.contains("job_wait"), "{p}");
        assert!(!p.contains("schedule_task"), "{p}");
    }
}

/// `ask_user` guidance appears only when the tool is registered.
#[test]
fn orchestrator_prompt_mentions_ask_user_only_when_registered() {
    let tools = orchestrator_tools();
    assert!(!build_orchestrator(&PathBuf::from("/tmp"), &tools).contains("ask_user"));
    let mut with = tools.clone();
    with.push("ask_user".into());
    let p = build_orchestrator(&PathBuf::from("/tmp"), &with);
    assert!(p.contains("genuinely ambiguous"), "{p}");
    assert!(p.contains("routine choices"), "{p}");
    assert!(p.contains("Never use it to ask for permission"), "{p}");
}

/// The hybrid orchestrator must be told to scout and to triage
/// (do-it-yourself vs delegate), with a bound on going it alone.
/// The orchestrator prompt offers this run's agent names when it has
/// the agent tool.
#[test]
fn prompts_offer_the_runs_agent_names_with_the_agent_tool() {
    let first = crate::agent::names::shortlist()[0];
    let with = vec!["read".to_string(), "agent".to_string()];
    let without = vec!["read".to_string()];
    assert!(build_orchestrator(&PathBuf::from("/tmp"), &with).contains(first));
    assert!(!build_orchestrator(&PathBuf::from("/tmp"), &without)
        .contains("Agent names for this session"));
    // The solo prompt stays byte-identical to its baseline; there an
    // unoffered name is simply replaced by a random free one.
    assert!(!build(&PathBuf::from("/tmp"), &with).contains("Agent names for this session"));
}

#[test]
fn orchestrator_prompt_tags_each_goal_without_tag_history() {
    let p = build_orchestrator(&PathBuf::from("/tmp"), &orchestrator_tools());
    assert!(p.contains("Give each goal a short `tag`"));
    assert!(p.contains("most specific primary deliverable"));
}

#[test]
fn known_tags_line_suggests_built_ins_with_and_without_history() {
    use crate::stats::outcome::{TagCount, BUILTIN_TASK_TAGS};
    let empty = known_tags_line(&[]);
    assert!(!empty.contains("(uses)"), "no invented counts: {empty}");
    for tag in BUILTIN_TASK_TAGS {
        assert_eq!(
            empty.matches(&format!("`{tag}`,")).count()
                + empty.matches(&format!("`{tag}`. ")).count(),
            1,
            "{tag}"
        );
    }
    let history = [("coding", 40), ("sms-test", 2)].map(|(tag, count)| TagCount {
        tag: tag.into(),
        count,
        last_at: 0,
    });
    let line = known_tags_line(&history);
    assert!(
        line.starts_with("Known task tags (uses): `coding` (40), `sms-test` (2). "),
        "{line}"
    );
    assert!(line.contains("Suggested task tags: `browser`, "), "{line}");
    assert!(
        line.contains("`release`. "),
        "coding is listed once: {line}"
    );
    assert!(line.contains("even when a generic tag is used more often"));
}

#[test]
fn orchestrator_prompt_puts_repeated_verification_last_and_keeps_small_briefs_short() {
    let p = build_orchestrator(&PathBuf::from("/tmp"), &orchestrator_tools());
    for phrase in [
        "only in the last step",
        "diff --check",
        "packaging",
        "keep the brief short",
        "facts you already confirmed",
        "independent reads merged",
        "one edit followed by one check",
    ] {
        assert!(p.contains(phrase), "missing {phrase:?}: {p}");
    }
}

/// Report contract in the orchestrator prompt: the four-section
/// report (steps are the ledger, the report is the conclusion), the
/// 40-line cap, no checklist, and the `final` marker exemption
/// (a 1-2 step, deviation-free task's last step summary counts as
/// the report; deviating or interrupted tasks do not).
#[test]
fn orchestrator_prompt_states_the_four_section_report_and_final_marker() {
    let p = build_orchestrator(&PathBuf::from("/tmp"), &orchestrator_tools());
    for phrase in [
        "steps are the ledger, the report is the conclusion",
        "exactly four sections",
        "per-goal verdict: met or unmet with evidence",
        "final verification's real exit code",
        "files changed; deviations from the brief; open issues",
        "never repeating details a step summary already records",
        "at most 40 lines",
        "no checklist",
        "1-2 steps and ran without deviations",
        "lone line `final`",
        "counts as the report delivered",
        "receiving a step summary carrying that marker means the report is in",
        "Any deviation or an interruption still requires the full report",
    ] {
        assert!(p.contains(phrase), "missing {phrase:?}: {p}");
    }
}

#[test]
fn orchestrator_prompt_caps_steps_at_thirty_minutes_and_handles_step_overdue() {
    let p = build_orchestrator(&PathBuf::from("/tmp"), &orchestrator_tools());
    let plan = p.find("3. Plan.").unwrap();
    let dispatch = p.find("4. Dispatch.").unwrap();
    let monitor = p.find("5. Monitor.").unwrap();
    let verify = p.find("6. Verify.").unwrap();
    assert!(
        p[plan..dispatch].contains("finished within 30 minutes"),
        "{p}"
    );
    assert!(
        p[dispatch..monitor].contains("each step can be finished within 30 minutes"),
        "{p}"
    );
    let m = &p[monitor..verify];
    for phrase in [
        "`step_overdue`",
        "immediately `stop_agent`",
        "submitted steps",
        "half-finished work",
        "rewrite the brief",
        "smaller steps",
        "chain",
        "facts already confirmed",
        "kept or reverted",
        "redispatch",
    ] {
        assert!(m.contains(phrase), "missing {phrase:?}: {m}");
    }
}

#[test]
fn orchestrator_prompt_covers_scouting_and_triage() {
    let p = build_orchestrator(&PathBuf::from("/tmp"), &orchestrator_tools());
    let lc = p.to_ascii_lowercase();
    for phrase in [
        "scout",
        "triage",
        "do it yourself",
        "delegate when the job changes files",
        "eight tool calls",
    ] {
        assert!(lc.contains(phrase), "missing {phrase:?}: {p}");
    }
}

#[test]
fn orchestrator_prompt_covers_workflow_steps() {
    let p = build_orchestrator(&PathBuf::from("/tmp"), &orchestrator_tools());
    let lc = p.to_ascii_lowercase();
    for word in [
        "understand",
        "plan",
        "dispatch",
        "monitor",
        "verify",
        "isolation",
        "worktree",
    ] {
        assert!(lc.contains(word), "missing workflow word {word}: {p}");
    }
    assert!(
        lc.contains("summar"),
        "missing summarize/summary/summarise: {p}"
    );
}

#[test]
fn orchestrator_prompt_guides_decomposition_and_handoffs() {
    let p = build_orchestrator(&PathBuf::from("/tmp"), &orchestrator_tools());
    for phrase in [
        "coordinator and task decomposer",
        "coherent subfunction or dependency",
        "only the current scope",
        "exactly one goal",
        "at most 12 acceptable steps",
        "belong to the step they serve",
        "split it along them",
        "never because an answer was changed",
        "`reason` must say why it was not split further",
        "Points for yes: open_design 4",
        "more than 12 steps into",
        "highest difficulty currently available",
        "Decide the design yourself first",
        "exact paths and symbols",
        "one verification command with its expected result",
        "if you cannot, scout more",
        "decided medium task of up to about 4 steps whose parts are verified together whole",
        "Split only when a task rates hard",
        "unrelated and can each be verified alone",
        "exceeds the step limit or available level",
        "for the remainder after a capability failure",
        "Never split only to lower a score",
        "dispatch that core whole at its real level",
        "`plan.assessment` questions from what you found while scouting",
        "if unsure, answer yes",
        "never adjust answers to reach a model",
        "could not be verified alone",
        "no piece whose brief is longer than the work",
        "redispatch only the remainder as smaller tasks with `supersedes`",
        "agent_transfer with reason capability",
        "raised `plan.difficulty`",
        "Never redispatch the same brief unchanged",
        "Provider failures are not capability failures",
        "Avoid redundant investigations or tests",
        "use a chain for sequential handoffs",
        "concrete prior result or contract",
        "non-overlapping write scopes",
        "isolation: \"worktree\"",
        "Integrate the results",
    ] {
        assert!(p.contains(phrase), "missing {phrase:?}: {p}");
    }
    for gone in [
        "Keep small tasks intact",
        "over-fragmentation",
        "Triage whether",
    ] {
        assert!(!p.contains(gone), "unexpected {gone:?}: {p}");
    }
    assert!(!p.contains("update its plan file"));
    assert!(!p.contains("plan.json"));
}

/// Task ratings run in a background pipeline: the orchestrator prompt
/// has no review step and never mentions rating agents.
#[test]
fn orchestrator_prompt_has_no_review_step() {
    let tools = orchestrator_tools();
    assert!(!tools.iter().any(|t| t == "review_agent"));
    let p = build_orchestrator(&PathBuf::from("/tmp"), &tools);
    for gone in ["review_agent", "Rate each finished agent", "need no review"] {
        assert!(!p.contains(gone), "unexpected {gone:?}: {p}");
    }
    // Even if a stale tool list names it.
    let mut with = tools.clone();
    with.push("review_agent".into());
    assert!(!build_orchestrator(&PathBuf::from("/tmp"), &with).contains("Rate each finished agent"));
}

#[test]
fn orchestrator_prompt_states_tool_restriction() {
    let tools = orchestrator_tools();
    let p = build_orchestrator(&PathBuf::from("/tmp"), &tools);
    let lc = p.to_ascii_lowercase();
    assert!(
        lc.contains("write") && lc.contains("edit") && lc.contains("bash"),
        "must mention write/edit (absent) and bash (inspection only): {p}"
    );
    assert!(
        lc.contains("delegat"),
        "must say work is delegated to agents: {p}"
    );
    assert!(
        lc.contains("self-contained"),
        "must require self-contained briefs: {p}"
    );
    assert!(lc.contains("goal"), "brief must mention goal: {p}");
    assert!(
        lc.contains("relevant files"),
        "brief must mention relevant files: {p}"
    );
    assert!(
        lc.contains("constraint"),
        "brief must mention constraints: {p}"
    );
    assert!(
        lc.contains("report"),
        "brief must mention expected report: {p}"
    );
    assert!(
        p.contains(&format!("Available tools: {}", tools.join(", "))),
        "must contain the Available tools line: {p}"
    );
    assert!(
        p.contains("Current working directory:"),
        "must contain the cwd line: {p}"
    );
}

/// Design §8.1: the orchestrator sets the scope fields and keeps a
/// `quick_test` brief to the test, the safety limits and the output.
#[test]
fn orchestrator_prompt_has_scope_rules() {
    let p = build_orchestrator(&PathBuf::from("/tmp"), &orchestrator_tools());
    for phrase in [
        "`intent`",
        "`side_effects`",
        "`max_actions`",
        "`report`",
        "never more than the user explicitly asked for",
        "the brief keeps only the test itself, the safety limits and the necessary output",
        "no extra database/log investigation, coverage statistics or full diagnosis unless the user asked",
        "the goal must not grow",
    ] {
        assert!(
            p.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .contains(phrase),
            "missing {phrase:?}"
        );
    }
}
