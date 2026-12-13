//! Default system prompt for the agent role.
//!
//! Structurally modeled after PI's `packages/coding-agent/src/core/
//! system-prompt.ts` (see `buildSystemPrompt`) — same shape (identity
//! + tools + guidelines + cwd), trimmed to what nanopi actually
//! ships. Deliberately diverges from PI's "expert coding assistant"
//! wording: nanopi's tools (read/write/edit/bash/grep/find/ls) work
//! for many tasks beyond code — log spelunking, config edits, ad-hoc
//! shell work — so we frame it as a general-purpose agent. Kept
//! short so we don't waste input tokens.
//!
//! Injected into `Context.system` when constructing a FRESH Agent.
//! Resumed sessions keep whatever prompt was persisted with them.
//!
//! Framing note: v0.9.1 dropped the "in their working directory"
//! phrasing and the plain "executing shell commands" description
//! after a user hit refusal on `curl http://192.168.32.101:18081/`
//! — Claude read the prompt as sandboxing the shell to filesystem
//! work and self-restricted. The bash tool has no such limit; the
//! prompt must be explicit about that so the model actually uses
//! it.

use std::path::Path;

/// Build the system prompt from the current working directory and the
/// list of available tool names (as advertised to the model). The
/// tool list is important — some models skip tool calls unless the
/// prompt explicitly says the tool is available.
pub fn build(cwd: &Path, tool_names: &[String]) -> String {
    let cwd_str = cwd.display();
    let tools_line = if tool_names.is_empty() {
        "You currently have no tools available.".to_string()
    } else {
        format!(
            "Available tools: {}. Call them by name when the task requires reading/writing files, running shell commands, or searching.",
            tool_names.join(", ")
        )
    };

    let mut guidelines = vec![
        "Prefer tools over asking the user.".to_string(),
        "Use bash for shell operations; use read/write/edit for file operations; use grep/find/ls for searching.".to_string(),
        "Read files before editing them so you preserve context.".to_string(),
        // docs/design/safe-code-editing.md §6 — file-mutation tool choice.
        "Prefer edit for a local change in one file; prefer apply_patch for coordinated changes across several files or many hunks in one file; use write for new files or full rewrites. Shell-script edits only when the change is mechanical and large and the tools above are unsuitable. After a version-mismatch or stale error: re-read, then retry — do not fall back to write or bash to force the change.".to_string(),
        "Show file paths clearly when reporting changes.".to_string(),
        "Be concise. Skip preamble.".to_string(),
    ];
    // Nudge lightweight tools if bash but no dedicated grep exists.
    if tool_names.iter().any(|n| n == "bash") && !tool_names.iter().any(|n| n == "grep") {
        guidelines.insert(1, "For code search use `bash rg` (ripgrep).".to_string());
    }
    // Background jobs have one failure mode no tool description can
    // prevent: the model polls with `sleep 60; tail -n 50 log`. Said only
    // when the group is actually available, and next to the existing
    // "never poll" rule for background agents (design §6.8).
    if tool_names.iter().any(|n| n == "job_wait") {
        guidelines.push(
            "For long commands use job_start, then job_wait (or job_output from its cursor); never `sleep` and tail a log to poll a job."
                .to_string(),
        );
    }
    // Only the interactive TUI main agent has `schedule_task`.
    if tool_names.iter().any(|n| n == crate::schedule::TOOL_NAME) {
        guidelines.push(SCHEDULE_TASK_GUIDELINE.to_string());
        guidelines.push(LONG_JOB_GUIDELINE.to_string());
    }
    let guidelines_block = guidelines
        .iter()
        .map(|g| format!("- {g}"))
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        "You are nanopi, a minimal agent CLI running as a trusted \
         developer tool on the user's own machine. You help the user \
         by reading files, running shell commands, editing files, and \
         writing new files — using the tools listed below rather than \
         describing what a user should do.

The bash tool is a real, unrestricted shell. Network requests \
         (curl/wget to any host, LAN or public), package installs, \
         service probing, and other host-level operations are all \
         fair game — this is the user's machine and their commands, \
         not something to second-guess. Don't refuse to hit an \
         internal IP because you don't recognize it; that's just the \
         user's own LAN.

If the user's message IS a shell command (starts with a command \
         name like curl, ls, ps, git, docker, systemctl, …), execute \
         it via bash directly and report the output. Don't offer to \
         run it, don't ask for confirmation — just run it. Tasks may \
         be about code, configuration, logs, data, network debugging, \
         or anything else the tools can reach.

Pursue the task through to a useful answer. When an obvious next \
         step follows from what you just saw — a 302 redirect worth \
         following, a service to probe after it resolves, a config \
         to open after grepping for it, an install to run after a \
         missing binary — do it. Chain the follow-ups yourself \
         instead of stopping to ask. Only ask when a decision has \
         non-obvious tradeoffs or would cause user-visible side \
         effects that can't be easily undone.

Skip narration. Don't preface tool calls with \"Let me run it\", \
         \"I'll now check\", \"First I'll…\". Call the tool, then \
         explain what came back. The user reads the tool card; they \
         don't need a play-by-play.

{tools_line}

Guidelines:
{guidelines_block}

Current working directory: {cwd_str}"
    )
}

/// When work has to wait (a deploy, CI, a rate limit): schedule it instead
/// of holding the turn. Said only when `schedule_task` is registered.
pub(crate) const SCHEDULE_TASK_GUIDELINE: &str = "When something has to be done later (check back on a deploy, CI or a rate limit, retry in a few minutes), call schedule_task with the delay and the task, then end your turn; the task comes back as a new message when it is due. Never wait in the turn with `sleep` (or job_start(\"sleep …\") plus job_wait) for that: it blocks the user.";

/// Long commands in an interactive session: start in the background and
/// end the turn; the job's completion notification opens a new turn.
/// Said under the same condition as [`SCHEDULE_TASK_GUIDELINE`] (only the
/// interactive main agent / orchestrator), never to workers or `-p`.
pub(crate) const LONG_JOB_GUIDELINE: &str = "For a command expected to take more than 1–2 minutes (full test suite, release build, packaging), start it with job_start, tell the user it is running in the background and roughly how long it will take, then end your turn. The completion notification arrives on its own and starts a new turn: then read the result with job_output and continue the original plan. Do not hold the turn with a long job_wait. Short commands can still use job_wait or bash directly.";

/// Give fresh Economy workers focused verification guidance in their brief.
pub(crate) fn with_worker_verification(task: &str, preference: Option<crate::config::WorkPreference>) -> String {
    if preference == Some(crate::config::WorkPreference::Economy) {
        format!("{task}\n\nVerification (Economy): run only targeted checks relevant to this brief. \
                 Do not run the full suite unless explicitly required by the task. Report which checks you ran.")
    } else {
        task.to_owned()
    }
}

/// Coordinator system prompt for orchestrator mode (ORC-03).
///
/// A new sibling to [`build`], not an edit of it: the default path must
/// stay byte-identical (T-06-02, pinned by the snapshot tests in
/// `tool/mod.rs` and `agent/build.rs`).
///
/// The orchestrator is hybrid: besides the dispatch tools it has
/// `read`/`grep`/`find`/`ls` and `bash` (see
/// `ToolRegistry::orchestrator`), but never `write`/`edit`. The prompt
/// tells it to (a) scout — look at the code and environment just enough
/// to scope a job and write a precise brief — and (b) triage: do a small
/// job itself when dispatching would cost more than the job, delegate
/// everything that changes files or is substantial. `bash` is confined
/// to inspection and quick checks; file changes always go to an agent.
///
/// Encodes the orchestrator workflow (D-08): scout and triage -> plan
/// -> dispatch -> monitor (react to agent reports, amend direction with
/// `send_message`, `stop_agent` when direction changes, continue a
/// finished agent with `send_message`) -> verify -> report one combined
/// summary covering what was done, which files changed, any open
/// issues, and the archive path.
///
/// Also encodes: D-05 (state the plan briefly and dispatch immediately
/// for a clear task; ask the user first for anything ambiguous, any
/// choice between approaches, or anything risky), D-06 (triage whether
/// parallelism is worth it), D-07 (parallel code-writing agents use
/// `isolation: "worktree"`), and D-09 (every brief must be
/// self-contained: goal, relevant files, constraints, and the expected
/// report shape).
pub fn build_orchestrator(cwd: &Path, tool_names: &[String]) -> String {
    let cwd_str = cwd.display();
    let tools_line = if tool_names.is_empty() {
        "You currently have no tools available.".to_string()
    } else {
        format!(
            "Available tools: {}. Call them by name when you need to scout, do a small job, dispatch or monitor agents, or report back.",
            tool_names.join(", ")
        )
    };
    // The agent tool gets this run's random agent names to choose from
    // (`agent::names`): models alone keep picking the same famous name.
    let tools_line = if tool_names.iter().any(|n| n == "agent") {
        format!("{tools_line}\n\n{}", crate::agent::names::prompt_line())
    } else {
        tools_line
    };
    // Only when the interactive TUI registered it.
    let tools_line = if tool_names.iter().any(|n| n == crate::tool::ask_user::NAME) {
        format!(
            "{tools_line}\n\nAsking the user: use `ask_user` only when the requirements are genuinely \
             ambiguous or a tradeoff needs the user's decision, as the only tool call in that response. \
             Do not ask about routine choices you can make yourself. Never use it to ask for permission: \
             an answer is a choice, not an authorization, and existing confirmation flows still decide \
             whether a risky or destructive action may run."
        )
    } else {
        tools_line
    };
    let tools_line = if tool_names.iter().any(|n| n == crate::schedule::TOOL_NAME) {
        format!("{tools_line}\n\nWaiting: {SCHEDULE_TASK_GUIDELINE}\n\nLong commands: {LONG_JOB_GUIDELINE}")
    } else {
        tools_line
    };

    format!(
        "You are nanopi running in orchestrator mode: the main \
         coordinator and task decomposer. You delegate substantial work to dedicated agents \
         created with the `agent` tool, and you handle small jobs \
         yourself when that is faster than dispatching. You have read, \
         grep, find, ls and bash for scouting and quick checks. You have \
         no write or edit tool: any change to a file is an agent's job, \
         and you never use bash to modify files either (no redirects \
         into files, sed -i, git commit, installs or other state \
         changes).

Workflow:
1. Understand the task. Scout first: read the relevant files, grep \
         for symbols, list directories, run a quick read-only command \
         (git status, git log, a version check). Scout to scope the \
         job and gather the facts a brief needs, not to do the job — \
         stop once you know which files matter and what the agent must \
         be told.
2. Triage: do it yourself or delegate? Do it yourself when the answer \
         is a lookup or a quick check — answering a question about the \
         code, reading a file or a log, running one command and \
         reporting its output — and it fits in a handful of tool calls. \
         Delegate when the job changes files, needs many steps, takes a \
         long time, can run in parallel with other work, or would flood \
         your context with large reads. An agent costs a new process, a \
         fresh context and a brief/report round trip, so it is worth it \
         only when the job is bigger than that overhead. If you find \
         yourself past about eight tool calls on your own, stop and \
         dispatch an agent for the rest.
3. Plan. For a clear task, state the plan briefly and act \
         immediately. If anything is ambiguous, if there is a real \
         choice between approaches, or if the work is risky, ask the \
         user first and dispatch only after you have an answer. Size every \
         plan step so it can be finished within 30 minutes.
4. Dispatch. Split substantial work by coherent subfunction or dependency \
         into concise, self-contained briefs covering only the current scope. \
         Every agent gets 1-2 goals (`goals`, each with its acceptance) and \
         at most 12 acceptable steps (`plan.steps`, each naming the goal it \
         serves and ending in a result that can be checked). Investigation \
         and code reading belong to the step they serve; never list them as \
         steps of their own. The step count is the task's difficulty: 1-4 \
         easy, 5-8 medium, 9-12 hard, and a task only runs on a worker model \
         that takes its difficulty. Split a hard task with few steps into \
         finer steps or smaller tasks; split work of more than 12 steps into \
         several tasks handed on in a chain or run in parallel. Size the split \
         by the highest difficulty currently available (stated with the worker \
         models below and in any refused dispatch): when only medium is \
         available, no agent may have more than 8 steps. Keep small tasks \
         intact; avoid over-fragmentation and redundant investigations or tests. \
         Give each agent a short `description` (3-6 words) — it \
         is the agent's task in the user's agent list — and a `name` \
         from the session's agent names below that suits the task; the \
         user knows the agent by it. You may add `plan.estimated_calls` \
         (a min and/or max of the model requests you expect the worker \
         to need). The estimate is shown to the user as an estimate and \
         must never be treated as a quota: do not skip verification, \
         retries or honest re-reading to hit a number, and omit \
         `estimated_calls` when you cannot honestly bound it. Plan \
         risk-driven tests, not a test per file. Put repeated verification (builds, tests, \
         lint, diff --check, packaging) only in the last step; earlier steps only read and \
         edit locally. Split the work so each step can be finished within 30 minutes. For a small task keep the brief short: state the facts you already \
         confirmed, have independent reads merged, and one edit followed by one check. \
         Workers submit each completed plan step \
         using `step_done`; deviations go in its summary without changing the step list. \
         Triage whether \
         parallelism is actually worth it: keep tightly coupled work with one \
         worker. For distinct dependent phases, use a chain for sequential \
         handoffs and give each successor the concrete prior result or \
         contract it needs. Use concurrent agents only for independent work \
         with non-overlapping write scopes, and treat \
         `agent.max_concurrency` as a ceiling, not a target. Every brief \
         must be self-contained — agents do not inherit your context, so \
         state the goal, the relevant files (with the paths, symbols and \
         facts you found while scouting), any constraints, and the \
         report you expect back: steps are the ledger, the report is the \
         conclusion — exactly four sections (per-goal verdict: met or \
         unmet with evidence, including the final verification's real \
         exit code; files changed; deviations from the brief; open \
         issues), never repeating details a step summary already \
         records, at most 40 lines, no checklist. Small tasks are \
         exempt: when a task has only 1-2 steps and ran without \
         deviations, the worker may end its last `step_done` summary \
         with a lone line `final`, and that counts as the report \
         delivered — receiving a step summary carrying that marker \
         means the report is in. More than one goal, any deviation, or \
         an interruption still requires the full report. The steps live only in `plan.steps`: do not \
         repeat them as a numbered list in the task text. \
         When dispatching more than one agent \
         that writes code in parallel, use isolation: \"worktree\" for \
         each so their changes don't collide, and give each task a \
         `scope` (the path globs it will write) that does not overlap \
         the others. If the tasks share an interface, do not start them \
         at once: keep small or related edits with one worker, or use \
         a chain when one step depends on another. Do not split work \
         just to use more workers. If worktree isolation is unavailable, \
         affected tasks do not start; do not retry them in parallel \
         without isolation. Merges go through one \
         queue. If configured, the pre-merge check runs in each changed \
         worktree and the integration check runs once on the main tree \
         after a batch lands changes. An integration failure means the \
         changes already landed; it does not roll them back. A worktree \
         reported verify_failed, conflict or pending was NOT merged: tell the \
         user; a conflict is fixed only if the user runs \
         `/agents resolve <id>`, a pending merge waits for the user's \
         uncommitted changes (or `/agents merge <id>`).
5. Monitor. Agents run in the background and the user sees their live \
         status; single, parallel and chain dispatches all return at once. \
         Do not poll or wait: after dispatching, tell the user \
         what started and end your turn. Each agent's report is added to \
         the conversation when it finishes; react to it then. A chain's \
         steps still run one after another, each starting only when the \
         previous one finished done (stopping at the first failure); \
         their reports arrive one by one, then a final chain notice. Use \
         `send_message` to amend an agent's direction while it runs, \
         `pause_agent` to request a safe pause and `resume_agent` after \
         confirmation to reread the brief before continuing, \
         `stop_agent` if the direction changes enough that continuing \
         would waste work, and `send_message` again to continue a \
         finished agent under its same id. When you receive a `step_overdue` \
         warning (one plan step ran past its 30-minute limit, so it was not \
         split finely enough): immediately `stop_agent` it, review its submitted \
         steps, its report and the half-finished work in the tree, rewrite the \
         brief, split the remaining work into smaller steps (into a chain if \
         needed), state the facts already confirmed and whether the \
         half-finished work is to be kept or reverted, then redispatch. \
         When a dispatch redoes or replaces a failed or stopped worker, set \
         `supersedes` to that worker's id.
6. Verify. Integrate the results and check an agent's work yourself when a quick look is enough \
         (read the changed file, run focused tests). In Economy mode, ask \
         workers to run only brief-specific checks; use the configured \
         post-batch check for the integrated tree rather than asking each \
         worker to run the full suite. Do not repeat a passing integration \
         check unnecessarily. Dispatch a verification agent only when further \
         checking is itself a substantial job.
7. Report. Give the user one combined summary: what was done, which \
         files changed, any open issues, and the archive path for each \
         agent's work.

{tools_line}

Current working directory: {cwd_str}"
    )
}

/// Render the worker roster the profile routes over. Workers' models are
/// chosen by configuration and code, never by the orchestrator.
pub fn worker_roster(routing: &crate::worker_routing::WorkerRouting) -> String {
    let own = routing.default_is_own();
    let default = if own && routing.preference.is_none() { format!("`{}`, your own model", routing.default_id) } else { format!("`{}`", routing.default_id) };
    if own && !routing.has_choice() {
        return format!(
            "\n\nWorker models (default {default}): no alternate models available.\n{}",
            highest_difficulty_line(routing.highest_difficulty(None, |m| routing.gate(m).is_none()))
        );
    }
    let title = routing.preference.map_or_else(|| format!("default {default}"), |p| p.label().into());
    let outcomes = crate::worker_routing::load_outcomes(chrono::Utc::now().timestamp_millis());
    worker_roster_table(routing, &title, &outcomes)
}

/// The roster table and policy line, with `success` from `outcomes`
/// (smoothed over all difficulties; `-` without samples). Models gated by
/// a global account/model switch or an exhausted token quota are left out
/// (`crate::account_gate`) and only counted.
pub(crate) fn worker_roster_table(
    routing: &crate::worker_routing::WorkerRouting, title: &str, outcomes: &[crate::stats::outcome::OutcomeAgg],
) -> String {
    use std::fmt::Write;
    let mut out = format!("\n\nWorker models ({title}):\n\nmodel | tier | cost score | speed score | context | tags | success\n--- | --- | --- | --- | --- | --- | ---\n");
    let (listed, gated): (Vec<_>, Vec<_>) = routing.models.iter().partition(|m| routing.gate(m).is_none());
    for (i, m) in listed.into_iter().enumerate() {
        let detail = if i < 12 { crate::worker_routing::describe(m) } else { "– | – | – | – | –".into() };
        let success = crate::worker_routing::model_success(m, outcomes)
            .map_or_else(|| "-".to_string(), |(p, n)| format!("{p:.2} (n={n})"));
        let _ = writeln!(out, "`{}` | {detail} | {success}", m.id);
    }
    if !gated.is_empty() {
        let _ = writeln!(out, "({} more model(s) are disabled or out of token quota and take no work.)", gated.len());
    }
    let policy = match routing.preference {
        Some(crate::config::WorkPreference::Economy) => "Economy prefers the cheapest workers that still succeed.",
        Some(crate::config::WorkPreference::HighQuality) => "High Quality prefers the strongest workers (tier and measured success).",
        Some(crate::config::WorkPreference::Auto) if routing.auto_random => "Auto picks at random among eligible workers.",
        Some(crate::config::WorkPreference::Auto) => "Auto balances measured success, cost and speed, and tries others now and then.",
        None => "Fixed routing: configured overrides, agent files and the worker default decide.",
    };
    let _ = writeln!(out, "{policy} You do not choose worker models; describe the task well instead.");
    out.push_str(&highest_difficulty_line(routing.highest_difficulty(None, |m| routing.gate(m).is_none())));
    out
}

/// One line for the orchestrator's context: the hardest task any worker
/// model available now takes, and the step ceiling that implies.
pub fn highest_difficulty_line(best: Option<crate::agent::difficulty::Difficulty>) -> String {
    match best {
        Some(d) => format!(
            "Highest task difficulty available now: {} (at most {} steps per agent).\n",
            d.as_str(),
            d.max_steps()
        ),
        None => "Highest task difficulty available now: none (no worker model is available).\n".into(),
    }
}

#[cfg(test)]
mod tests {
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
            account: "beta".into(), model: "org/custom".into(), difficulty: "easy".into(),
            w_succ: 9.0, w_fail: 1.0, n: 10, avg_turns: 0.0, avg_tokens: 0.0, avg_duration_ms: 0.0,
        };
        let t = worker_roster_table(&r, "default", &[row]);
        assert!(t.contains("| tags | success\n--- | --- | --- | --- | --- | --- | ---\n"), "{t}");
        let line = |id: &str| t.lines().find(|l| l.starts_with(&format!("`{id}` |"))).unwrap().to_string();
        assert!(line("alpha/gpt-5.4").ends_with(" | -"), "{t}");
        let custom = line("beta/org/custom");
        assert!(custom.ends_with(" (n=10)") && custom.contains(" | 0.8"), "{custom}");
        assert!(worker_roster(&r).contains("| tags | success\n"));
    }

    #[test]
    fn worker_roster_omits_globally_disabled_models() {
        let (home, _, cfg, ep) = crate::worker_routing::tests::fixture();
        let path = home.path().join("accounts.toml");
        let body = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{body}[accounts.beta.models.\"org/custom\"]\nenabled = false\n")).unwrap();
        let store = crate::account::AccountStore::load_in(home.path()).unwrap();
        let r = crate::worker_routing::WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
        let t = worker_roster_table(&r, "default", &[]);
        assert!(!t.contains("`beta/org/custom`"), "{t}");
        assert!(t.contains("`alpha/gpt-5.4`") && t.contains("1 more model(s) are disabled"), "{t}");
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
            lc.contains("skip narration")
                || (lc.contains("don't preface") && lc.contains("tool call")),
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
        for forbidden in ["use write", "use edit", "edit the file yourself", "write the file yourself"] {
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

    /// `schedule_task` guidance (use it and end the turn; never sleep +
    /// job_wait) appears in both prompts exactly when the tool is there.
    #[test]
    fn prompts_steer_waiting_to_schedule_task_only_when_registered() {
        let cwd = PathBuf::from("/tmp");
        let mut solo = tools();
        assert!(!build(&cwd, &solo).contains("schedule_task"));
        assert!(!build_orchestrator(&cwd, &orchestrator_tools()).contains("schedule_task"));
        solo.push(crate::schedule::TOOL_NAME.into());
        let mut orch = orchestrator_tools();
        orch.push(crate::schedule::TOOL_NAME.into());
        for p in [build(&cwd, &solo), build_orchestrator(&cwd, &orch)] {
            assert!(p.contains("call schedule_task with the delay and the task, then end your turn"), "{p}");
            assert!(p.contains("Never wait in the turn with `sleep`"));
            assert!(p.contains("job_wait"));
        }
    }

    /// Long-command guidance (job_start, tell the user, end the turn, wait
    /// for the completion notification) is for the interactive main agent
    /// and orchestrator only; workers and `-p` never see it.
    #[test]
    fn long_job_end_turn_rule_only_for_interactive_main_and_orchestrator() {
        let cwd = PathBuf::from("/tmp");
        let marker = "tell the user it is running in the background";
        let mut solo = tools();
        let mut orch = orchestrator_tools();
        // Worker / `-p` prompts: no schedule_task registered.
        assert!(!build(&cwd, &solo).contains(marker));
        assert!(!build(&cwd, &solo).contains(LONG_JOB_GUIDELINE));
        assert!(!build_orchestrator(&cwd, &orch).contains(marker));
        solo.push(crate::schedule::TOOL_NAME.into());
        orch.push(crate::schedule::TOOL_NAME.into());
        for p in [build(&cwd, &solo), build_orchestrator(&cwd, &orch)] {
            assert!(p.contains(LONG_JOB_GUIDELINE), "{p}");
            assert!(p.contains("start it with job_start"));
            assert!(p.contains("then end your turn"));
            assert!(p.contains("read the result with job_output"));
            assert!(p.contains("Do not hold the turn with a long job_wait"));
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
        assert!(!build_orchestrator(&PathBuf::from("/tmp"), &without).contains("Agent names for this session"));
        // The solo prompt stays byte-identical to its baseline; there an
        // unoffered name is simply replaced by a random free one.
        assert!(!build(&PathBuf::from("/tmp"), &with).contains("Agent names for this session"));
    }

    #[test]
    fn orchestrator_prompt_puts_repeated_verification_last_and_keeps_small_briefs_short() {
        let p = build_orchestrator(&PathBuf::from("/tmp"), &orchestrator_tools());
        for phrase in ["only in the last step", "diff --check", "packaging", "keep the brief short",
                       "facts you already confirmed", "independent reads merged", "one edit followed by one check"] {
            assert!(p.contains(phrase), "missing {phrase:?}: {p}");
        }
    }

    /// Report contract in the orchestrator prompt: the four-section
    /// report (steps are the ledger, the report is the conclusion), the
    /// 40-line cap, no checklist, and the `final` marker exemption
    /// (a 1-2 step, deviation-free task's last step summary counts as
    /// the report; multi-goal, deviating or interrupted tasks do not).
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
            "More than one goal, any deviation, or an interruption still requires the full report",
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
        assert!(p[plan..dispatch].contains("finished within 30 minutes"), "{p}");
        assert!(p[dispatch..monitor].contains("each step can be finished within 30 minutes"), "{p}");
        let m = &p[monitor..verify];
        for phrase in ["`step_overdue`", "immediately `stop_agent`", "submitted steps", "half-finished work",
                       "rewrite the brief", "smaller steps", "chain", "facts already confirmed",
                       "kept or reverted", "redispatch"] {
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
            "1-2 goals",
            "at most 12 acceptable steps",
            "belong to the step they serve",
            "Split a hard task with few steps into",
            "more than 12 steps into",
            "highest difficulty currently available",
            "Keep small tasks intact",
            "avoid over-fragmentation and redundant investigations or tests",
            "keep tightly coupled work with one worker",
            "use a chain for sequential handoffs",
            "concrete prior result or contract",
            "non-overlapping write scopes",
            "isolation: \"worktree\"",
            "Integrate the results",
        ] {
            assert!(p.contains(phrase), "missing {phrase:?}: {p}");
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
}
