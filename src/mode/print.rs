//! Print mode (`-p`) — non-interactive, output to stdout, exit on completion.
//!
//! See `docs/v0.5-research.md` §5 for the design.

use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::agent::loop_::Agent;
use crate::agent::permission::PermissionGate;
use crate::event::AgentEvent;
use crate::render::stdout::StdoutRenderer;
use crate::session::{self, SessionEntry};
use crate::settings;
use crate::tool::ToolRegistry;

/// What to print on stdout in `-p` mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Text,
    Json,
}

/// JSON envelope returned at the end of `-p --output json` mode.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct JsonEnvelope {
    pub session_id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<crate::provider::ErrorKind>,
    pub finish_reason: String,
    pub duration_ms: u64,
    pub usage: Value,
    pub messages: Vec<Value>,
    /// `completed` | `limit_reached` | `failed`. Absent on old readers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// `max_turns` | `token_budget` when `status == limit_reached`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<String>,
    /// The `--brief` path (the child's report lives there).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    /// `NANOPI_AGENT_ID` when running as an agent child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Error text when `status == failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Child-side (`agent` process) options for print mode.
#[derive(Debug, Clone, Default)]
pub struct ChildOptions {
    pub account: Option<String>,
    /// `--session-file`: exact transcript path; never the active session.
    pub session_file: Option<PathBuf>,
    /// `--max-turns`.
    pub max_turns: Option<u32>,
    /// `--token-budget`.
    pub token_budget: Option<u64>,
    /// `--brief`.
    pub brief: Option<PathBuf>,
    /// `NANOPI_AGENT_ID`.
    pub agent_id: Option<String>,
    /// Running as a child: `agent` is never registered (D-05).
    pub agent_mode: bool,
    /// This child was launched with a resolved, explicit provider endpoint.
    pub routed_child: bool,
    /// `--worker`: a backgrounded session's state (`crate::background`).
    /// Instead of one turn, run its goal and loop until done or stopped.
    pub worker: Option<crate::background::BgState>,
}

pub async fn run_print_mode(
    // `None` = no explicit `api_kind`; the vendor picks the transport.
    api_kind: Option<crate::provider::ApiKind>,
    // `config.provider` — explicit vendor id overriding the
    // base_url/model sniff.
    cfg_provider: Option<String>,
    base_url: &str,
    model: &str,
    api_key: &str,
    message: &str,
    output: OutputFormat,
    cwd: PathBuf,
    no_hooks: bool,
    approve: Option<bool>,
    continue_session: bool,
    session_id: Option<String>,
    fork_id: Option<String>,
    // `--session-id`: use this exact session, creating it if missing.
    exact_session_id: Option<String>,
    skill_load: crate::agent::build::SkillLoadPolicy,
    no_context_files: bool,
    prompt_overrides: crate::agent::prompt_override::PromptOverrides,
    // `config.inline_think_tags` — escape hatch for the inline
    // `<think>` splitter (on by default). `None` leaves it on.
    inline_think_tags: Option<bool>,
    // `--tools` allowlist. Empty = all built-in tools load.
    tools_allow: Vec<String>,
    // `--no-session`: ephemeral run. Nothing is persisted to
    // `~/.nanopi/sessions/` and this run never becomes the cwd's active
    // session. Mirrors PI's `SessionManager.inMemory` (`main.ts:367`).
    no_session: bool,
    child: ChildOptions,
) -> Result<i32> {
    let started = std::time::Instant::now();

    // `-p` is non-interactive/scriptable: suppress startup diagnostic
    // blocks (e.g. `[Extensions]`) that are TUI terminal chrome. Set
    // before extensions load so their notices never emit.
    crate::render::notice::set_quiet(true);

    // Resolve which session to use. For an ephemeral run there is nothing
    // to resolve — `--no-session` is incompatible with the resume flags
    // (rejected in main.rs) — so we go straight to a temp-file session.
    // `--session-file` (clap rejects it alongside every other selector):
    // open or create the transcript at that exact path.
    let session_file = match &child.session_file {
        Some(p) => Some((
            p.clone(),
            session::open_or_create_at(p, &cwd, model, base_url)
                .map_err(|e| anyhow::anyhow!("open session file {}: {e}", p.display()))?,
        )),
        None => None,
    };

    let choice = if no_session {
        None
    } else if let Some((p, (_, resumed))) = &session_file {
        Some(if *resumed {
            session::SessionChoice::Resume(p.clone())
        } else {
            // Fresh file already created above; handled specially below.
            session::SessionChoice::New
        })
    } else {
        // --fork > --session > --continue > new.
        Some(
            session::resolve_session(
                &cwd,
                continue_session,
                session_id.as_deref(),
                fork_id.as_deref(),
                exact_session_id.as_deref(),
            )
            .map_err(|e| anyhow::anyhow!("resolve session: {e}"))?,
        )
    };

    let (session_path, header) = match &choice {
        // Ephemeral: temp file, deleted at end of run. An explicit
        // --session-id is still honored as the id.
        None => session::new_ephemeral_session(&cwd, model, base_url, exact_session_id.as_deref())
            .map_err(|e| anyhow::anyhow!("create ephemeral session: {e}"))?,
        Some(session::SessionChoice::Resume(p)) => {
            // Reuse the existing session. We trust its recorded model /
            // base_url; if those are wrong the user can pass them again
            // via flags and the next turn will pick them up.
            let (h, _entries) = session::read_session(p)
                .map_err(|e| anyhow::anyhow!("read resumed session: {e}"))?;
            (p.clone(), h)
        }
        Some(session::SessionChoice::New) => match &session_file {
            Some((p, (h, _))) => (p.clone(), h.clone()),
            None => session::new_session(&cwd, model, base_url)
                .map_err(|e| anyhow::anyhow!("create session: {e}"))?,
        },
        Some(session::SessionChoice::NewWithId(id)) => {
            // PI warns here too — a typo'd --session-id silently starting
            // a fresh conversation instead of resuming is worth a line on
            // stderr (main.ts:390-399).
            eprintln!(
                "nanopi: no session found with id '{id}' for this directory; \
                 creating a new one with that id"
            );
            session::new_session_with_id(&cwd, model, base_url, Some(id))
                .map_err(|e| anyhow::anyhow!("create session: {e}"))?
        }
    };

    // Register this cwd's active session pointer (used by next --continue).
    // Skipped for ephemeral runs — they must leave no trace.
    // Also skipped for `--session-file`: a child's transcript must never
    // become the cwd's active session (research anti-pattern).
    if !no_session && session_file.is_none() {
        let _ = session::set_active_session(&cwd, &session_path);
    }

    // Session retention, best-effort, now that this run's session file
    // is known (and registered in `active`, so it is protected twice).
    // Skipped for ephemeral runs (their file is in the temp dir) and for
    // agent children (`--session-file`): the parent TUI or `-p` run
    // already pruned at its own startup, and a fan-out of children
    // should not each rescan the directory.
    if !no_session && session_file.is_none() {
        let cfg = crate::config::load_config(&cwd).unwrap_or_default().session_config();
        let _ = crate::session_gc::startup_prune(cfg, Some(&session_path));
    }

    // Build the agent.
    let vendor = crate::vendor::pick_vendor(cfg_provider.as_deref(), Some(base_url), model);
    let provider = if child.routed_child {
        let ep = crate::account::ResolvedEndpoint {
            model: model.into(), base_url: base_url.into(), api_key: api_key.into(),
            account_id: String::new(), provider: cfg_provider.clone(), api_kind: None,
            inline_think_tags, legacy_inline_key: false,
        };
        crate::provider::build_pinned(crate::provider::effective_kind(api_kind, Some(vendor.as_ref()), base_url), &ep, vendor)?
    } else {
        crate::provider::build(api_kind, base_url, api_key, model, Some(vendor), inline_think_tags)
    };
    let provider = crate::provider::latency::wrap(provider, crate::paths::nanopi_home(), child.account.as_deref().unwrap_or(""), model);
    let permission = PermissionGate::from_cli(no_hooks, approve);

    // Every `SettingsError` is a mistake in the user's own config —
    // unparseable TOML, or a matcher that provably can never fire.
    // Refusing to start is the only honest response: the fallback used
    // to be `HooksConfig::default()`, which drops *every* hook in the
    // file, not just the offending one. A `check-rm-rf.sh` veto hook
    // then silently stops running while the warning scrolls away —
    // zero protection with a one-line notice, the same failure shape
    // T2.4 was written to eliminate. Same severity as an unknown hook
    // event key, which has always been fatal.
    let hooks = settings::load_settings(&cwd).map_err(|e| anyhow::anyhow!("{e}"))?;

    // `--tools`: built-in names restrict the standard set; any other
    // name may be a WASM plugin tool, resolved once extensions load
    // (D-14). Unlisted plugin tools are never registered.
    //
    // `mcp__…` names are split off first and never reach that routing: they
    // would be filed as plugin candidates, and one that no loaded plugin
    // supplies is a hard "unknown tool" error below. Only a spawned child
    // honours them (its tools come from the parent over `mcp::ipc`); in
    // any other run they stay where they were, an unknown name.
    let (mcp_allow, non_mcp_allow) = if child.agent_mode {
        crate::mcp::proxy::split_mcp_names(&tools_allow)
    } else {
        (Vec::new(), tools_allow.clone())
    };
    let (builtin_allow, _, plugin_candidates) =
        crate::tool::split_tool_allowlist(&non_mcp_allow, &[]);
    let mut registry = if tools_allow.is_empty() {
        if child.agent_mode {
            ToolRegistry::standard()
        } else {
            ToolRegistry::standard_with_control()
        }
    } else if builtin_allow.is_empty() {
        ToolRegistry::new()
    } else {
        ToolRegistry::standard_with_allowlist(&builtin_allow).map_err(|e| anyhow::anyhow!("{e}"))?
    };
    if !tools_allow.is_empty() {
        // The MCP names ride along in the allowlist because
        // `register_external` is also how the proxies below get in, and
        // it drops anything the allowlist does not name. `--tools` listed
        // them, so that is what the allowlist should say.
        let mut allowed = plugin_candidates.clone();
        allowed.extend(mcp_allow.iter().cloned());
        registry.set_plugin_allowlist(&allowed);
    }
    // Depth 1 (D-05): a child never gets the agent tool, even if the
    // parent listed it. CTL control tools (T-04-06) are stripped the
    // same way — belt and suspenders on top of them never being in
    // `standard()`/`standard_with_allowlist()` to begin with.
    if child.agent_mode {
        registry.remove("agent");
        for t in crate::tool::agent::CONTROL_TOOLS {
            registry.remove(t);
        }
    }

    // v0.11.0: `tool_exec_mode` + `[[extensions]]` live in config.toml,
    // which isn't threaded through this function's parameter list.
    // Re-read it here rather than widening the signature; a parse
    // failure already surfaced above via load_settings, so fall back
    // to defaults quietly instead of double-reporting.
    let cfg_for_build = crate::config::load_config(&cwd).unwrap_or_default();

    // Read `models.json` if the user has one, but never create or
    // refresh it: a scripted `-p` run must not write files as a side
    // effect. The TUI owns materialising it.
    if child.agent_mode { crate::model_catalogue::init(false); }

    // Connect `mcp.json` servers and register their tools. A spawned
    // child agent is told apart by `agent_mode` (`--brief` /
    // `NANOPI_AGENT_ID`, both always set by `tool::agent`'s spawn) and
    // gets an empty manager: connecting from every child would start
    // `max_concurrency x servers` processes (option B in `docs/mcp.md`,
    // rejected). `--tools` also gets an empty manager — see
    // `manager::skip_reason`. Registered into the standard registry only;
    // print mode never applies orchestrator mode (D-01).
    let mcp = crate::mcp::manager::McpManager::start_for_session(
        if child.agent_mode {
            crate::mcp::manager::SessionKind::ChildAgent
        } else {
            crate::mcp::manager::SessionKind::Print
        },
        &tools_allow,
    )
    .await;
    mcp.register_into(&mut registry);
    // A child's MCP tools: stand-ins that call through the parent. After
    // the allowlist is set (they pass it) and before the registry moves
    // into the Agent. A child with *only* MCP tools has no built-ins by
    // here: `builtin_allow` is empty, so the registry started empty.
    crate::mcp::proxy::register_proxies(&mut registry, &mcp_allow).await;
    // Covers the exits that never reach the `shutdown` below: SIGTERM
    // (`main.rs` drops this whole future) and every early return. See
    // `McpManager::kill_now` for why drop-based cleanup is not enough.
    let _mcp_kill_guard = mcp.kill_on_drop();
    // The socket child agents reach those servers through (`mcp::ipc`).
    // `None` for a child itself, whose manager is empty. Held so SIGTERM
    // and early returns remove it too.
    #[cfg(unix)]
    let _mcp_ipc = crate::mcp::ipc::start_for_session(&mcp);

    // D-01: print mode never restricts its tool registry or prompt based
    // on `experimental.orchestrator` (on by default for the TUI) — a
    // scripted `-p` run must never be silently limited to the
    // orchestrator's dispatch-only tool set (Pitfall 5).

    // If we resumed an existing session, hydrate the Agent with its
    // history (so the model sees prior turns). Otherwise start fresh.
    use crate::agent::build::{print_skill_diagnostics, AgentBuildInputs};
    let agent = if let Some(session::SessionChoice::Resume(_)) = &choice {
        let mut a = Agent::load_session(&session_path, &cwd)
            .map_err(|e| anyhow::anyhow!("load session: {e}"))?;
        let diags = a.hydrate_resumed(
            provider,
            registry,
            permission,
            hooks,
            model.to_string(),
            base_url.to_string(),
            api_key.to_string(),
            skill_load,
            no_context_files,
            prompt_overrides,
            &cfg_for_build.extensions,
        );
        print_skill_diagnostics(&diags);
        a
    } else {
        let (a, diags) = Agent::build_fresh(AgentBuildInputs {
            cwd: cwd.clone(),
            registry,
            provider,
            session_path: session_path.clone(),
            session_id: header.id.clone(),
            permission,
            hooks,
            model: model.to_string(),
            base_url: base_url.to_string(),
            api_key: api_key.to_string(),
            skill_load,
            no_context_files,
            prompt_overrides,
            initial_follow_up: None,
            tool_exec_mode: cfg_for_build.tool_exec_mode(),
            tool_exec_overrides: cfg_for_build.tool_exec_overrides.clone(),
            extensions: cfg_for_build.extensions,
        });
        print_skill_diagnostics(&diags);
        a
    };
    let mut agent = agent;

    // Any `--tools` name that is neither built-in nor a loaded plugin
    // tool is a hard error, same as before plugins were allowed.
    let loaded_plugins = agent.registry.plugin_tool_names();
    let (_, _, unknown) = crate::tool::split_tool_allowlist(&plugin_candidates, &loaded_plugins);
    if !unknown.is_empty() {
        let mut valid = ToolRegistry::standard().names();
        valid.extend(loaded_plugins);
        anyhow::bail!(
            "unknown tool {:?} in --tools; valid tools: {}",
            unknown[0],
            valid.join(", ")
        );
    }

    // Child limits bound the whole run, including the brief self-check
    // turns (CR-01), not each `run_turn` call.
    if child.brief.is_some() || child.max_turns.is_some() || child.token_budget.is_some() {
        agent.set_run_scoped_limits(true);
    }
    if let Some(n) = child.max_turns {
        agent.set_max_turns(n);
    }
    if child.token_budget.is_some() {
        agent.set_token_budget(child.token_budget);
    }

    // Fire session_start hooks before the first turn.
    agent.fire_session_start("startup").await;

    // `--brief` (RT-09): the brief file is the task; a positional
    // message, if any, follows it.
    let brief_path = child.brief.clone();
    // WR-05: the brief is read once; the same content seeds both the
    // task text and the first watcher's amendment baseline.
    let mut brief_content: Option<String> = None;
    let mut progress = None;
    let task = match &brief_path {
        Some(p) => match std::fs::read_to_string(p) {
            Ok(b) => {
                let t = if message.trim().is_empty() {
                    b.clone()
                } else {
                    format!("{b}\n\n{message}")
                };
                // One progress basis (task steps > plan steps > self-declared
                // > none for a one-step plan); the strip reads the same one.
                let basis = crate::agent::brief::progress_basis(&b, p.parent());
                brief_content = Some(b);
                match p.parent() {
                    Some(dir) => {
                        progress = Some(crate::agent::steps::Reporter::new(dir, basis.steps().len()));
                        // Compaction re-appends the plan and format from disk.
                        crate::agent::compact::set_pinned_brief(Some(p.clone()));
                        t + &basis.instruction()
                    }
                    None => t,
                }
            }
            // WR-01: an unreadable brief is fatal — never run an empty task.
            Err(e) => {
                let reason = format!("cannot read brief {}: {e}", p.display());
                agent.fire_session_shutdown("quit").await;
                if output == OutputFormat::Json {
                    let envelope = JsonEnvelope {
                        session_id: header.id.clone(),
                        model: model.to_string(),
                        account: child.account.clone(),
                        error_kind: Some(crate::provider::ErrorKind::Other),
                        finish_reason: "error".into(),
                        duration_ms: started.elapsed().as_millis() as u64,
                        usage: json!({}),
                        messages: Vec::new(),
                        status: Some("failed".into()),
                        agent_id: child.agent_id.clone(),
                        error: Some(reason),
                        ..Default::default()
                    };
                    println!("{}", serde_json::to_string(&envelope)?);
                    if no_session {
                        let _ = std::fs::remove_file(&session_path);
                    }
                    return Ok(1);
                }
                if no_session {
                    let _ = std::fs::remove_file(&session_path);
                }
                anyhow::bail!(reason);
            }
        },
        None => message.to_string(),
    };

    // `-p "/goal <condition>"`: run turns until an evaluator judges the
    // condition met (`crate::goal`), all in this one invocation. Only
    // for a user's own run — a brief-driven agent has its own
    // self-check.
    let mut task = task;
    let mut goal: Option<(String, Box<dyn crate::agent::loop_::Provider>, crate::goal::Agreement)> = None;
    if brief_path.is_none() {
        if let Some(rest) = goal_arg(&task) {
            match crate::goal::parse_args(rest) {
                Ok(crate::goal::GoalCmd::Set(condition)) => {
                    let eval_model = std::env::var("NANOPI_GOAL_MODEL")
                        .ok()
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or_else(|| model.to_string());
                    let evaluator = crate::provider::build(
                        api_kind,
                        base_url,
                        api_key,
                        &eval_model,
                        Some(crate::vendor::pick_vendor(cfg_provider.as_deref(), Some(base_url), &eval_model)),
                        inline_think_tags,
                    );
                    let evaluator = crate::provider::latency::wrap(evaluator, crate::paths::nanopi_home(), child.account.as_deref().unwrap_or(""), &eval_model);
                    // No interview in a `-p` run: nobody can answer a
                    // dialog. The agreement is derived from the
                    // condition here (or supplied complete through
                    // NANOPI_GOAL_CRITERIA), announced on stderr, and
                    // carried by every prompt and verdict — so the run
                    // never waits and never claims a criterion nobody
                    // could evidence.
                    let facts = crate::goal::scout(&cwd);
                    let criteria = match std::env::var("NANOPI_GOAL_CRITERIA") {
                        Ok(v) if !v.trim().is_empty() => match crate::goal::parse_criteria(&v) {
                            Ok(c) => Some(c),
                            Err(e) => anyhow::bail!("{e}"),
                        },
                        _ => None,
                    };
                    let supplied = criteria.is_some();
                    let agreement = crate::goal::implicit_agreement(&condition, &facts, criteria);
                    for l in agreement.lines() {
                        eprintln!("{l}");
                    }
                    // The one thing a headless run cannot do is ask what
                    // would prove the goal done. Say plainly what will be
                    // judged instead of leaving it to the evaluator.
                    if !supplied && crate::goal::named_check(&condition).is_none() {
                        eprintln!(
                            "◎ the condition names no check, so the goal is judged on output that shows it \
                             — set NANOPI_GOAL_CRITERIA (one `requirement => evidence` per line) to be exact"
                        );
                    }
                    task = crate::goal::kickoff_prompt_with(&condition, Some(&agreement));
                    goal = Some((condition, evaluator, agreement));
                }
                Ok(_) => anyhow::bail!("in a -p run /goal needs a condition: /goal <condition>"),
                Err(e) => anyhow::bail!("{e}"),
            }
        }
    }

    // `--worker`: the goal check needs its own provider, like `/goal`.
    let worker = child.worker.clone();
    let worker_eval: Option<Box<dyn crate::agent::loop_::Provider>> = worker.as_ref().map(|_| {
        let eval_model = std::env::var("NANOPI_GOAL_MODEL")
            .ok()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| model.to_string());
        let provider = crate::provider::build(
            api_kind,
            base_url,
            api_key,
            &eval_model,
            Some(crate::vendor::pick_vendor(cfg_provider.as_deref(), Some(base_url), &eval_model)),
            inline_think_tags,
        );
        crate::provider::latency::wrap(provider, crate::paths::nanopi_home(), child.account.as_deref().unwrap_or(""), &eval_model)
    });
    let is_worker = worker.is_some();

    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    // CR-01: a plain top-level `select!` in `main.rs` racing the whole
    // `print_fut` against `ctrl_c()` always won (a bare `ctrl_c().await`
    // has no way to lose that race once the signal fires), which tore
    // down this entire future via `Drop` before the drain-window logic
    // below ever got a chance to run gracefully. Instead, run a listener
    // *inside* this future that never competes with `print_fut` itself —
    // it only flips a flag and asks already-tracked background agents to
    // stop. That makes Ctrl-C at any point during the run (not just the
    // drain window) reach `stop_all()`, so no background child is ever
    // orphaned by a stray SIGINT.
    let ctrl_c_interrupted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_pause = brief_path.as_deref().map(super::worker_pause::WorkerPause::new);
    let worker_cancel = worker_pause
        .as_ref()
        .map(|_| tokio_util::sync::CancellationToken::new());
    let ctrl_c_task = {
        let worker_cancel = worker_cancel.clone();
        let flag = ctrl_c_interrupted.clone();
        let mcp = mcp.clone();
        tokio::spawn(async move {
            loop {
                if tokio::signal::ctrl_c().await.is_err() {
                    return;
                }
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                if let Some(cancel) = &worker_cancel {
                    cancel.cancel();
                }
                if let Some(reg) = crate::agent_registry::global() {
                    reg.stop_all();
                }
                // Channel first, so nothing starts a call into servers
                // that are about to stop.
                #[cfg(unix)]
                crate::mcp::ipc::shutdown_global();
                // Servers die with the agents, not whenever the turn
                // happens to finish: this listener replaces the default
                // SIGINT disposition, so nothing else on this path
                // would stop them, and a Ctrl-C that left a browser or
                // database process running would be the same bug
                // `stop_all` exists to prevent for agents. A tool call
                // still in flight then fails in-band instead of
                // blocking an interrupted run.
                mcp.shutdown().await;
            }
        })
    };
    let agent_task = {
        let mut agent = agent; // move
        let brief_path = brief_path.clone();
        let goal_interrupted = ctrl_c_interrupted.clone();
        tokio::spawn(async move {
            let pause = worker_pause.as_ref().zip(worker_cancel.as_ref());
            let mut r = match (worker, worker_eval.as_ref(), pause, brief_content.as_deref()) {
                (Some(st), Some(ev), _, _) => {
                    let home = crate::paths::nanopi_home().unwrap_or_else(|| PathBuf::from("."));
                    // Boxed: `run_worker`'s state machine would otherwise
                    // be inlined into this block, which already carries the
                    // whole D-07 drain and is polled on a 2 MB worker stack.
                    let done = Box::pin(crate::background::run_worker(&mut agent, &tx, ev.as_ref(), &home, st)).await;
                    Ok(format!("background worker finished: {}", done.status.as_str()))
                }
                (_, _, Some((pause, cancel)), Some(content)) => {
                    agent
                        .run_brief_turn(task.as_str(), &tx, cancel.clone(), pause.watch(content), pause)
                        .await
                }
                _ => agent.run_turn(task.as_str(), &tx, None, None).await,
            };
            if let Some((condition, evaluator, agreement)) = goal.as_ref() {
                // Boxed for the same reason as `run_worker` above.
                r = Box::pin(run_goal(&mut agent, condition, agreement, evaluator.as_ref(), r, &tx, &goal_interrupted)).await;
            }
            let mut limit = agent.last_limit_hit();
            // The task's final answer. Self-check turns below overwrite
            // `r`, so keep it for the report summary.
            let answer: Option<String> = r.as_ref().ok().cloned();
            let mut checklist_reply: Option<String> = None;
            // Bounded self-check (D-11, T-01-16): at most
            // SELF_CHECK_TURNS extra turns, none after a limit or error.
            if let (Some(p), Some((pause, cancel))) = (brief_path.as_ref(), pause) {
                for _ in 0..SELF_CHECK_TURNS {
                    if r.is_err() || limit.is_some() {
                        break;
                    }
                    // One read feeds both the prompt and the watcher
                    // baseline, so no amendment falls between them (WR-05).
                    let current = match std::fs::read_to_string(p) {
                        Ok(brief) => brief,
                        Err(e) => {
                            r = Err(std::io::Error::new(
                                e.kind(),
                                format!("cannot reread brief {}: {e}", p.display()),
                            )
                            .into());
                            break;
                        }
                    };
                    let prompt = self_check_prompt(&current);
                    r = agent
                        .run_brief_turn(
                            prompt.as_str(), &tx, cancel.clone(), pause.watch(&current), pause,
                        )
                        .await;
                    limit = agent.last_limit_hit();
                    match &r {
                        Ok(text) => {
                            checklist_reply = Some(text.clone());
                            if !has_open_items(text) {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
            // D-07: never exit with agents still running. Skipped
            // entirely when none are tracked, so a `-p` run with zero
            // background agents pays nothing extra. The top-level
            // `ctrl_c_task` above (CR-01) stops every tracked agent on
            // Ctrl-C regardless of which `wait_background()` call below
            // is pending — or whether neither is pending yet, closing the
            // gap where a Ctrl-C during the main turn left no handler
            // installed at all. Both waits below are therefore plain
            // (unconditional) awaits: once `stop_all()` has cancelled the
            // tracked tasks, they unwind promptly and the await simply
            // observes that (WR-02: this uniformly covers the *second*
            // wait too, which previously had no Ctrl-C race at all).
            let mut interrupted = false;
            let mut extra_reports_appendix: Option<String> = None;
            if let Some(reg) = crate::agent_registry::global() {
                if reg.has_background() {
                    // `ctrl_c_task`'s own `stop_all()` call (fired the
                    // instant Ctrl-C arrives) can race a dispatch that
                    // registers in the registry moments later — if Ctrl-C
                    // lands between the tool call starting and the entry
                    // being registered, that first `stop_all()` finds
                    // nothing and is a no-op. Re-issue it here, now that
                    // `has_background()` is true, to close that window:
                    // if the flag is already set, this agent was always
                    // meant to be stopped.
                    if ctrl_c_interrupted.load(std::sync::atomic::Ordering::SeqCst) {
                        reg.stop_all();
                    }
                    reg.wait_background().await;
                    if ctrl_c_interrupted.load(std::sync::atomic::Ordering::SeqCst) {
                        interrupted = true;
                    }
                    if !interrupted {
                        if let Some(text) = reg.take_reports() {
                            // Bounded to exactly one extra main turn
                            // (T-04-09): whatever this turn itself
                            // launches is awaited below but never given
                            // a turn of its own — any further reports
                            // are appended to report.md verbatim.
                            let extra = agent.run_turn(text.as_str(), &tx, None, None).await;
                            if r.is_ok() {
                                if let Err(e) = extra {
                                    r = Err(e);
                                }
                            }
                            limit = limit.or_else(|| agent.last_limit_hit());
                            // Same re-issue as above: the extra turn may
                            // have just registered a fresh background
                            // dispatch that a Ctrl-C from *before* this
                            // turn started never got to stop.
                            if ctrl_c_interrupted.load(std::sync::atomic::Ordering::SeqCst) {
                                reg.stop_all();
                            }
                            reg.wait_background().await;
                            if ctrl_c_interrupted.load(std::sync::atomic::Ordering::SeqCst) {
                                interrupted = true;
                            }
                            extra_reports_appendix = reg.take_reports();
                        }
                    }
                }
                // Job notices (a7's open issue) queue through the same
                // outbox (`JobManager::default_notifier` → `push_entry`)
                // but register no background agent, so the drain above —
                // gated on `has_background()` — never runs for a `-p` run
                // whose only side channel was `job_start`. Give jobs the
                // model never `job_wait`ed on a bounded moment to finish
                // (their notices queue on exit), then drain here — after
                // the (skipped) agent drain, before session_end — so any
                // notice still pending is printed with the answer.
                crate::tool::job::wait_all_session_jobs(std::time::Duration::from_secs(2)).await;
                if let Some(text) = reg.take_reports() {
                    eprintln!("{text}");
                }
            }
            // Fire session_end regardless of turn outcome so cleanup
            // hooks (e.g. flush metrics) always run.
            agent.fire_session_shutdown("quit").await;
            if let Some((pause, cancel)) = pause {
                if r.is_ok() {
                    if let Err(e) = agent
                        .worker_pause_checkpoint(Some(pause), Some(cancel))
                        .await
                    {
                        r = Err(e);
                    }
                }
                interrupted |= cancel.is_cancelled();
            }
            let turns = agent.turn_count;
            let tokens = (agent.usage_total.input_tokens as u64)
                + (agent.usage_total.output_tokens as u64);
            let files_changed = files_changed_from(&agent.context.messages);
            (
                r,
                limit,
                checklist_reply,
                answer,
                turns,
                tokens,
                agent.usage_total,
                files_changed,
                interrupted,
                extra_reports_appendix,
            )
        })
    };

    let mut renderer = StdoutRenderer::new();
    // Spinner only in text mode. JSON mode buffers everything and dumps at
    // the end, so no user-facing terminal chatter to keep alive.
    let mut spinner = if output == OutputFormat::Text && !is_worker {
        Some(crate::render::spinner::Spinner::start("thinking"))
    } else {
        None
    };
    while let Some(ev) = rx.recv().await {
        if let Some(progress) = &mut progress {
            match &ev {
                AgentEvent::TextDelta { text, .. } => progress.push(text),
                AgentEvent::Done { .. } => progress.end_line(),
                _ => {}
            }
        }
        if output == OutputFormat::Text {
            if let Some(mut s) = spinner.take() {
                if stops_spinner(&ev) {
                    s.stop().await;
                } else {
                    spinner = Some(s);
                }
            }
            let _ = renderer.render(&ev);
        }
        // JSON mode: ignore events (we'll build envelope at the end).
    }
    if let Some(mut s) = spinner.take() {
        s.stop().await;
    }
    let (
        turn_result,
        limit_hit,
        checklist_reply,
        answer,
        turns,
        tokens,
        usage,
        files_changed,
        interrupted,
        extra_reports_appendix,
    ) = agent_task.await?;
    // Normal completion. After the agent task, not inside it: the
    // drain's one extra turn may still call MCP tools. Early returns
    // above this line are covered by the transports' drop guards.
    // Channel first: no child may start a call into servers being
    // stopped, and in-flight proxied calls are cancelled with it.
    #[cfg(unix)]
    crate::mcp::ipc::shutdown_global();
    mcp.shutdown().await;
    // The listener's only job was flipping `ctrl_c_interrupted` for the
    // agent task above; nothing reads it after this point, and leaving it
    // running would hold an extra `ctrl_c()` registration for the rest of
    // process lifetime.
    ctrl_c_task.abort();
    let status = if interrupted {
        "interrupted"
    } else if turn_result.is_err() {
        "failed"
    } else if limit_hit.is_some() {
        "limit_reached"
    } else {
        "completed"
    };
    // report.md on every exit path (D-11). Best effort.
    let report_path = brief_path.as_deref().map(|p| {
        let rp = report_path_for(p);
        let mut summary = report_summary(answer.as_deref(), &turn_result);
        // Anything a background agent launched by the one bounded
        // extra turn (D-07) itself finished with — appended to the
        // report body only, never given a turn of its own (T-04-09).
        if let Some(extra) = extra_reports_appendix.as_deref() {
            summary = format!("{summary}\n\n{extra}");
        }
        let items = checklist_items(checklist_reply.as_deref(), status);
        let mut open_issues: Vec<String> = items
            .iter()
            .filter(|i| !i.done)
            .map(|i| {
                if i.note.is_empty() {
                    i.label.clone()
                } else {
                    format!("{} — {}", i.label, i.note)
                }
            })
            .collect();
        if let Err(e) = &turn_result {
            open_issues.push(e.to_string());
        }
        let report_meta = crate::agent::brief::ReportMeta {
            id: child
                .agent_id
                .clone()
                .unwrap_or_else(|| "(unknown)".to_string()),
            state: report_state(status).to_string(),
            ended: chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
            turns: Some(turns),
            tokens: Some(tokens),
            limit: limit_hit.filter(|_| status == "limit_reached").map(str::to_string),
            worktree: None,
            branch: None,
        };
        let body = crate::agent::brief::render_report(
            &report_meta,
            &summary,
            &files_changed,
            &open_issues,
            &items,
        );
        let body = if child.routed_child { crate::provider::redact_diagnostic(&body, api_key, base_url) } else { body };
        if let Err(e) = write_report_durable(&rp, &body) {
            eprintln!("nanopi: cannot write report {}: {e}", rp.display());
        }
        rp
    });
    // Text mode keeps the old behavior (error -> exit 1 via main). JSON
    // mode reports the failure in-band so the parent can parse it.
    // Ctrl-C during the drain (`interrupted`) is reported the same way
    // in both modes rather than bailing via `main`'s `?`, since the
    // report has already been written above and this is a clean,
    // expected exit path (D-07, Addendum 2), not a propagated error.
    let error_kind = match &turn_result {
        Err(crate::agent::loop_::AgentError::Provider(error)) if !interrupted => {
            Some(crate::provider::ErrorKind::classify(error))
        }
        _ if interrupted || turn_result.is_err() => Some(crate::provider::ErrorKind::Other),
        _ => None,
    };
    let turn_error = match turn_result {
        Ok(_) if interrupted => Some("interrupted by ctrl-c while waiting for background agents".to_string()),
        Ok(_) => None,
        Err(e) if output == OutputFormat::Json || interrupted => Some(e.to_string()),
        Err(e) => return Err(e.into()),
    };

    let duration_ms = started.elapsed().as_millis() as u64;

    let result = match output {
        OutputFormat::Text => {
            if no_session {
                eprintln!("\n✓ ephemeral session {} (not saved)", header.id);
            } else {
                eprintln!(
                    "\n✓ session {} saved to {}",
                    header.id,
                    session_path.display()
                );
            }
            if interrupted {
                eprintln!("nanopi: interrupted — background agents stopped, report written");
                Ok(130)
            } else {
                Ok(0)
            }
        }
        OutputFormat::Json => {
            let envelope = JsonEnvelope {
                session_id: header.id.clone(),
                model: model.to_string(),
                account: child.account.clone(),
                error_kind,
                finish_reason: if turn_error.is_some() { "error" } else { "stop" }.into(),
                duration_ms,
                usage: json!(usage),
                // Read entries back BEFORE the ephemeral file is deleted.
                messages: collect_messages(&session_path)?,
                status: Some(status.to_string()),
                limit: limit_hit.map(str::to_string),
                report_path: report_path.as_ref().map(|p| p.display().to_string()),
                agent_id: child.agent_id.clone(),
                error: turn_error.clone(),
            };
            let s = serde_json::to_string(&envelope)?;
            println!("{s}");
            Ok(if turn_error.is_some() { 1 } else { 0 })
        }
    };

    // Ephemeral cleanup: the JSON envelope (if any) has already read the
    // messages back, so the temp file has served its purpose.
    if no_session {
        let _ = std::fs::remove_file(&session_path);
    }

    result
}

/// Hard cap on extra self-check turns (T-01-16).
const SELF_CHECK_TURNS: usize = 2;

fn self_check_prompt(brief: &str) -> String {
    format!(
        "Before finishing, re-read your brief below and check your work against it.\n\n\
         ---\n{brief}\n---\n\n\
         Reply with a checklist block, one line per requirement and amendment, \
         formatted exactly as `- [x] item — note` (done) or `- [ ] item — note` (not done). \
         If any item is not done, keep working on it first, then reply with the updated checklist."
    )
}

fn checklist_lines(text: &str) -> impl Iterator<Item = (bool, &str)> {
    text.lines().filter_map(|l| {
        let l = l.trim_start();
        if let Some(r) = l.strip_prefix("- [ ]") {
            Some((false, r.trim()))
        } else if let Some(r) = l.strip_prefix("- [x]").or_else(|| l.strip_prefix("- [X]")) {
            Some((true, r.trim()))
        } else {
            None
        }
    })
}

fn has_open_items(text: &str) -> bool {
    checklist_lines(text).any(|(done, _)| !done)
}

/// Parse the last self-check reply into checklist items.
fn checklist_items(reply: Option<&str>, status: &str) -> Vec<crate::agent::brief::ChecklistItem> {
    use crate::agent::brief::ChecklistItem;
    let items: Vec<ChecklistItem> = reply
        .map(|t| {
            checklist_lines(t)
                .map(|(done, rest)| {
                    let (label, note) = match rest.split_once(" — ") {
                        Some((a, b)) => (a.trim(), b.trim()),
                        None => (rest, ""),
                    };
                    ChecklistItem {
                        label: label.to_string(),
                        done,
                        note: note.to_string(),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    if items.is_empty() {
        vec![ChecklistItem {
            label: "checklist missing".into(),
            done: false,
            note: format!("no self-check checklist produced (status: {status})"),
        }]
    } else {
        items
    }
}

/// Summary section of `report.md`: the child's final answer to the task
/// (not the self-check checklist reply), plus the error if the run failed.
fn report_summary<E: std::fmt::Display>(answer: Option<&str>, turn: &Result<String, E>) -> String {
    match (answer, turn) {
        (Some(a), Ok(_)) => a.to_string(),
        (Some(a), Err(e)) => format!("{a}\n\nerror: {e}"),
        (None, Ok(t)) => t.clone(),
        (None, Err(e)) => format!("error: {e}"),
    }
}

/// `report.md` next to the brief.
fn report_path_for(brief: &std::path::Path) -> PathBuf {
    brief
        .parent()
        .map(|d| d.join("report.md"))
        .unwrap_or_else(|| PathBuf::from("report.md"))
}

/// Owner-only (0o600) atomic replace: the body goes to a private temp
/// file that is renamed over `path`, so a reader never sees a truncated
/// report and the final file is never briefly world-readable.
fn write_private(path: &std::path::Path, body: &str) -> std::io::Result<()> {
    crate::migration::publish(path, body, true)
}

/// D-05 state names for report.md front-matter: `completed` -> `done`,
/// everything else passes through unchanged.
fn report_state(status: &str) -> &str {
    match status {
        "completed" => "done",
        other => other,
    }
}

/// Sorted, deduplicated `path` arguments of every `write`/`edit` tool call
/// found in the agent's own message history (RT-09 "files the child wrote
/// or edited").
fn files_changed_from(messages: &[crate::agent::context::ContextMessage]) -> Vec<String> {
    use crate::agent::context::{AssistantBlock, ContextMessage};
    let mut out: Vec<String> = Vec::new();
    for m in messages {
        if let ContextMessage::Assistant { content } = m {
            for block in content {
                if let AssistantBlock::ToolCall { call } = block {
                    if call.name == "write" || call.name == "edit" {
                        if let Some(p) = call.arguments.get("path").and_then(|v| v.as_str()) {
                            out.push(p.to_string());
                        }
                    }
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// D-04: write report.md durably. The file is pre-created at 0o600 (if it
/// does not already exist) so `atomic_write`'s rename preserves that mode
/// on the final file, then the primary writer runs. On failure a plain
/// (non-atomic) write is attempted as a last resort so a report is never
/// silently lost (RESEARCH Pitfall 5); only the fallback's error, if any,
/// is returned.
fn write_report_durable(path: &std::path::Path, body: &str) -> std::io::Result<()> {
    write_report_with(path, body, |p, b| {
        crate::tool::file_state::atomic_write(p, b.as_bytes())
    })
}

fn write_report_with(
    path: &std::path::Path,
    body: &str,
    primary: impl Fn(&std::path::Path, &str) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if !path.exists() {
        // Pre-create at 0o600 so atomic_write's rename-over copies that
        // mode onto the final file instead of leaving it world-readable.
        if let Err(e) = write_private(path, "") {
            eprintln!(
                "nanopi: cannot pre-create report {} at 0o600: {e}",
                path.display()
            );
        }
    }
    match primary(path, body) {
        Ok(()) => Ok(()),
        Err(e) => {
            eprintln!(
                "nanopi: durable report write failed for {}: {e}; falling back to plain write",
                path.display()
            );
            write_private(path, body)
        }
    }
}

/// Read back all SessionEntries from a session file and present the
/// user/assistant messages in the JSON envelope.
fn collect_messages(session_path: &std::path::Path) -> Result<Vec<Value>> {
    let (_header, entries) =
        session::read_session(session_path).map_err(|e| anyhow::anyhow!("read session: {e}"))?;
    let mut out = Vec::new();
    for e in entries {
        match e {
            SessionEntry::Message { role, content, .. } => {
                out.push(json!({"role": role, "content": content}));
            }
            SessionEntry::ToolCall {
                tool_name,
                arguments,
                ..
            } => {
                out.push(json!({"role": "assistant_tool_call", "tool": tool_name, "arguments": arguments}));
            }
            SessionEntry::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } => {
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": tool_call_id,
                    "content": content,
                    "is_error": is_error,
                }));
            }
            _ => {}
        }
    }
    Ok(out)
}

// Arc import used by future extensions (TUI mode).

// time import retained for future usage.

/// Does this event mean the spinner has to go?
///
/// A predicate rather than an inline `matches!` so the decision is
/// testable. It cannot be tested through the process's output: the
/// spinner writes to **stderr** and everything else here goes to
/// stdout, so a piped run separates them and sees nothing wrong. The
/// damage only appears on a TTY, where both land on one screen.
///
/// The rule: anything that streams output of its own stops the
/// spinner, because the spinner redraws with `\r\x1b[K` and shreds
/// whatever shares the terminal with it.
///
/// `ThinkingDelta` belongs here and was missing. Reported from a real
/// minimax session as reasoning interleaved with `⠼ thinking (1.7s)`
/// and broken across lines at arbitrary points. Latent since thinking
/// existed — the Anthropic wire always hit it — and invisible on the
/// OpenAI wire until inline `<think>` began arriving as ThinkingDelta
/// rather than as ordinary text.
fn stops_spinner(ev: &AgentEvent) -> bool {
    matches!(
        ev,
        AgentEvent::TextDelta { .. }
            | AgentEvent::ThinkingDelta { .. }
            | AgentEvent::ToolCall { .. }
            | AgentEvent::Error { .. }
    )
}

/// The condition part of a `/goal …` message, if it is one.
fn goal_arg(msg: &str) -> Option<&str> {
    let t = msg.trim_start();
    let rest = t.strip_prefix("/goal")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(rest)
}

/// Keep running turns until the evaluator judges `condition` met. Ends
/// with an `Err` when the goal is judged impossible or stalls, so the
/// run exits non-zero. Progress notes go to stderr.
async fn run_goal(
    agent: &mut crate::agent::loop_::Agent,
    condition: &str,
    agreement: &crate::goal::Agreement,
    evaluator: &dyn crate::agent::loop_::Provider,
    first: Result<String, crate::agent::loop_::AgentError>,
    tx: &mpsc::Sender<AgentEvent>,
    interrupted: &std::sync::atomic::AtomicBool,
) -> Result<String, crate::agent::loop_::AgentError> {
    use crate::goal::{classify_error, ErrorKind, Verdict, MAX_RETRIES, NO_PROGRESS_LIMIT};
    let fail = |m: String| Err(crate::agent::loop_::AgentError::Provider(m));
    let mut r = first;
    let mut turn_start = 0usize;
    let mut no_progress = 0u32;
    let mut retries = 0u32;
    let mut turns = 0u32;
    loop {
        if interrupted.load(std::sync::atomic::Ordering::SeqCst) {
            return r;
        }
        turns += 1;
        let next = match &r {
            Err(e) => {
                let e = e.to_string();
                match classify_error(&e) {
                    ErrorKind::Transient if retries < MAX_RETRIES => {
                        retries += 1;
                        let d = crate::goal::retry_delay(retries);
                        eprintln!(
                            "◎ goal still active — retrying in {} ({retries}/{MAX_RETRIES}): {e}",
                            crate::goal::format_duration(d)
                        );
                        tokio::time::sleep(d).await;
                        crate::goal::retry_prompt(condition, &e)
                    }
                    _ => {
                        eprintln!("◎ goal stopped by an error: {e}");
                        return r;
                    }
                }
            }
            Ok(_) => {
                retries = 0;
                let msgs = &agent.context.messages;
                // Compaction can shrink the context mid-turn; then the
                // whole context counts as this turn's.
                let from = if turn_start <= msgs.len() { turn_start } else { 0 };
                let tool_calls = crate::goal::tool_calls_since(&agent.context, from);
                let start = crate::goal::kickoff_index(&agent.context, condition);
                let transcript = crate::goal::transcript(&agent.context, start);
                let eval = match crate::goal::evaluate_with(evaluator, condition, Some(agreement), &transcript).await {
                    Ok((e, _)) => e,
                    Err(e) => {
                        eprintln!("◎ {e}");
                        return fail(e);
                    }
                };
                let reason = if eval.reason.is_empty() { "(no reason given)".to_string() } else { eval.reason };
                match eval.verdict {
                    Verdict::Met => {
                        eprintln!("◎ goal achieved after {turns} turn(s): {reason}");
                        return r;
                    }
                    Verdict::Impossible => {
                        eprintln!("◎ goal judged impossible: {reason}");
                        return fail(format!("goal judged impossible: {reason}"));
                    }
                    Verdict::NotMet => {
                        no_progress = if tool_calls == 0 { no_progress + 1 } else { 0 };
                        if no_progress >= NO_PROGRESS_LIMIT {
                            eprintln!(
                                "◎ goal stopped: {NO_PROGRESS_LIMIT} turns in a row without tool use. Last check: {reason}"
                            );
                            return fail(format!("goal not met: {reason}"));
                        }
                        eprintln!("◎ not yet: {reason}");
                        crate::goal::continue_prompt_with(condition, &reason, Some(agreement))
                    }
                }
            }
        };
        turn_start = agent.context.messages.len();
        r = agent.run_turn(next.as_str(), tx, None, None).await;
    }
}

#[cfg(test)]
mod goal_headless_tests {
    /// A `-p` run has no dialog to wait for: the agreement is complete
    /// before the first turn, marked as assumed, and the criteria it
    /// carries are the ones the evaluator will demand.
    #[test]
    fn a_headless_goal_never_waits_for_a_dialog() {
        let facts = crate::goal::scout(std::path::Path::new("/tmp"));
        let a = crate::goal::implicit_agreement("make the build fast", &facts, None);
        assert!(a.is_complete(), "the kickoff must not start on nothing: {a:?}");
        assert!(!a.confirmed, "nobody was asked, and the prompts say so");
        let kickoff = crate::goal::kickoff_prompt_with("make the build fast", Some(&a));
        let eval = crate::goal::evaluator_request_with("make the build fast", Some(&a), "T");
        for c in &a.criteria {
            assert!(kickoff.contains(&c.evidence) && eval.contains(&c.evidence), "{c:?}");
        }
        // Supplied criteria replace the derived ones, exactly.
        let supplied = crate::goal::parse_criteria("fast => `cargo build` under 10s").unwrap();
        let a = crate::goal::implicit_agreement("make the build fast", &facts, Some(supplied));
        assert_eq!(a.criteria.len(), 1);
        assert!(crate::goal::named_check("make the build fast").is_none(), "the warning line is due");
        assert!(crate::goal::named_check("make `cargo build` fast").is_some(), "and not here");
    }
}

#[cfg(test)]
mod goal_arg_tests {
    #[test]
    fn goal_arg_only_matches_the_command() {
        assert_eq!(super::goal_arg("/goal tests pass"), Some(" tests pass"));
        assert_eq!(super::goal_arg("  /goal"), Some(""));
        assert_eq!(super::goal_arg("/goals are nice"), None);
        assert_eq!(super::goal_arg("fix /goal handling"), None);
    }
}

#[cfg(test)]
mod spinner_tests {
    use super::*;
    use crate::event::{FinishReason, Usage};

    #[test]
    fn anything_that_streams_output_stops_the_spinner() {
        for ev in [
            AgentEvent::TextDelta {
                content_index: 0,
                text: "hi".into(),
            },
            AgentEvent::ThinkingDelta {
                content_index: 0,
                text: "musing".into(),
            },
            AgentEvent::ToolCall {
                content_index: 0,
                call: crate::event::ToolCall {
                    id: "c".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({}),
                },
            },
            AgentEvent::Error {
                error: "boom".into(),
            },
        ] {
            assert!(stops_spinner(&ev), "should stop the spinner: {ev:?}");
        }
    }

    /// Events that print nothing leave it running — otherwise the
    /// spinner would vanish at `Start` and the user would stare at a
    /// blank screen for the whole first token latency, which is the
    /// reason it exists.
    #[test]
    fn silent_events_leave_the_spinner_running() {
        for ev in [
            AgentEvent::Start {
                message_id: "m".into(),
            },
            AgentEvent::Done {
                finish_reason: FinishReason::Stop,
                usage: Usage::default(),
            },
        ] {
            assert!(!stops_spinner(&ev), "should NOT stop the spinner: {ev:?}");
        }
    }
}

#[cfg(test)]
mod report_summary_tests {
    use super::report_summary;

    #[test]
    fn report_summary_keeps_final_answer_not_checklist_reply() {
        let last: Result<String, String> = Ok("- [x] item".into());
        assert_eq!(report_summary(Some("THE ANSWER"), &last), "THE ANSWER");
        let failed: Result<String, String> = Err("boom".into());
        let s = report_summary(Some("THE ANSWER"), &failed);
        assert!(s.contains("THE ANSWER") && s.contains("error: boom"), "{s}");
        assert_eq!(report_summary(None, &failed), "error: boom");
    }

    #[test]
    fn rendered_report_has_answer_above_checklist() {
        use crate::agent::brief::{render_report, ChecklistItem, ReportMeta};
        let items = vec![ChecklistItem { label: "item".into(), done: true, note: String::new() }];
        let meta = ReportMeta {
            id: "test".into(),
            state: "completed".into(),
            ended: "2026-10-04T10:00:00+08:00".into(),
            turns: None,
            tokens: None,
            limit: None,
            worktree: None,
            branch: None,
        };
        let r = render_report(&meta, &report_summary(Some("THE ANSWER"), &Ok::<_, String>("- [x] item".into())), &[], &[], &items);
        let a = r.find("THE ANSWER").unwrap();
        let c = r.find("- [x] item").unwrap();
        assert!(a < c, "{r}");
    }
}

#[cfg(test)]
mod durable_report_tests {
    use super::{files_changed_from, report_state, write_report_durable, write_report_with};
    use crate::agent::context::{AssistantBlock, ContentBlock, ContextMessage, ToolCallBlock};

    fn tmp_dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "nanopi-report-durable-{}-{}",
            std::process::id(),
            crate::util::uuid::v7()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn report_state_maps_completed_to_done_and_passes_through_others() {
        assert_eq!(report_state("completed"), "done");
        assert_eq!(report_state("limit_reached"), "limit_reached");
        assert_eq!(report_state("failed"), "failed");
    }

    #[test]
    fn files_changed_from_collects_sorted_unique_write_and_edit_paths() {
        let call = |name: &str, path: &str| ContextMessage::Assistant {
            content: vec![AssistantBlock::ToolCall {
                call: ToolCallBlock {
                    id: "c".into(),
                    name: name.into(),
                    arguments: serde_json::json!({"path": path}),
                },
            }],
        };
        let messages = vec![
            call("write", "b.txt"),
            call("edit", "a.txt"),
            call("write", "a.txt"),
            call("read", "c.txt"),
            ContextMessage::User {
                content: vec![ContentBlock::Text { text: "hi".into() }],
            },
        ];
        assert_eq!(
            files_changed_from(&messages),
            vec!["a.txt".to_string(), "b.txt".to_string()]
        );
    }

    #[test]
    fn write_report_durable_creates_file_at_0o600_with_no_temp_files_left() {
        let dir = tmp_dir();
        let p = dir.join("report.md");
        write_report_durable(&p, "body").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "body");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left behind: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_report_with_falls_back_to_plain_write_when_primary_fails_and_returns_only_fallback_error() {
        let dir = tmp_dir();
        let p = dir.join("report.md");
        let result = write_report_with(&p, "fallback body", |_, _| {
            Err(std::io::Error::other("primary writer injected failure"))
        });
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "fallback body");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod write_private_tests {
    /// The report writer replaces the whole file atomically and leaves
    /// it owner-only, even when the old file was world-readable.
    #[test]
    fn write_private_replaces_atomically_and_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        super::write_private(&path, "first version, quite long\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        super::write_private(&path, "second\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["report.md".to_string()], "no temp files left");
    }
}
