//! `agent` — delegate a task to a specialized agent in an isolated
//! context window.
//!
//! Mirrors PI's agent extension
//! (`pi/examples/extensions/agent/index.ts`), but in-tree as a
//! built-in rather than a plugin: the WASM plugin path is bounded by
//! `plugin_tools::PLUGIN_TOOL_DEADLINE` (30s), which a real agent
//! LLM run blows straight past.
//!
//! The mechanism is exactly PI's: spawn `nanopi` as a child process
//! with a delegated system prompt and (optional) restricted toolset,
//! then read back its `-p --output json` envelope. A separate process
//! is a separate context window — that is the whole point.
//!
//! Modes: single, parallel, chain. Every dispatch is supervised:
//! registered in [`AgentRegistry`] (max_live cap, max_concurrency
//! queue), given an agent dir `.nanopi/agents/<run>/<id>/` holding
//! `brief.md`, `transcript.jsonl` and the child's `report.md`, launched in
//! its own process group with the parent's provider settings
//! ([`ChildLaunchSpec`]; key via `OPENAI_API_KEY` env only), and killed as
//! a group on cancel or timeout. Child faults are always in-band
//! (`status: failed`), never `Err`.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::future::join_all;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::agent::agents::{discover_agents, AgentConfig, AgentScope, AgentSource, GENERAL_PURPOSE_NAME};
use crate::agent::brief::{render_brief_with_meta, render_report, BriefMeta, BriefSpec, ReportMeta};
use crate::agent::context::ToolSpec;
use crate::account::ResolvedEndpoint;
use crate::archive;
use crate::worker_routing::{RouteRecord, WorkerModel, WorkerRouting};
use crate::provider::ErrorKind;
use crate::mode::print::JsonEnvelope;
use crate::agent_registry::{self, AgentState, ChildGuard, AgentRegistry};
use crate::tool::{ExecutionMode, Tool, ToolContext, ToolError, ToolOutput};

/// Common settings plus the parent's fallback endpoint and a fixed roster
/// snapshot. Every actual child gets its own resolved endpoint at dispatch.
#[derive(Clone, Default)]
pub struct ChildLaunchSpec {
    pub limits: ChildLimits,
    pub parent: Option<ResolvedEndpoint>,
    pub routing: Option<Arc<WorkerRouting>>,
    pub account_key_envs: Vec<String>,
    pub account_limits: BTreeMap<String, usize>,
    pub budget: crate::config::BudgetSection,
    pub profile: Option<String>,
    pub health_home: Option<PathBuf>,
    pub disabled_models: Vec<crate::account::ModelRef>,
    /// M5: worktree merge settings (`[verify]`, `[workers]`).
    pub merge: MergePolicy,
}

/// M5: how isolated worktrees are verified and merged.
#[derive(Debug, Clone, Default)]
pub struct MergePolicy {
    /// `[verify] command`, run in each worktree before its merge and once
    /// on the main tree after a batch that merged something.
    pub verify: Option<String>,
    pub verify_timeout: Option<Duration>,
    /// How long a `pending` worktree keeps retrying in the background
    /// (`[workers] merge_wait_minutes`). Zero: no waiter.
    pub wait: Duration,
    /// `[workers] auto_worktree`: isolate parallel write batches.
    pub auto_worktree: bool,
}

impl MergePolicy {
    pub fn options(&self) -> crate::worktree::MergeOptions {
        crate::worktree::MergeOptions { verify: self.verify.clone(), verify_timeout: self.verify_timeout }
    }
}

#[derive(Debug, Clone)]
pub struct ChildLimits {
    pub trust: Option<bool>,
    pub max_turns: u32,
    pub token_budget: u64,
    pub timeout: Duration,
}

impl Default for ChildLimits {
    fn default() -> Self {
        let c = crate::config::AgentConfig::default();
        Self { trust: None, max_turns: c.max_turns, token_budget: c.token_budget, timeout: Duration::from_secs(c.timeout_secs) }
    }
}

impl ChildLaunchSpec {
    pub fn configure(&mut self, home: &Path, store: crate::account::AccountStore, cfg: &crate::config::Config, parent: ResolvedEndpoint) {
        self.profile = Some(crate::profile::current());
        self.health_home = Some(home.into());
        self.disabled_models = cfg.disabled_models.clone();
        self.account_key_envs = store.accounts().values().filter_map(|a| a.key_env.clone()).collect();
        self.account_limits = store.accounts().iter().filter_map(|(id, a)| Some((id.clone(), a.max_concurrency?))).collect();
        self.budget = cfg.budget.clone().unwrap_or_default();
        let workers = cfg.workers.clone().unwrap_or_default();
        let verify = cfg.verify.clone().unwrap_or_default();
        self.merge = MergePolicy {
            verify: verify.command.filter(|c| !c.trim().is_empty()),
            verify_timeout: verify.timeout_secs.map(Duration::from_secs),
            wait: Duration::from_secs(60 * workers.merge_wait_minutes.unwrap_or(10)),
            auto_worktree: workers.auto_worktree.unwrap_or(false),
        };
        self.routing = WorkerRouting::new(home, store, cfg, &parent).map(Arc::new);
        self.parent = Some(parent);
    }
}

static LAUNCH_SPEC: std::sync::RwLock<Option<ChildLaunchSpec>> = std::sync::RwLock::new(None);

/// Install the parent's resolved launch settings (first call wins).
pub fn set_launch_spec(spec: ChildLaunchSpec) {
    let mut g = LAUNCH_SPEC.write().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        *g = Some(spec);
    }
}

/// Change the installed launch settings in place (a `/orchestrator use`
/// switched the model/endpoint/key). No-op when none was installed.
pub fn update_launch_spec(f: impl FnOnce(&mut ChildLaunchSpec)) {
    if let Some(spec) = LAUNCH_SPEC.write().unwrap_or_else(|e| e.into_inner()).as_mut() {
        f(spec);
    }
}

fn installed_launch_spec() -> Option<ChildLaunchSpec> {
    LAUNCH_SPEC.read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn worker_routing() -> Option<Arc<WorkerRouting>> {
    LAUNCH_SPEC.read().unwrap_or_else(|e| e.into_inner()).as_ref()?.routing.clone()
}

pub(crate) fn worker_usage() -> Option<agent_registry::WorkerUsage> {
    let budget = installed_launch_spec().map(|s| s.budget).unwrap_or_default();
    agent_registry::global().map(|reg| reg.worker_usage(&budget))
}

/// The `agent` tool. Fields are overrides; unset ones resolve to the
/// process-wide registry / launch spec at execute time.
#[derive(Default)]
pub struct AgentTool {
    registry: Option<Arc<AgentRegistry>>,
    spec: Option<ChildLaunchSpec>,
    program: Option<ChildProgram>,
    /// Fallback registry when no global one was installed.
    fallback: OnceLock<Arc<AgentRegistry>>,
}

impl AgentTool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fully specified tool (tests, embedding).
    pub fn with_parts(
        registry: Arc<AgentRegistry>,
        spec: ChildLaunchSpec,
        program: ChildProgram,
    ) -> Self {
        Self {
            registry: Some(registry),
            spec: Some(spec),
            program: Some(program),
            fallback: OnceLock::new(),
        }
    }

    pub fn launcher(&self) -> Launcher {
        let registry = self
            .registry
            .clone()
            .or_else(agent_registry::global)
            .unwrap_or_else(|| {
                self.fallback
                    .get_or_init(
                        || AgentRegistry::new(&crate::config::AgentConfig::default()),
                    )
                    .clone()
            });
        Launcher {
            registry,
            spec: self
                .spec
                .clone()
                .or_else(installed_launch_spec)
                .unwrap_or_default(),
            program: self.program.clone().unwrap_or_default(),
        }
    }
}

/// Everything one dispatch needs, resolved once per tool call.
#[derive(Clone)]
pub struct Launcher {
    pub registry: Arc<AgentRegistry>,
    pub spec: ChildLaunchSpec,
    pub program: ChildProgram,
}

/// Hard cap on how many agents a single `parallel` call may fan out
/// to, mirroring PI's `MAX_PARALLEL_TASKS = 8`. Keeps a runaway model
/// from spawning a fork bomb of `nanopi` processes.
const MAX_TASKS: usize = 8;

/// The three shapes the tool accepts. Exactly one must be present.
#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Single,
    Parallel,
    Chain,
}

/// One unit of work in a `parallel`/`chain` batch (also models the
/// single-mode call after parsing).
///
/// `agent: None` dispatches the built-in general-purpose agent
/// (DYN-01). `role`/`tools`/`model`/`description` are inline
/// overrides applied on top of the resolved agent (DYN-02).
#[derive(Debug, Clone)]
struct AgentItem {
    agent: Option<String>,
    task: String,
    cwd: Option<String>,
    role: Option<String>,
    tools: Option<Vec<String>>,
    model: Option<String>,
    model_reason: Option<String>,
    description: Option<String>,
    /// The agent's name for people (`agent::names`).
    name: Option<String>,
    /// ISO-01: opt-in `"worktree"` isolation. Validated in [`parse_item`]
    /// so an invalid value is an in-band error before anything spawns.
    isolation: Option<String>,
    /// M5: declared write scope (path globs). Advisory: shown to the
    /// agent and checked pairwise for overlap in parallel batches.
    scope: Vec<String>,
}

/// Decide which mode the arguments select, enforcing exactly-one-of
/// `task` / `tasks` / `chain`. Pure so it can be unit-tested directly.
fn select_mode(args: &Value) -> Result<Mode, String> {
    let has_task = args.get("task").is_some();
    let has_tasks = args.get("tasks").is_some();
    let has_chain = args.get("chain").is_some();
    match (has_task, has_tasks, has_chain) {
        (true, false, false) => Ok(Mode::Single),
        (false, true, false) => Ok(Mode::Parallel),
        (false, false, true) => Ok(Mode::Chain),
        (false, false, false) => Err("provide exactly one of `task`, `tasks`, or `chain`".into()),
        _ => Err("provide exactly one of `task`, `tasks`, or `chain` (got more than one)".into()),
    }
}

/// Substitute the literal `{previous}` placeholder with the prior
/// step's output. The first chain step sees an empty string. Pure so
/// it can be unit-tested directly. Mirrors PI's `String.replace(/\{previous\}/g, ...)`.
fn substitute_previous(task: &str, previous: &str) -> String {
    task.replace("{previous}", previous)
}

/// Prefix an error-message key with `prefix` (`tasks[0]` etc.), or
/// leave it bare when `prefix` is empty (single-mode top-level args).
fn errkey(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_string()
    } else {
        format!("{prefix}.{key}")
    }
}

/// Read an optional string field, erroring if present but not a string.
fn opt_str_field(it: &Value, prefix: &str, key: &str) -> Result<Option<String>, String> {
    match it.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("`{}` must be a string", errkey(prefix, key))),
    }
}

/// Parse one dispatch item's shape, shared by `parse_items` (`prefix`
/// = `tasks[i]`/`chain[i]`) and the Single branch of `execute()`
/// (`prefix` empty, reading the top-level args object) — D-01.
fn parse_item(it: &Value, prefix: &str) -> Result<AgentItem, String> {
    let agent = opt_str_field(it, prefix, "agent")?;
    let task = it
        .get("task")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("`{}` must be a string", errkey(prefix, "task")))?
        .to_string();
    let cwd = opt_str_field(it, prefix, "cwd")?;
    let role = opt_str_field(it, prefix, "role")?;
    let model = opt_str_field(it, prefix, "model")?;
    let model_reason = opt_str_field(it, prefix, "model_reason")?;
    let description = opt_str_field(it, prefix, "description")?;
    let name = opt_str_field(it, prefix, "name")?;
    let isolation = opt_str_field(it, prefix, "isolation")?;
    if let Some(v) = &isolation {
        if v != "worktree" {
            return Err(format!(
                "`{}` must be \"worktree\" (the only supported isolation mode)",
                errkey(prefix, "isolation")
            ));
        }
    }
    let scope = match it.get("scope") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            let mut v = Vec::with_capacity(arr.len());
            for x in arr {
                match x.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(s) => v.push(s.to_string()),
                    None => return Err(format!("`{}` must be an array of non-empty strings", errkey(prefix, "scope"))),
                }
            }
            v
        }
        Some(_) => return Err(format!("`{}` must be an array of strings", errkey(prefix, "scope"))),
    };
    let tools = match it.get("tools") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) => {
            if arr.is_empty() {
                return Err(format!(
                    "`{}` must list at least one tool; omit it to allow all tools",
                    errkey(prefix, "tools")
                ));
            }
            let mut v = Vec::with_capacity(arr.len());
            for x in arr {
                match x.as_str() {
                    Some(s) => v.push(s.to_string()),
                    None => {
                        return Err(format!(
                            "`{}` must be an array of strings",
                            errkey(prefix, "tools")
                        ))
                    }
                }
            }
            Some(v)
        }
        Some(_) => {
            return Err(format!(
                "`{}` must be an array of strings",
                errkey(prefix, "tools")
            ))
        }
    };
    Ok(AgentItem {
        agent,
        task,
        cwd,
        role,
        tools,
        model,
        model_reason,
        description,
        name,
        isolation,
        scope,
    })
}

/// Parse a `tasks`/`chain` array into concrete items, validating each
/// entry's shape. `field` names the array for error messages.
fn parse_items(value: &Value, field: &str) -> Result<Vec<AgentItem>, String> {
    let arr = value
        .as_array()
        .ok_or_else(|| format!("`{field}` must be an array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for (i, it) in arr.iter().enumerate() {
        out.push(parse_item(it, &format!("{field}[{i}]"))?);
    }
    Ok(out)
}

/// A soft (in-band) error: reported to the model as a failed tool
/// result rather than aborting the batch.
fn soft_error(content: String) -> ToolOutput {
    ToolOutput {
        content,
        is_error: true,
        metadata: None,
        images: Vec::new(),
    }
}

/// Resolve a `cwd` override against `base`, or default to `base`.
fn resolve_cwd(base: &Path, rel: Option<&str>) -> PathBuf {
    match rel {
        Some(rel) => {
            let p = PathBuf::from(rel);
            if p.is_absolute() {
                p
            } else {
                base.join(rel)
            }
        }
        None => base.to_path_buf(),
    }
}

/// Compact per-item metadata for aggregation output.
fn item_meta(agent: &str, out: &ToolOutput) -> Value {
    json!({
        "agent": agent,
        "finish_reason": out.metadata.as_ref().and_then(|m| m.get("finish_reason").cloned()),
        "usage": out.metadata.as_ref().and_then(|m| m.get("usage").cloned()),
    })
}

/// Aggregate parallel results (in submission order) into one output:
/// a section per task, `is_error` set if any task failed. Pure.
fn format_parallel(results: &[(String, ToolOutput)]) -> ToolOutput {
    let success = results.iter().filter(|(_, o)| !o.is_error).count();
    let any_error = results.iter().any(|(_, o)| o.is_error);
    let sections: Vec<String> = results
        .iter()
        .map(|(agent, out)| {
            let status = if out.is_error { "error" } else { "ok" };
            format!("### [{agent}] {status}\n\n{}", out.content)
        })
        .collect();
    let meta: Vec<Value> = results
        .iter()
        .map(|(agent, out)| item_meta(agent, out))
        .collect();
    let header = format!("Parallel: {success}/{} succeeded", results.len());
    ToolOutput {
        content: format!("{header}\n\n{}", sections.join("\n\n---\n\n")),
        is_error: any_error,
        metadata: Some(json!({ "mode": "parallel", "tasks": meta })),
        images: Vec::new(),
    }
}

/// Aggregate chain steps into one output. `failed_at`, if set, is the
/// zero-based index of the step that stopped the chain. The final
/// content is the last step's output, followed by a per-step
/// transcript. Pure.
fn format_chain(steps: &[(String, ToolOutput)], failed_at: Option<usize>) -> ToolOutput {
    let transcript: Vec<String> = steps
        .iter()
        .enumerate()
        .map(|(i, (agent, out))| {
            let status = if out.is_error { "error" } else { "ok" };
            format!("### Step {} [{agent}] {status}\n\n{}", i + 1, out.content)
        })
        .collect();
    let meta: Vec<Value> = steps
        .iter()
        .enumerate()
        .map(|(i, (agent, out))| {
            let mut m = item_meta(agent, out);
            m["step"] = json!(i + 1);
            m
        })
        .collect();
    let joined = transcript.join("\n\n---\n\n");
    let (content, is_error) = match failed_at {
        Some(idx) => {
            let (agent, out) = &steps[idx];
            (
                format!(
                    "Chain stopped at step {} ({agent}): {}\n\n{joined}",
                    idx + 1,
                    out.content
                ),
                true,
            )
        }
        None => {
            let last = steps
                .last()
                .map(|(_, o)| o.content.clone())
                .unwrap_or_else(|| "(no output)".to_string());
            (format!("{last}\n\n---\n\n{joined}"), false)
        }
    };
    ToolOutput {
        content,
        is_error,
        metadata: Some(json!({ "mode": "chain", "steps": meta })),
        images: Vec::new(),
    }
}

/// Parse the `agent_scope` argument. Defaults to `user` (only
/// `~/.nanopi/agents`) — the safe scope, since project agents are
/// repo-controlled prompts that can instruct the model to run bash.
fn parse_scope(args: &Value) -> Result<AgentScope, String> {
    match args.get("agent_scope").and_then(|v| v.as_str()) {
        None | Some("user") => Ok(AgentScope::User),
        Some("project") => Ok(AgentScope::Project),
        Some("both") => Ok(AgentScope::Both),
        Some(other) => Err(format!(
            "agent_scope must be one of user|project|both, got {other:?}"
        )),
    }
}

/// Locate the `nanopi` executable to re-invoke. Prefer the running
/// binary so an agent uses the exact same build as its parent.
fn nanopi_invocation() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("nanopi"))
}

/// Extract the final assistant text from a parsed envelope's messages.
/// Messages are `{"role": "...", "content": "..."}` per
/// `mode::print::collect_messages`.
fn final_assistant_text(env: &JsonEnvelope) -> String {
    for m in env.messages.iter().rev() {
        if m.get("role").and_then(|r| r.as_str()) == Some("assistant") {
            if let Some(c) = m.get("content").and_then(|c| c.as_str()) {
                if !c.trim().is_empty() {
                    return c.to_string();
                }
            }
        }
    }
    String::new()
}

#[async_trait]
impl Tool for AgentTool {
    // An agent spawns a whole `nanopi` process; like `bash`, what it
    // touches is opaque, so serialize the batch it appears in.
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn spec(&self) -> ToolSpec {
        let routing = self.spec.as_ref().map_or_else(worker_routing, |s| s.routing.clone());
        let model = worker_model_schema(routing.as_deref());
        let model_reason = json!({"type":"string", "maxLength":200, "description":"Optional brief reason for choosing this worker model."});
        let mut spec = ToolSpec {
            name: "agent".into(),
            description: concat!(
                "Delegate independent or exploratory work, or reads that would flood ",
                "your own context (recon, planning, review, large file scans), to an ",
                "agent that runs in an isolated context window (a separate nanopi ",
                "process). Give it a complete, self-contained task: the agent sees ",
                "none of your conversation. It returns a capped report, not its ",
                "transcript. `agent` is optional — omit it to use the built-in ",
                "general-purpose agent; name one of the markdown files in ",
                "~/.nanopi/agents (user) or .nanopi/agents (project) to use a ",
                "predefined agent instead. The default agent_scope is \"user\"; ",
                "\"project\"/\"both\" require a trusted project. Prefer one agent ",
                "working through a sequence of dependent steps (chain mode) over ",
                "several short, separate dispatches.\n\n",
                "Provide EXACTLY ONE of three modes:\n",
                "- single: {task, agent?, role?, tools?, model?, description?} — one ",
                "agent, returns its final answer.\n",
                "- parallel: {tasks: [{task, agent?, role?, tools?, model?, ",
                "description?, cwd?}, ...]} — runs concurrently (max 8 tasks, 4 at a ",
                "time); returns a section per task.\n",
                "- chain: {chain: [{task, agent?, role?, tools?, model?, ",
                "description?, cwd?}, ...]} — runs sequentially; the literal ",
                "`{previous}` in each task is replaced by the prior step's output ",
                "(empty for the first step); stops at the first failed step."
            )
            .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agent": {
                        "type": "string",
                        "description": "optional: name of a predefined agent file; omit to use the built-in general-purpose agent."
                    },
                    "task": {
                        "type": "string",
                        "description": "single mode: the task to delegate. Be specific and self-contained: the agent shares none of your context."
                    },
                    "role": {
                        "type": "string",
                        "description": "optional: role prompt for this agent (added to the general-purpose prompt, or replacing a named agent's prompt)."
                    },
                    "tools": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "optional: exactly these tools (by name); `agent` is never allowed."
                    },
                    "model": model,
                    "model_reason": model_reason,
                    "description": {
                        "type": "string",
                        "description": "optional: short label (aim for 3-6 words; may be truncated if longer), shown in listings."
                    },
                    "name": {
                        "type": "string",
                        "description": "optional: the agent's name, shown to the user in place of its id: pick the one that suits the task from this session's agent names in your instructions; never reuse one."
                    },
                    "isolation": {
                        "type": "string",
                        "enum": ["worktree"],
                        "description": "optional: run the agent in its own git worktree/branch (opt-in). Outside a git repo this is ignored with a warning; on finish an unchanged worktree is removed, a changed one is merged or (on conflict) kept with the branch for manual follow-up."
                    },
                    "tasks": {
                        "type": "array",
                        "description": "parallel mode: run these agents concurrently (max 8; up to 4 at a time).",
                        "items": {
                            "type": "object",
                            "properties": {
                                "agent": {"type": "string", "description": "optional: name of a predefined agent file; omit to use the built-in general-purpose agent."},
                                "task": {"type": "string", "description": "Task to delegate to the agent."},
                                "cwd": {"type": "string", "description": "Optional working directory for this agent."},
                                "role": {"type": "string", "description": "optional: role prompt for this agent (added to the general-purpose prompt, or replacing a named agent's prompt)."},
                                "tools": {"type": "array", "items": {"type": "string"}, "description": "optional: exactly these tools (by name); `agent` is never allowed."},
                                "model": model,
                                "model_reason": model_reason,
                                "description": {"type": "string", "description": "optional: short label (aim for 3-6 words; may be truncated if longer), shown in listings."},
                                "name": {"type": "string", "description": "optional: the agent's name, shown to the user in place of its id: pick the one that suits the task from this session's agent names in your instructions; never reuse one."},
                                "isolation": {"type": "string", "enum": ["worktree"], "description": "optional: run this task in its own git worktree/branch; merged into the main tree through a serialized queue when it finishes."},
                                "scope": {"type": "array", "items": {"type": "string"}, "description": "optional: path globs this task will write (e.g. [\"src/net/**\"]). Advisory: told to the agent, and overlapping scopes across the batch produce a warning."}
                            },
                            "required": ["task"]
                        }
                    },
                    "chain": {
                        "type": "array",
                        "description": "chain mode: run these agents in order. Use the literal `{previous}` in a task to inject the prior step's output.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "agent": {"type": "string", "description": "optional: name of a predefined agent file; omit to use the built-in general-purpose agent."},
                                "task": {"type": "string", "description": "Task with optional {previous} placeholder for prior output."},
                                "cwd": {"type": "string", "description": "Optional working directory for this agent."},
                                "role": {"type": "string", "description": "optional: role prompt for this agent (added to the general-purpose prompt, or replacing a named agent's prompt)."},
                                "tools": {"type": "array", "items": {"type": "string"}, "description": "optional: exactly these tools (by name); `agent` is never allowed."},
                                "model": model,
                                "model_reason": model_reason,
                                "description": {"type": "string", "description": "optional: short label (aim for 3-6 words; may be truncated if longer), shown in listings."},
                                "name": {"type": "string", "description": "optional: the agent's name, shown to the user in place of its id: pick the one that suits the task from this session's agent names in your instructions; never reuse one."}
                            },
                            "required": ["task"]
                        }
                    },
                    "agent_scope": {
                        "type": "string",
                        "enum": ["user", "project", "both"],
                        "description": "Which agent directories to search. Default \"user\"."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "single mode: optional working directory for the agent process. Defaults to the current directory."
                    },
                    "background": {
                        "type": "boolean",
                        "description": "single mode only: if true, return {id, state, archive_path} immediately and finish the agent in the background; its report is injected into your context once done. Default true in the interactive TUI, false otherwise; pass false to wait for the result. Never poll or sleep waiting for a background agent."
                    }
                }
            }),
        };
        if routing.is_none() {
            let p = &mut spec.parameters["properties"];
            p.as_object_mut().unwrap().remove("model_reason");
            for list in ["tasks", "chain"] {
                p[list]["items"]["properties"].as_object_mut().unwrap().remove("model_reason");
            }
        }
        spec
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let scope = parse_scope(&args).map_err(ToolError::InvalidArgs)?;
        let mode = select_mode(&args).map_err(ToolError::InvalidArgs)?;
        let l = self.launcher();
        let background = match args.get("background") {
            None | Some(Value::Null) => mode == Mode::Single && l.registry.background_default(),
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(ToolError::InvalidArgs("`background` must be a boolean".into())),
        };

        if background && mode != Mode::Single {
            return Err(ToolError::InvalidArgs(
                "`background` is only valid in single mode".into(),
            ));
        }

        match mode {
            Mode::Single => {
                let item = parse_item(&args, "").map_err(ToolError::InvalidArgs)?;
                let run_cwd = resolve_cwd(&ctx.cwd, item.cwd.as_deref());
                let task = item.task.clone();
                if background {
                    Ok(run_item_background(&l, &item, &task, scope, &run_cwd).await)
                } else {
                    Ok(run_item(&l, &item, &task, scope, &run_cwd).await)
                }
            }
            Mode::Parallel => {
                let items = parse_items(&args["tasks"], "tasks").map_err(ToolError::InvalidArgs)?;
                if items.len() > MAX_TASKS {
                    return Err(ToolError::InvalidArgs(format!(
                        "too many parallel tasks ({}); max is {MAX_TASKS}",
                        items.len()
                    )));
                }
                Ok(run_parallel(&l, items, scope, &ctx.cwd).await)
            }
            Mode::Chain => {
                let items = parse_items(&args["chain"], "chain").map_err(ToolError::InvalidArgs)?;
                Ok(run_chain(&l, items, scope, &ctx.cwd).await)
            }
        }
    }
}

/// Resolve `agent_name` (or the built-in general-purpose agent when
/// `None`, DYN-01) under `scope` at `run_cwd`, applying the
/// project-trust gate for named agents. Every failure is in-band.
fn resolve_agent_config(
    agent_name: Option<&str>,
    scope: AgentScope,
    run_cwd: &Path,
) -> Result<AgentConfig, ToolOutput> {
    match agent_name {
        Some(name) => resolve_agent(name, scope, run_cwd),
        None => Ok(AgentConfig::general_purpose()),
    }
}

/// Apply inline `role`/`tools`/`model` overrides on top of a resolved
/// `base` agent config (DYN-02). Per D-01/D-03: on the built-in
/// general-purpose agent a `role` is appended after the base prompt
/// (blank-line separated); on a named agent file it replaces the
/// system prompt outright. `tools`/`model` always replace. Absent
/// fields leave the corresponding value untouched. Pure.
fn apply_inline_overrides(
    base: AgentConfig,
    is_builtin: bool,
    role: Option<&str>,
    tools: Option<Vec<String>>,
    model: Option<&str>,
) -> AgentConfig {
    let mut cfg = base;
    if let Some(role) = role {
        if is_builtin {
            cfg.system_prompt = if cfg.system_prompt.trim().is_empty() {
                role.to_string()
            } else {
                format!("{}\n\n{role}", cfg.system_prompt)
            };
        } else {
            cfg.system_prompt = role.to_string();
        }
    }
    if let Some(tools) = tools {
        cfg.tools = Some(tools);
    }
    if let Some(model) = model {
        cfg.model = Some(model.to_string());
    }
    cfg
}

/// Tool names that are never allowed in an inline `tools` override,
/// regardless of what `ToolRegistry::standard()` reports (T-03-03
/// deny-list always wins; mirrors the deny applied to a spawned child's
/// own registry in `mode::print`). Checked case-insensitively.
const DENIED_TOOLS: &[&str] = &["agent", "subagent"];

/// Main-process-only control tools (CTL-02/03/04): never valid as an
/// inline `tools` override and never passed to a child's `--tools`
/// (T-04-06). Checked case-insensitively, same as [`DENIED_TOOLS`].
pub(crate) const CONTROL_TOOLS: &[&str] = &["send_message", "stop_agent", "list_agents"];

/// Canonicalize and validate an inline `tools` override before spawn
/// (D-04). Rejects deny-listed names (`agent`/`subagent`, elevation of
/// privilege) and unknown names, listing the allowed set. Returns the
/// canonical names, deduplicated in input order.
///
/// `mcp__…` names are accepted when the parent's channel serves them
/// (`mcp::catalogue`, which reads `ipc::global()` — the dispatch path has
/// no handle on the session's manager, and a global was already there for
/// `build_child_env`). That is also why this is not threaded a parameter:
/// every dispatch shape (single, parallel, chain, background) funnels
/// through here. An unknown MCP name is an error that lists the ones
/// that do exist.
fn validate_tools(tools: &[String]) -> Result<Vec<String>, String> {
    validate_tools_with(tools, &crate::mcp::catalogue::available_names())
}

/// [`validate_tools`] with the MCP names that exist given explicitly,
/// which is what lets it stay pure and be tested without a live channel.
fn validate_tools_with(tools: &[String], mcp_available: &[String]) -> Result<Vec<String>, String> {
    let registry = crate::tool::ToolRegistry::standard();
    let allowed: Vec<String> = registry
        .names()
        .into_iter()
        .filter(|n| !DENIED_TOOLS.iter().any(|d| d.eq_ignore_ascii_case(n)))
        .chain(mcp_available.iter().cloned())
        .collect();
    let mut bad: Vec<String> = Vec::new();
    let mut bad_mcp: Vec<String> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for t in tools {
        if DENIED_TOOLS.iter().any(|d| d.eq_ignore_ascii_case(t)) {
            bad.push(t.clone());
            continue;
        }
        if crate::mcp::proxy::is_mcp_name(t) {
            // Registered names are always lowercase, so that is the form
            // the grant must carry: it is matched exactly.
            let name = t.trim().to_ascii_lowercase();
            if !mcp_available.contains(&name) {
                bad_mcp.push(t.clone());
            } else if !out.contains(&name) {
                out.push(name);
            }
            continue;
        }
        match registry.canonical_name(t) {
            // Re-check the deny-list on the *canonical* name — canonicalization
            // can fold a mangled name (e.g. "agent_tool") back onto a denied
            // literal ("agent"), and that must still be denied.
            Some(canonical) if DENIED_TOOLS.iter().any(|d| d.eq_ignore_ascii_case(&canonical)) => {
                bad.push(t.clone());
            }
            Some(canonical) => {
                if !out.contains(&canonical) {
                    out.push(canonical);
                }
            }
            None => bad.push(t.clone()),
        }
    }
    let mut errors: Vec<String> = Vec::new();
    if !bad.is_empty() {
        errors.push(format!(
            "unknown or denied tool(s): {}. Allowed tools: {}",
            bad.join(", "),
            allowed.join(", ")
        ));
    }
    if !bad_mcp.is_empty() {
        errors.push(if mcp_available.is_empty() {
            // No channel means no MCP tool can be given to an agent:
            // none configured, the servers did not start, or this
            // platform has no parent-child channel yet.
            format!(
                "unknown MCP tool(s): {}. No MCP tools are available to agents in this session",
                bad_mcp.join(", ")
            )
        } else {
            format!(
                "unknown MCP tool(s): {}. Available MCP tools: {}",
                bad_mcp.join(", "),
                mcp_available.join(", ")
            )
        });
    }
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(out)
}

fn worker_model_schema(routing: Option<&WorkerRouting>) -> Value {
    match routing {
        None => json!({"type":"string", "description":"optional: model id; must be served by the active provider; defaults to yours."}),
        Some(r) => {
            let description = if r.preference.is_some() {
                "Omit: the active profile selects the worker model."
            } else { match r.mode {
                crate::config::RoutingMode::Fixed => "Fixed routing ignores this field; omit it.",
                crate::config::RoutingMode::Triage => "Optional suggestion: a router model picks the worker model and falls back to this account/model; omit for the default.",
                crate::config::RoutingMode::Orchestrator if r.default_is_own() => "Optional account/model from the worker roster; omit to use your own model.",
                crate::config::RoutingMode::Orchestrator => "Optional account/model from the worker roster; omit for the default.",
            }};
            if r.default_is_own() && !r.has_choice() {
                // Only the default is available: a one-item enum is noise.
                return json!({"type":"string", "description":"Omit: no alternate worker models are available; workers use your own model."});
            }
            let ids = r.ids();
            // An empty JSON Schema enum is invalid; there are no legal
            // explicit choices in this case.
            if ids.is_empty() { json!({"type":"string", "not": {}, "description":description}) }
            else { json!({"type":"string", "enum":ids, "description":description}) }
        }
    }
}

/// Validate an inline `model` override before spawn (D-05 safe
/// default): the parent's own configured model is always accepted
/// (case-insensitive); otherwise the model must be a known id served by
/// the active provider's vendor. With no active vendor (custom
/// endpoint) or the `fallback` vendor, any registry-known model is
/// accepted since there is no catalogue to check cross-vendor against.
///
/// Assumption: nanopi config is single-provider, so "a provider
/// configured for that vendor" can only be the one currently active —
/// there is no multi-provider routing to fall back to.
fn validate_legacy_model(
    model: &str,
    parent_model: Option<&str>,
    parent_vendor: Option<&str>,
) -> Result<(), String> {
    if let Some(pm) = parent_model {
        if pm.eq_ignore_ascii_case(model) {
            return Ok(());
        }
    }
    let Some(model_vendor) = crate::models::model_vendor(model) else {
        // When there's no active vendor, or it's the `fallback`/custom
        // vendor, there is no catalogue to suggest from — phrase the
        // error without implying a (vendor-scoped, but actually empty)
        // suggestion list exists.
        return match parent_vendor {
            None | Some("fallback") => Err(format!(
                "unknown model {model:?}; it is not in nanopi's model catalogue"
            )),
            Some(p) => {
                let ids: Vec<&str> = crate::models::models_for_vendor(p)
                    .iter()
                    .map(|m| m.id)
                    .collect();
                Err(format!(
                    "unknown model {model:?}. Models available from the active provider ({p}): {}",
                    ids.join(", ")
                ))
            }
        };
    };
    match parent_vendor {
        Some(p) if p != "fallback" && !p.eq_ignore_ascii_case(model_vendor) => Err(format!(
            "model {model:?} belongs to vendor {model_vendor}, but only the active provider \
             ({p}) is configured; cross-vendor agents need a configured provider for that vendor"
        )),
        _ => Ok(()),
    }
}

/// Resolve + override + validate one dispatch item into the config its
/// agent runs with. Every failure is in-band (no spawn occurs on a
/// validation failure).
fn build_item_config(
    l: &Launcher,
    item: &AgentItem,
    scope: AgentScope,
    run_cwd: &Path,
) -> Result<AgentConfig, ToolOutput> {
    let is_builtin = item.agent.is_none();
    let base = resolve_agent_config(item.agent.as_deref(), scope, run_cwd)?;
    let mut cfg = apply_inline_overrides(
        base,
        is_builtin,
        item.role.as_deref(),
        item.tools.clone(),
        if l.spec.routing.is_none() { item.model.as_deref() } else { None },
    );
    // Pre-spawn validation (D-04/D-05): only for inline overrides — an
    // agent file's own tools/model are unchanged behaviour (DYN-03).
    if item.tools.is_some() {
        match validate_tools(cfg.tools.as_deref().unwrap_or_default()) {
            Ok(canonical) => cfg.tools = Some(canonical),
            Err(e) => return Err(soft_error(e)),
        }
    }
    if let Some(model) = item.model.as_ref().filter(|_| l.spec.routing.is_none()) {
        let vendor = l.spec.parent.as_ref().map(|p| p.vendor());
        if let Err(e) = validate_legacy_model(model, l.spec.parent.as_ref().map(|p| p.model.as_str()), vendor.as_ref().map(|v| v.id())) {
            return Err(soft_error(e));
        }
    }
    Ok(cfg)
}

/// M6: ask the triage for a worker model when `routing = "triage"` and no
/// override or agent file pins one. `None` means "no triage involved";
/// `Some(Err)` is a triage failure the dispatch falls back from. Never fails
/// the dispatch itself and never waits longer than the triage timeout.
async fn triage_item(
    l: &Launcher, cfg: &AgentConfig, item: &AgentItem, task: &str, cwd: &Path,
) -> Option<Result<crate::router::TriageDecision, String>> {
    let routing = l.spec.routing.as_ref()?;
    if routing.mode != crate::config::RoutingMode::Triage || routing.pinned(&cfg.name, item.role.as_deref(), cfg.model.as_deref()) {
        return None;
    }
    let additional = crate::config::project_worker_pool(cwd).ok()?;
    let parent = l.spec.parent.as_ref()?;
    let profile_auto = routing.preference.is_some();
    let needs = BriefNeeds::new(task, if cfg.system_prompt.trim().is_empty() { &cfg.description } else { &cfg.system_prompt });
    let roster: Vec<&WorkerModel> = routing.models.iter().filter(|m| {
        routing.allows(m, additional.as_ref()) && (!profile_auto || needs.check(m).is_ok())
            && worker_block(&l.registry, &l.spec, &m.account, &m.model).is_none()
    }).collect();
    if roster.is_empty() || (profile_auto && roster.len() == 1) {
        return None;
    }
    let role = item.role.as_deref().or((!cfg.description.trim().is_empty()).then_some(cfg.description.as_str()));
    let input = crate::router::TriageInput { brief: task, description: item.description.as_deref(), role, roster: &roster };
    let provider = match &routing.triage_provider {
        Some(p) => p.as_ref(),
        None => {
            let Ok(ep) = routing.triage_endpoint(parent, |k| std::env::var(k).ok()) else {
                // Never echo a resolver error: it can name key sources.
                return Some(Err("triage model unavailable".into()));
            };
            if let Some(reason) = worker_block(&l.registry, &l.spec, &ep.account_id, &ep.model) {
                return Some(Err(format!("triage: {reason}")));
            }
            let built = crate::provider::build(
                crate::provider::ApiKind::from_config_opt(ep.api_kind.as_deref()), &ep.base_url, &ep.api_key, &ep.model, Some(ep.vendor()), ep.inline_think_tags,
            );
            let built = crate::provider::latency::wrap(built, Some(routing.home.clone()), &ep.account_id, &ep.model);
            let mut out = crate::router::ask(built.as_ref(), &input, routing.triage_timeout).await;
            if let Ok(d) = out.as_mut() { d.reason = redact(&redact(&d.reason, &ep), parent); }
            return Some(out);
        }
    };
    Some(crate::router::ask(provider, &input, routing.triage_timeout).await)
}

/// Resolve + override + validate + run one dispatch item, waiting for it.
///
/// Where the registry says foreground dispatches are detached (the
/// interactive TUI), the agent runs on its own tracked task and this only
/// awaits it: dropping this future (Esc cancelling the turn) leaves the
/// agent running. Everywhere else the agent is owned by this future and
/// dies with it.
async fn run_item(
    l: &Launcher,
    item: &AgentItem,
    task: &str,
    scope: AgentScope,
    run_cwd: &Path,
) -> ToolOutput {
    let cfg = match build_item_config(l, item, scope, run_cwd) {
        Ok(cfg) => cfg,
        Err(soft) => return soft,
    };
    let triaged = triage_item(l, &cfg, item, task, run_cwd).await;
    match prepare_routed_run(l, &cfg, task, run_cwd, item.description.as_deref(), item.name.as_deref(), item.isolation.as_deref(), item.model.as_deref(), item.model_reason.as_deref(), item.role.as_deref(), triaged) {
        Ok(prepared) if l.registry.detach_foreground() => spawn_detached(&l.registry, prepared).result().await,
        Ok(prepared) => run_body(&l.registry, prepared).await,
        Err(soft) => soft,
    }
}

/// `background: true` counterpart to [`run_item`]: identical
/// resolve/override/validate pipeline, then `prepare_run` +
/// `spawn_background` instead of awaiting the run (CTL-01).
async fn run_item_background(
    l: &Launcher,
    item: &AgentItem,
    task: &str,
    scope: AgentScope,
    run_cwd: &Path,
) -> ToolOutput {
    let cfg = match build_item_config(l, item, scope, run_cwd) {
        Ok(cfg) => cfg,
        Err(soft) => return soft,
    };
    let triaged = triage_item(l, &cfg, item, task, run_cwd).await;
    match prepare_routed_run(l, &cfg, task, run_cwd, item.description.as_deref(), item.name.as_deref(), item.isolation.as_deref(), item.model.as_deref(), item.model_reason.as_deref(), item.role.as_deref(), triaged) {
        Ok(prepared) => spawn_background(&l.registry, prepared),
        Err(soft) => soft,
    }
}

/// Discover + trust-gate a single agent. On failure returns a
/// soft-error `ToolOutput` describing what went wrong.
fn resolve_agent(
    agent_name: &str,
    scope: AgentScope,
    run_cwd: &Path,
) -> Result<AgentConfig, ToolOutput> {
    let discovery = discover_agents(run_cwd, scope);
    let Some(agent) = discovery
        .agents
        .iter()
        .find(|a| a.name == agent_name)
        .cloned()
    else {
        let available = if discovery.agents.is_empty() {
            "none".to_string()
        } else {
            discovery
                .agents
                .iter()
                .map(|a| format!("{} ({:?})", a.name, a.source))
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(soft_error(format!(
            "Unknown agent {agent_name:?}. Available agents: {available}."
        )));
    };

    // Trust gate: project-sourced agents are repo-controlled prompts
    // that can instruct the model to run bash. Refuse them unless the
    // project is already trusted. User agents are always fine.
    if agent.source == AgentSource::Project
        && !matches!(
            crate::trust::check_trust_status(run_cwd),
            crate::trust::TrustStatus::AlreadyTrusted
        )
    {
        return Err(soft_error(format!(
            "Refusing to run project-local agent {agent_name:?}: this project is not trusted. \
             Approve it (nanopi -a) or use a user-level agent."
        )));
    }

    Ok(agent)
}

/// Run a `parallel` batch. Concurrency is bounded by the registry's
/// `max_concurrency` semaphore (extra items queue); each future owns its
/// child, so dropping the batch kills every in-flight process group.
async fn run_parallel(
    l: &Launcher,
    mut items: Vec<AgentItem>,
    scope: AgentScope,
    base_cwd: &Path,
) -> ToolOutput {
    let mut notes = scope_overlap_warnings(&items);
    if let Some(n) = apply_auto_worktree(&l.spec.merge, &mut items, base_cwd) {
        notes.push(n);
    }
    let futs = items.into_iter().map(|item| {
        let run_cwd = resolve_cwd(base_cwd, item.cwd.as_deref());
        async move {
            let display = item
                .agent
                .clone()
                .unwrap_or_else(|| GENERAL_PURPOSE_NAME.to_string());
            let task = with_scope_note(&item.task, &item.scope);
            let out = run_item(l, &item, &task, scope, &run_cwd).await;
            (display, out)
        }
    });
    let results: Vec<(String, ToolOutput)> = join_all(futs).await;
    if let Some(v) = batch_verify(&l.spec.merge, base_cwd, results.iter().map(|(_, o)| o)).await {
        notes.push(v);
    }
    let mut out = format_parallel(&results);
    if !notes.is_empty() {
        out.content = format!("{}\n\n{}", notes.join("\n"), out.content);
    }
    out
}

/// Tell the agent the write scope it was given (advisory, M5).
fn with_scope_note(task: &str, scope: &[String]) -> String {
    if scope.is_empty() {
        return task.to_string();
    }
    format!(
        "{task}\n\nWrite scope: {}. Other agents are editing other parts of the repo in parallel; \
         keep your edits inside this scope and say in your report if you had to go outside it.",
        scope.iter().map(|g| format!("`{g}`")).collect::<Vec<_>>().join(", ")
    )
}

/// Literal part of a scope glob up to its first wildcard, and whether
/// it has one.
fn glob_prefix(g: &str) -> (&str, bool) {
    let g = g.trim_start_matches("./");
    match g.find(['*', '?', '[', '{']) {
        Some(i) => (&g[..i], true),
        None => (g.trim_end_matches('/'), false),
    }
}

/// Conservative overlap test for two scope globs. A glob with a wildcard
/// may match any path starting with its literal prefix; one without is a
/// file or a directory. False positives are acceptable: the result is
/// only a soft warning.
fn scopes_overlap(a: &str, b: &str) -> bool {
    let ((pa, wa), (pb, wb)) = (glob_prefix(a), glob_prefix(b));
    let under = |path: &str, dir: &str| path == dir || path.starts_with(&format!("{dir}/"));
    match (wa, wb) {
        (true, true) => pa.starts_with(pb) || pb.starts_with(pa),
        (true, false) => pb.starts_with(pa) || under(pa, pb),
        (false, true) => pa.starts_with(pb) || under(pb, pa),
        (false, false) => under(pa, pb) || under(pb, pa),
    }
}

/// M5: pairwise check of the declared `scope`s of a parallel batch.
fn scope_overlap_warnings(items: &[AgentItem]) -> Vec<String> {
    let label = |i: usize| items[i].name.clone().or_else(|| items[i].description.clone()).unwrap_or_else(|| format!("tasks[{i}]"));
    let mut out = Vec::new();
    for i in 0..items.len() {
        for j in i + 1..items.len() {
            let hit = items[i].scope.iter().find_map(|a| {
                items[j].scope.iter().find(|b| scopes_overlap(a, b)).map(|b| (a, b))
            });
            if let Some((a, b)) = hit {
                out.push(format!(
                    "Warning: scope overlap between {} (`{a}`) and {} (`{b}`): parallel edits there may conflict at merge; \
                     consider a chain (interface first) or one task",
                    label(i), label(j)
                ));
            }
        }
    }
    out
}

/// Tools that can change files: no explicit list means the default set.
fn writes_files(item: &AgentItem) -> bool {
    item.tools.as_ref().is_none_or(|t| t.iter().any(|t| matches!(t.as_str(), "write" | "edit" | "bash")))
}

/// M5 `[workers] auto_worktree`: give every write-capable task of a
/// parallel batch (two or more of them) its own worktree when the batch
/// runs in a git repo. Returns a note when it changed anything.
fn apply_auto_worktree(policy: &MergePolicy, items: &mut [AgentItem], base_cwd: &Path) -> Option<String> {
    if !policy.auto_worktree || items.iter().filter(|i| writes_files(i)).count() < 2 {
        return None;
    }
    let mut n = 0;
    for item in items.iter_mut().filter(|i| i.isolation.is_none() && writes_files(i)) {
        if crate::worktree::detect(&resolve_cwd(base_cwd, item.cwd.as_deref())).is_some() {
            item.isolation = Some("worktree".into());
            n += 1;
        }
    }
    (n > 0).then(|| format!("auto_worktree: isolated {n} parallel write task(s) in their own worktrees"))
}

/// M5: after a batch that merged at least one worktree, run `[verify]`
/// once on the main tree (integration check), under the merge queue so
/// no merge lands mid-run. `None` when there is nothing to report.
async fn batch_verify<'a>(policy: &MergePolicy, base_cwd: &Path, outs: impl Iterator<Item = &'a ToolOutput>) -> Option<String> {
    let cmd = policy.verify.clone()?;
    let merged = outs.filter(|o| o.metadata.as_ref().is_some_and(|m| m["worktree_outcome"] == "merged")).count();
    if merged == 0 {
        return None;
    }
    let root = crate::worktree::detect(base_cwd)?;
    let timeout = policy.options().verify_timeout.unwrap_or(Duration::from_secs(600));
    let v = tokio::task::spawn_blocking(move || {
        crate::worktree::with_merge_lock(&root, || crate::worktree::run_verify(&cmd, &root, timeout))
    }).await.ok()?;
    Some(if v.ok {
        format!("integration verify on main tree after {merged} merge(s): passed ({})", v.detail)
    } else {
        format!("integration verify on main tree after {merged} merge(s): FAILED — {}", v.detail)
    })
}

/// Run a `chain`: steps in order, each seeing the prior step's output
/// via `{previous}`. Stops at the first failed step and reports where.
///
/// Where foreground dispatches are detached, the driver itself runs on a
/// task of its own (each step is then a tracked agent as well), so that
/// cancelling the turn leaves the chain running and later steps still
/// start. Its combined result goes to the outbox if nobody is waiting.
async fn run_chain(
    l: &Launcher,
    items: Vec<AgentItem>,
    scope: AgentScope,
    base_cwd: &Path,
) -> ToolOutput {
    if !l.registry.detach_foreground() {
        return run_chain_steps(l, items, scope, base_cwd).await;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (l, base_cwd) = (l.clone(), base_cwd.to_path_buf());
    let reg = Arc::clone(&l.registry);
    let wait = DetachedWait::new(rx, &reg);
    tokio::spawn(async move {
        let out = run_chain_steps(&l, items, scope, &base_cwd).await;
        let entry = format!("[chain finished] {}", out.content);
        if let Err(f) = tx.send(Finished { out, entry }) {
            reg.push_entry(f.entry);
        }
    });
    wait.result().await
}

async fn run_chain_steps(
    l: &Launcher,
    items: Vec<AgentItem>,
    scope: AgentScope,
    base_cwd: &Path,
) -> ToolOutput {
    let mut previous = String::new();
    let mut steps: Vec<(String, ToolOutput)> = Vec::new();
    for item in items {
        let task = substitute_previous(&item.task, &previous);
        let run_cwd = resolve_cwd(base_cwd, item.cwd.as_deref());
        let display = item
            .agent
            .clone()
            .unwrap_or_else(|| GENERAL_PURPOSE_NAME.to_string());
        let out = run_item(l, &item, &task, scope, &run_cwd).await;
        let failed = out.is_error;
        previous = out.content.clone();
        steps.push((display, out));
        if failed {
            break;
        }
    }
    let failed_at = steps.iter().position(|(_, o)| o.is_error);
    let mut out = format_chain(&steps, failed_at);
    if let Some(v) = batch_verify(&l.spec.merge, base_cwd, steps.iter().map(|(_, o)| o)).await {
        out.content = format!("{v}\n\n{}", out.content);
    }
    out
}

/// Child argv (pure). No credentials; the transcript lives in the agent dir.
pub fn build_child_args(
    limits: &ChildLimits, dir: &Path, tools: &[String], endpoint: Option<&ResolvedEndpoint>,
) -> Vec<String> {
    // T-04-06: a control tool name can never reach a child, however it
    // got into `tools` (defense in depth on top of `validate_tools`,
    // which already rejects it as "unknown" since `standard()` never
    // registers these).
    let tools: Vec<&str> = tools
        .iter()
        .map(String::as_str)
        .filter(|t| !CONTROL_TOOLS.iter().any(|c| c.eq_ignore_ascii_case(t)))
        .collect();
    let mut a: Vec<String> = vec![
        "-p".into(),
        "--output".into(),
        "json".into(),
        "--brief".into(),
        dir.join("brief.md").to_string_lossy().into_owned(),
        "--session-file".into(),
        dir.join("transcript.jsonl").to_string_lossy().into_owned(),
        "--max-turns".into(),
        limits.max_turns.to_string(),
        "--token-budget".into(),
        limits.token_budget.to_string(),
    ];
    if let Some(ep) = endpoint {
        let kind = match ep.effective_kind() { crate::provider::ApiKind::Openai => "openai", crate::provider::ApiKind::Anthropic => "anthropic" };
        a.extend(["--model".into(), ep.model.clone(), "--base-url".into(), ep.base_url.clone(),
            "--api-kind".into(), kind.into(), "--provider".into(), ep.vendor().id().into(),
            "--account".into(), ep.account_id.clone()]);
    }
    if !tools.is_empty() {
        a.extend(["--tools".into(), tools.join(",")]);
    }
    match limits.trust {
        Some(true) => a.push("--approve".into()),
        Some(false) | None => a.push("--distrust".into()),
    }
    a
}

/// Child environment additions (pure).
pub fn build_child_env(endpoint: Option<&ResolvedEndpoint>, agent_id: &str) -> Vec<(String, String)> {
    let mut e = vec![
        ("NANOPI_AGENT_ID".to_string(), agent_id.to_string()),
        ("NANOPI_ROLE".into(), "worker".into()),
        (
            "NANOPI_PARENT_PID".to_string(),
            std::process::id().to_string(),
        ),
    ];
    if let Some(ep) = endpoint {
        e.push(("OPENAI_API_KEY".to_string(), ep.api_key.clone()));
    }
    // Every child gets the path, granted or not: the parent decides who
    // may do what at the handshake (`mcp::ipc`), and a child with no grant
    // is refused there with a clear message rather than by a variable
    // that silently is not set. Absent when the session started no
    // channel (no MCP servers) and on platforms without Unix sockets,
    // where the child's lookup fails fast with the same kind of message.
    #[cfg(unix)]
    if let Some(server) = crate::mcp::ipc::global() {
        e.push((
            crate::mcp::ipc::SOCKET_ENV.to_string(),
            server.socket_path().to_string_lossy().into_owned(),
        ));
    }
    e
}

/// Names a child must keep even when `mcp.json` happens to reference
/// them: what it needs to run at all (`PATH`, the home and temp
/// directories), and the provider key, which it has to have to talk to
/// the model. Anything starting `NANOPI_` is kept too. Referencing one of
/// these in `mcp.json` therefore does *not* hide it from children.
const CHILD_KEEPS: &[&str] = &[
    "PATH", "HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "TMPDIR", "TMP", "TEMP",
    "OPENAI_API_KEY",
];

/// The variables to take out of a child's inherited environment (pure):
/// every name `mcp.json` references (`referenced`), minus [`CHILD_KEEPS`]
/// and `NANOPI_*`, and minus anything `build_child_env` sets explicitly.
///
/// A secret the owner wrote as `${GATEWAY_TOKEN}` in a server's `headers`
/// or `url` is the *parent's* to hold: a child that inherited it could
/// call that server itself and step around the per-agent allowlist the
/// parent enforces. This does not clear the environment: a child needs
/// `PATH`, `HOME`, proxy settings and the rest of what it inherits today.
pub fn child_env_removals(referenced: &[String], sets: &[(String, String)]) -> Vec<String> {
    referenced
        .iter()
        .filter(|n| !n.starts_with("NANOPI_"))
        .filter(|n| !CHILD_KEEPS.iter().any(|k| k.eq_ignore_ascii_case(n)))
        .filter(|n| !sets.iter().any(|(k, _)| k == *n))
        .cloned()
        .collect()
}

/// Environment for a child about to be spawned: the additions of
/// [`build_child_env`] and the removals of [`child_env_removals`], from
/// the names the loaded `mcp.json` references. Every child spawn goes
/// through here (`prepare_run`, `prepare_continue`), so a new spawn site
/// cannot forget one half.
fn configure_child_env(command: &mut Command, spec: &ChildLaunchSpec, endpoint: Option<&ResolvedEndpoint>, id: &str) {
    let sets = build_child_env(endpoint, id);
    for name in child_env_removals(&crate::mcp::credentials::referenced_env_names(), &sets) {
        command.env_remove(name);
    }
    // Account credential names are removed even if they would be kept for
    // MCP (PATH, NANOPI_*, etc.). OPENAI_API_KEY is always cleared first.
    for name in &spec.account_key_envs { command.env_remove(name); }
    command.env_remove("OPENAI_API_KEY");
    command.env(crate::profile::ENV, spec.profile.clone().unwrap_or_else(crate::profile::current));
    command
        .envs(sets)
        // CTL-06 T-04-06-04: a child never joins its parent's run — if it
        // did, it could mint ids colliding with its own parent's.
        .env_remove("NANOPI_RUN_ID");
}

/// Max bytes of `report.md` returned to the parent model (D-06): the
/// parent sees only a capped excerpt plus a pointer to the full
/// `report.md` on disk, never the child's transcript.
const PARENT_REPORT_CAP: usize = 8 * 1024;

/// Cap `text` to `PARENT_REPORT_CAP` bytes at a UTF-8 char boundary,
/// appending a truncation note naming `report_path` when cut (D-06).
/// Pure.
fn cap_report(text: String, report_path: &Path) -> String {
    if text.len() <= PARENT_REPORT_CAP {
        return text;
    }
    let mut cut = PARENT_REPORT_CAP;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut capped = text;
    capped.truncate(cut);
    capped.push_str(&format!(
        "\n…(report truncated at {} KiB; full report: {})",
        PARENT_REPORT_CAP / 1024,
        report_path.display()
    ));
    capped
}

/// Marks a registry entry `Stopped` if the dispatch future is dropped
/// before it records a terminal state.
struct StateGuard<'a> {
    reg: &'a AgentRegistry,
    id: String,
    dir: PathBuf,
    done: bool,
    /// ISO-02: carried so a dropped (stopped) dispatch still finishes
    /// its worktree — partial work must never be silently lost.
    worktree: Option<crate::worktree::Worktree>,
    merge: MergePolicy,
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        if !self.done {
            ensure_report(&self.dir, &self.id, AgentState::Stopped, "stopped by parent");
            if let Some(wt) = self.worktree.take() {
                let dir = self.dir.clone();
                let id = self.id.clone();
                let merge = self.merge.clone();
                // WR-01: this `drop` runs synchronously on whatever tokio
                // worker thread is polling the cancelled/dropped future
                // (it is a plain `Drop::drop`, which cannot `.await`).
                // Calling the blocking `finish_worktree_and_record`
                // (several `git` subprocess calls) directly here would
                // block that worker — and, in the worst case, every
                // other task scheduled on it — for as long as those `git`
                // commands take. Hand it to the blocking-task pool
                // instead so only a dedicated blocking thread pays that
                // cost; `run_body`'s own normal-exit path already does
                // the same via `spawn_blocking`, so this just makes the
                // cancelled path match it rather than special-casing a
                // synchronous call. Fire-and-forget: nothing here needs
                // to observe completion (callers that care — e.g.
                // `wait_background()` — already poll `report.md`/state
                // for the terminal outcome instead of relying on this
                // drop having finished by the time it returns).
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn_blocking(move || {
                        finish_worktree_and_record(&dir, &id, &wt, &merge);
                    });
                } else {
                    // No runtime available (e.g. dropped outside any
                    // tokio context, such as a plain unit test) — fall
                    // back to the old synchronous behavior rather than
                    // silently losing the worktree.
                    finish_worktree_and_record(&dir, &id, &wt, &merge);
                }
            }
            self.reg.set_state(&self.id, AgentState::Stopped);
        }
    }
}

/// ISO-02: run `worktree::finish_with` (D-09..D-11, M5), append its
/// outcome line to `report.md`, and record `worktree_outcome:` in
/// `brief.md`'s front matter. A `pending` outcome (dirty main tree) gets a
/// background waiter that retries until `policy.wait` runs out. Blocking
/// (shells out to `git` and the verify command); every caller runs this
/// via `spawn_blocking` so it never blocks a tokio worker thread.
fn finish_worktree_and_record(dir: &Path, id: &str, wt: &crate::worktree::Worktree, policy: &MergePolicy) -> crate::worktree::WorktreeOutcome {
    let outcome = crate::worktree::finish_with(wt, id, &policy.options());
    record_worktree_outcome(dir, wt, &outcome);
    if matches!(outcome, crate::worktree::WorktreeOutcome::Pending { .. }) && !policy.wait.is_zero() {
        spawn_pending_waiter(dir.to_path_buf(), id.to_string(), wt.clone(), policy.clone());
    }
    outcome
}

/// Append the outcome line to `report.md` and set `worktree_outcome:`.
fn record_worktree_outcome(dir: &Path, wt: &crate::worktree::Worktree, outcome: &crate::worktree::WorktreeOutcome) {
    // A late retry (the pending waiter and `/agents merge` racing) finds
    // the worktree already gone; never let that bury a landed merge.
    if matches!(outcome, crate::worktree::WorktreeOutcome::Error(_))
        && matches!(recorded_worktree_outcome(dir).as_deref(), Some("merged" | "removed"))
    {
        return;
    }
    let line = wt.report_line(outcome);
    let report_path = dir.join("report.md");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&report_path)
    {
        use std::io::Write as _;
        let _ = writeln!(f, "\n{line}");
    }
    let brief_path = dir.join("brief.md");
    if let Ok(content) = std::fs::read_to_string(&brief_path) {
        if let Some(updated) =
            crate::agent::brief::upsert_front_matter_field(&content, "worktree_outcome", outcome.key())
        {
            let _ = write_private(&brief_path, &updated);
        }
    }
}

fn recorded_worktree_outcome(dir: &Path) -> Option<String> {
    let brief = std::fs::read_to_string(dir.join("brief.md")).ok()?;
    crate::agent::brief::front_matter_get(&brief, "worktree_outcome")
}

/// How often a pending worktree retries its merge.
const PENDING_POLL: Duration = Duration::from_secs(15);

/// Retry a pending merge until it lands, stops being pending (e.g. the
/// user ran `/agents merge`), or the wait window closes. The final
/// outcome, if it changed, is recorded and sent to the orchestrator.
fn spawn_pending_waiter(dir: PathBuf, id: String, wt: crate::worktree::Worktree, policy: MergePolicy) {
    let _ = std::thread::Builder::new().name(format!("nanopi-merge-{id}")).spawn(move || {
        let deadline = std::time::Instant::now() + policy.wait;
        let still_pending = || recorded_worktree_outcome(&dir).as_deref() == Some("pending");
        let out = crate::worktree::wait_pending(&wt, &id, &policy.options(), deadline, PENDING_POLL, still_pending);
        let Some(out) = out else { return };
        if !matches!(out, crate::worktree::WorktreeOutcome::Pending { .. }) {
            record_worktree_outcome(&dir, &wt, &out);
        }
        let line = match &out {
            crate::worktree::WorktreeOutcome::Pending { .. } => format!(
                "worktree: {} still pending after {} min (main tree not clean); run `/agents merge {id}` when ready",
                wt.branch, policy.wait.as_secs() / 60
            ),
            other => wt.report_line(other),
        };
        if let Some(reg) = agent_registry::global() {
            reg.push_entry(format!("[agent {id} worktree] {line}"));
        }
    });
}

/// The agent's worktree, rebuilt from its brief, plus its recorded outcome.
fn agent_worktree(reg: &AgentRegistry, id: &str) -> Result<(PathBuf, crate::worktree::Worktree, String), String> {
    let entry = reg.snapshot().into_iter().find(|e| e.id == id)
        .ok_or_else(|| format!("no agent {id} in this run"))?;
    if !entry.state.is_terminal() {
        return Err(format!("agent {id} is still running; its worktree is merged when it finishes"));
    }
    let brief = std::fs::read_to_string(entry.dir.join("brief.md")).map_err(|e| format!("cannot read brief of {id}: {e}"))?;
    let get = |k| crate::agent::brief::front_matter_get(&brief, k);
    let (Some(path), Some(branch)) = (get("worktree"), get("branch")) else {
        return Err(format!("agent {id} did not run in a worktree"));
    };
    let wt = crate::worktree::from_front_matter(&path, &branch)?;
    Ok((entry.dir, wt, get("worktree_outcome").unwrap_or_default()))
}

/// `/agents merge <id>`: put a kept worktree (pending, verify_failed,
/// conflict fixed by hand or by `/agents resolve`) back through the merge
/// queue now. Blocking: git plus the verify command.
pub(crate) fn merge_agent_now(reg: &AgentRegistry, id: &str) -> Result<String, String> {
    let (dir, wt) = check_mergeable(reg, id)?;
    let policy = installed_launch_spec().map(|s| s.merge).unwrap_or_default();
    let out = crate::worktree::retry(&wt, id, &policy.options());
    record_worktree_outcome(&dir, &wt, &out);
    Ok(wt.report_line(&out))
}

/// The kept worktree of `id`, if it is in a state `/agents merge` can retry.
pub(crate) fn check_mergeable(reg: &AgentRegistry, id: &str) -> Result<(PathBuf, crate::worktree::Worktree), String> {
    let (dir, wt, outcome) = agent_worktree(reg, id)?;
    if !matches!(outcome.as_str(), "pending" | "verify_failed" | "conflict") {
        return Err(format!("its worktree is {}; nothing to merge", if outcome.is_empty() { "not finished" } else { &outcome }));
    }
    Ok((dir, wt))
}

/// Brief for the user-triggered conflict-fix agent (`/agents resolve`).
fn resolve_brief(wt: &crate::worktree::Worktree, main: &str, detail: &str, verify: Option<&str>) -> String {
    let verify_line = verify.map_or_else(String::new, |c| format!("\n4. Run `{c}` in the worktree and fix what fails."));
    format!(
        "Resolve the merge conflict between branch `{branch}` and the main branch `{main}`.\n\n\
         Your working directory is the git worktree {path} (branch `{branch}`). Work ONLY there: never edit, \
         checkout, merge or commit in the main tree {root}.\n\n\
         Last merge/verify failure:\n```\n{detail}\n```\n\n\
         Steps:\n1. `git merge {main}` inside the worktree.\n2. Resolve every conflict, keeping the intent of both sides \
         (read both versions; do not just pick one).\n3. Commit the merge (`git commit --no-edit`).{verify_line}\n\n\
         When done, nanopi merges the branch into the main tree through its merge queue. Report what conflicted and how you resolved it.",
        branch = wt.branch, path = wt.path.display(), root = wt.repo_root.display(),
    )
}

/// `/agents resolve <id>`: dispatch a conflict-fix agent in the kept
/// worktree (never automatic), then put the branch back through the merge
/// queue. Must be called inside a tokio runtime.
pub(crate) fn resolve_agent_conflict(reg: &Arc<AgentRegistry>, id: &str) -> Result<String, String> {
    let (dir, wt, outcome) = agent_worktree(reg, id)?;
    if !matches!(outcome.as_str(), "conflict" | "verify_failed") {
        return Err(format!("agent {id}'s worktree is {}; only a conflict or failed verify needs resolving", if outcome.is_empty() { "not finished" } else { &outcome }));
    }
    if !wt.path.exists() {
        return Err(format!("worktree {} no longer exists", wt.path.display()));
    }
    let handle = tokio::runtime::Handle::try_current().map_err(|_| "no async runtime to run the resolver".to_string())?;
    let report = std::fs::read_to_string(dir.join("report.md")).unwrap_or_default();
    let detail = report.lines().rev().find(|l| l.starts_with("worktree: ")).unwrap_or("(no detail recorded)").to_string();
    let main = crate::worktree::current_branch(&wt.repo_root).unwrap_or_else(|| "HEAD".into());
    let l = Launcher {
        registry: Arc::clone(reg),
        spec: installed_launch_spec().unwrap_or_default(),
        program: ChildProgram::default(),
    };
    let task = resolve_brief(&wt, &main, &detail, l.spec.merge.verify.as_deref());
    let cfg = AgentConfig::general_purpose();
    // Archived and gitignored under the main tree, but run in the worktree.
    let mut prepared = prepare_routed_run(&l, &cfg, &task, &wt.repo_root, Some(&format!("resolve {id} conflict")), None, None, None, None, Some("conflict resolver"), None)
        .map_err(|o| o.content)?;
    prepared.command.current_dir(&wt.path);
    if let Some(plan) = prepared.plan.as_mut() { plan.cwd = wt.path.clone(); }
    let fixer = prepared.id.clone();
    let fixer_task = fixer.clone();
    let reg2 = Arc::clone(reg);
    let (id2, policy) = (id.to_string(), l.spec.merge.clone());
    let id_for_note = id.to_string();
    let path_display = wt.path.display().to_string();
    handle.spawn(async move {
        let out = spawn_detached(&reg2, prepared).result().await;
        let line = if out.is_error {
            format!("resolver {fixer_task} failed; branch {} kept, not merged", wt.branch)
        } else {
            let (dir, wt2) = (dir.clone(), wt.clone());
            tokio::task::spawn_blocking(move || {
                let out = crate::worktree::retry(&wt2, &id2, &policy.options());
                record_worktree_outcome(&dir, &wt2, &out);
                wt2.report_line(&out)
            }).await.unwrap_or_else(|e| format!("worktree: error — {e}"))
        };
        reg2.push_entry(format!("[agent {orig} worktree, after resolve by {fixer_task}] {line}", orig = id_for_note));
    });
    Ok(format!("resolver {fixer} dispatched in {}; the branch goes through the merge queue again when it finishes", path_display))
}

/// cwds that have already had `.nanopi/agents/` registered in
/// `.gitignore` this process (D-07; one attempt per cwd is enough).
fn gitignored_cwds() -> &'static Mutex<HashSet<PathBuf>> {
    static SEEN: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    SEEN.get_or_init(|| Mutex::new(HashSet::new()))
}

fn ensure_gitignore_once(cwd: &Path) {
    let mut seen = gitignored_cwds()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if seen.contains(cwd) {
        return;
    }
    match archive::ensure_gitignore(cwd) {
        Ok(_) => {
            seen.insert(cwd.to_path_buf());
        }
        Err(e) => crate::note!("nanopi: debug: ensure_gitignore({}): {e}", cwd.display()),
    }
    // T-04-14: `.nanopi/worktrees/` holds a clone of the repo's own
    // tracked files per isolated agent — keep it out of the user's `git
    // status`/`git add -A` the same way `.nanopi/agents/` already is.
    if let Some(root) = crate::worktree::detect(cwd) {
        ensure_gitignore_entry(&root, ".nanopi/worktrees/");
    }
}

/// Append `entry` to `root/.gitignore` if an equivalent line isn't
/// already present. Append-only, never truncates. Best-effort: errors
/// are logged, never surfaced.
fn ensure_gitignore_entry(root: &Path, entry: &str) {
    let path = root.join(".gitignore");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let bare = entry.trim_end_matches('/');
    if existing.lines().any(|l| {
        let l = l.trim();
        if matches!(l, e if e == entry || e == bare || e == format!("/{entry}") || e == format!("/{bare}"))
        {
            return true;
        }
        // WR-03: a broader existing entry that is a prefix directory of
        // `entry` already covers it (e.g. `.nanopi/` already ignores
        // `.nanopi/worktrees/`) — don't append a more specific redundant
        // line on top of it. Normalize the existing line the same way
        // (strip a leading `/` anchor and any trailing `/`) before the
        // prefix check.
        let l_bare = l.strip_prefix('/').unwrap_or(l).trim_end_matches('/');
        !l_bare.is_empty() && bare.starts_with(l_bare) && bare[l_bare.len()..].starts_with('/')
    }) {
        return;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o644);
    }
    use std::io::Write as _;
    let Ok(mut f) = opts.open(&path) else {
        return;
    };
    if !existing.is_empty() && !existing.ends_with('\n') {
        let _ = f.write_all(b"\n");
    }
    let _ = f.write_all(entry.as_bytes());
    let _ = f.write_all(b"\n");
}

/// D-04: if the child left no `report.md` (killed, crashed, stopped,
/// timed out), write one atomically so the parent always has something
/// to return / show. Never overwrites an existing report.
fn ensure_report(dir: &Path, id: &str, state: AgentState, error_text: &str) {
    let report = dir.join("report.md");
    if report.exists() {
        return;
    }
    let ended = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let summary = if error_text.trim().is_empty() {
        "agent ended without a report".to_string()
    } else {
        error_text.to_string()
    };
    let body = render_report(
        &ReportMeta {
            id: id.to_string(),
            state: state.as_str().to_string(),
            ended,
            turns: None,
            tokens: None,
            limit: None,
            worktree: None,
            branch: None,
        },
        &summary,
        &[],
        &[summary.clone()],
        &[],
    );
    // Pre-create at 0600 so the atomic rename preserves perms.
    if let Err(e) = write_private(&report, "") {
        crate::note!("nanopi: debug: precreate report({}): {e}", report.display());
        return;
    }
    if let Err(e) = crate::tool::file_state::atomic_write(&report, body.as_bytes()) {
        crate::note!("nanopi: debug: ensure_report({}): {e}", report.display());
    }
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::write(path, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Output of [`prepare_run`]: the synchronous half of a dispatch
/// (reserve the slot, write `brief.md`, regenerate the index, build the
/// child command) with nothing async yet started. `run_body` consumes
/// it; `spawn_background` moves it into a `tokio::spawn`'d task.
pub(crate) struct PreparedRun {
    id: String,
    dir: PathBuf,
    command: Command,
    endpoint: Option<ResolvedEndpoint>,
    policy: ChildLaunchSpec,
    plan: Option<WorkerPlan>,
    route_note: Option<String>,
    timeout: Duration,
    /// ISO-01: the worktree the child runs in, when isolation was
    /// requested and `git` was detected. `run_body` finishes it after
    /// the child exits.
    worktree: Option<crate::worktree::Worktree>,
    /// ISO-01: isolation was requested but ignored (not a git repo / no
    /// `git` on PATH, D-08) — surfaced to the model as a warning.
    warning: Option<String>,
    /// The MCP tools this run's agent may call through the parent. Granted
    /// in `run_body`, which both dispatch paths and `send_message`
    /// continuation reach, so there is one place that has to be right.
    mcp: McpAccess,
    /// A continuation whose original `tools` list could not be found
    /// anywhere, so it runs with the default set; see [`prepare_continue`].
    /// Always `false` for a fresh dispatch.
    tools_unrecovered: bool,
}

/// The MCP tools an agent was dispatched with, and the channel that will
/// enforce them.
///
/// The channel is looked up when the run is *prepared* and carried along,
/// rather than looked up in `run_body`, so a test can hand a run its own
/// server instead of installing the process-wide one (which would race
/// every other test that asserts there is none).
struct McpAccess {
    /// Registered names (`mcp__server__tool`), lowercase. Only the grant
    /// reads them, and there is no grant without Unix sockets.
    #[cfg_attr(not(unix), allow(dead_code))]
    tools: Vec<String>,
    #[cfg(unix)]
    server: Option<Arc<crate::mcp::ipc::IpcServer>>,
}

impl McpAccess {
    /// What `tools` (an agent's whole `tools` list) asks of the channel:
    /// just its `mcp__…` names. The list was validated against the
    /// channel by `validate_tools` when the model supplied it inline;
    /// an agent *file's* own list is not validated, and a name the channel
    /// does not serve is harmless — it is granted, and can never be
    /// listed or called.
    fn for_tools(tools: &[String]) -> Self {
        Self {
            tools: tools
                .iter()
                .filter(|t| crate::mcp::proxy::is_mcp_name(t))
                .map(|t| t.trim().to_ascii_lowercase())
                .collect(),
            #[cfg(unix)]
            server: crate::mcp::ipc::global(),
        }
    }
}

/// An agent's grant on the parent's channel, held for as long as its
/// process can run. Dropping it revokes — on normal exit, and when the
/// dispatch future is dropped (a stop, Ctrl-C), so a finished or killed
/// agent's id can never be used again.
struct McpGrant {
    #[cfg(unix)]
    held: Option<(Arc<crate::mcp::ipc::IpcServer>, String)>,
}

impl McpGrant {
    /// Grant *before* the child is spawned: the child connects as soon as
    /// it starts, and an id with no grant is refused at the handshake.
    /// Nothing is granted to an agent with no MCP tools, so the channel
    /// refuses it outright rather than serving it an empty list.
    #[cfg_attr(not(unix), allow(unused_variables))]
    fn acquire(access: &McpAccess, id: &str) -> Self {
        #[cfg(unix)]
        {
            if let (false, Some(server)) = (access.tools.is_empty(), &access.server) {
                server.grant(id, access.tools.iter().cloned());
                return Self { held: Some((Arc::clone(server), id.to_string())) };
            }
            Self { held: None }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    /// Tie the grant to the spawned process, right after the spawn
    /// returns (see `IpcServer::bind_process`): a sibling that learned
    /// this agent's id cannot then use its tools.
    #[cfg_attr(not(unix), allow(unused_variables))]
    fn bind(&self, pid: u32) {
        #[cfg(unix)]
        if let Some((server, id)) = &self.held {
            server.bind_process(id, pid);
        }
    }
}

impl Drop for McpGrant {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some((server, id)) = self.held.take() {
            server.revoke(&id);
        }
    }
}

impl PreparedRun {
    /// Whether this is a continuation that had to fall back to the default
    /// tool set because no record of its `tools` list survived. The caller
    /// tells the model, as it does for MCP tools that do not carry over.
    pub(crate) fn tools_unrecovered(&self) -> bool {
        self.tools_unrecovered
    }

    /// `.nanopi/agents/<run>/<id>/`, for `{id, state, archive_path}`.
    fn archive_path(&self) -> String {
        self.dir.to_string_lossy().into_owned()
    }
}

/// The synchronous prepare step shared by `run_single` and
/// `spawn_background` (CTL-01): reserve the slot, write `brief.md`,
/// regenerate the run index, build the child command. `Err` carries an
/// already-terminal `ToolOutput` (reserve failed, or brief-write failed
/// and the entry was marked `Failed`) — no spawn occurs either way.
/// Names other agents of this run already carry (from their briefs),
/// so a fallback name is never shared.
fn names_in_use(reg: &AgentRegistry, except: &str) -> Vec<String> {
    reg.snapshot()
        .into_iter()
        .filter(|e| e.id != except)
        .filter_map(|e| {
            let brief = std::fs::read_to_string(e.dir.join("brief.md")).ok()?;
            crate::agent::brief::front_matter_get(&brief, "name")
        })
        .collect()
}

fn resolve_worker_model(
    spec: &ChildLaunchSpec, agent: &AgentConfig, cwd: &Path, choice: Option<&str>, reason: Option<&str>, role: Option<&str>,
) -> Result<(Option<ResolvedEndpoint>, RouteRecord), ToolOutput> {
    if let (Some(routing), Some(parent)) = (&spec.routing, &spec.parent) {
        let restriction = crate::config::project_worker_pool(cwd).map_err(soft_error)?;
        let (ep, mut route) = routing.resolve(parent, &agent.name, role, agent.model.as_deref(), choice, reason,
            restriction.as_ref(), |k| std::env::var(k).ok()).map_err(soft_error)?;
        if let Some(reason) = route.reason.as_mut() {
            *reason = redact(&redact(reason, parent), &ep).chars().take(200).collect();
        }
        return Ok((Some(ep), route));
    }
    let endpoint = spec.parent.clone().map(|mut p| {
        if let Some(model) = &agent.model {
            // Preserve legacy vendor pinning even with a different inline model.
            p.provider = Some(p.vendor().id().into());
            p.model = model.clone();
        }
        p
    });
    let route = RouteRecord {
        account: endpoint.as_ref().map(|p| p.account_id.clone()),
        model: endpoint.as_ref().map(|p| p.model.clone()),
        source: None, reason: None,
    };
    Ok((endpoint, route))
}

fn redact(text: &str, ep: &ResolvedEndpoint) -> String {
    crate::provider::redact_diagnostic(text, &ep.api_key, &ep.base_url)
}

#[derive(Clone)]
struct WorkerPlan {
    spec: ChildLaunchSpec,
    program: ChildProgram,
    cwd: PathBuf,
    tools: Vec<String>,
    needs: BriefNeeds,
    fallbacks: Vec<WorkerModel>,
}

#[derive(Clone, Copy)]
struct BriefNeeds {
    vision: bool,
    estimated_tokens: u64,
}

impl BriefNeeds {
    fn new(task: &str, role: &str) -> Self {
        // Briefs are text-only today. Recognize inline Markdown images and
        // image data URIs; plain paths in prose don't imply an attachment.
        Self {
            vision: task.contains("](") && task.contains("![") || task.contains("data:image/"),
            estimated_tokens: (task.len().saturating_add(role.len()) as u64).div_ceil(4),
        }
    }

    fn check(self, m: &WorkerModel) -> Result<(), String> {
        // An empty explicit list means the default worker toolset, not no tools.
        if (self.vision && m.tags.vision == Some(false)) || m.tags.tools == Some(false) {
            let capability = if self.vision && m.tags.vision == Some(false) { "vision" } else { "tools" };
            return Err(format!("Worker model {} does not support required {capability}", m.id));
        }
        Ok(())
    }

    fn context_warning(self, m: &WorkerModel) -> Option<String> {
        let ctx = m.context?;
        (self.estimated_tokens.saturating_mul(5) > u64::from(ctx) * 3).then(|| {
            format!("estimated brief context ({} tokens) exceeds 60% of {}'s context window ({ctx})", self.estimated_tokens, m.id)
        })
    }
}

fn worker_block(reg: &AgentRegistry, spec: &ChildLaunchSpec, account: &str, model: &str) -> Option<String> {
    crate::config::disabled_model(&spec.disabled_models, account, model)
        .or_else(|| reg.account_down(account).then(|| "account circuit open".into()))
        .or_else(|| spec.health_home.as_deref().and_then(|home| crate::provider::health::snapshot(home).block(account, model)))
        .or_else(|| (reg.remaining_tokens(&spec.budget, account, model) == Some(0)).then(|| "budget".into()))
}

fn blocked_route_note(block: &str) -> String {
    if block == "budget" { "downgraded: budget".into() } else { format!("fallback: {block}") }
}

impl WorkerPlan {
    fn fallback(&mut self, reg: &AgentRegistry, reason: &str) -> Option<(ResolvedEndpoint, RouteRecord)> {
        let (routing, parent) = (self.spec.routing.as_ref()?, self.spec.parent.as_ref()?);
        // Recheck the target project's whitelist, even when it changed while
        // the first child was running. Do not re-resolve any failed route.
        let additional = crate::config::project_worker_pool(&self.cwd).ok()?;
        while !self.fallbacks.is_empty() {
            let m = self.fallbacks.remove(0);
            if !routing.allows(&m, additional.as_ref()) || self.needs.check(&m).is_err()
                || worker_block(reg, &self.spec, &m.account, &m.model).is_some()
            {
                continue;
            }
            if let Ok(ep) = routing.endpoint(parent, &m, |k| std::env::var(k).ok()) {
                return Some((ep, RouteRecord {
                    account: Some(m.account), model: Some(m.model), source: Some("fallback".into()), reason: Some(reason.into()),
                }));
            }
        }
        None
    }

    fn command(&self, endpoint: &ResolvedEndpoint, dir: &Path, cwd: &Path, id: &str, remaining: Option<u64>) -> Command {
        let mut limits = self.spec.limits.clone();
        if let Some(remaining) = remaining {
            limits.token_budget = limits.token_budget.min(remaining);
        }
        let mut command = self.program.command();
        command.args(build_child_args(&limits, dir, &self.tools, Some(endpoint))).current_dir(cwd);
        configure_child_env(&mut command, &self.spec, Some(endpoint), id);
        command
    }

    fn context_warning(&self, endpoint: &ResolvedEndpoint) -> Option<String> {
        self.needs.context_warning(self.spec.routing.as_ref()?.metadata(&endpoint.account_id, &endpoint.model)?)
    }
}

/// Preserve the brief body/amendments verbatim across a retry. A new
/// transcript prevents replaying failed-attempt context to another account.
fn persist_fallback_route(dir: &Path, route: &RouteRecord, previous: &ResolvedEndpoint) -> std::io::Result<()> {
    use crate::agent::brief::{brief_write_lock, upsert_front_matter_field};
    let _guard = brief_write_lock().lock().unwrap_or_else(|e| e.into_inner());
    let path = dir.join("brief.md");
    let mut text = std::fs::read_to_string(&path)?;
    let from = crate::worker_routing::model_label(&previous.account_id, &previous.model);
    for (key, value) in [("account", route.account.as_deref()), ("model", route.model.as_deref()),
        ("route_source", route.source.as_deref()), ("route_reason", route.reason.as_deref()),
        ("route_previous", Some(from.as_str()))] {
        if let Some(value) = value {
            text = upsert_front_matter_field(&text, key, value)
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid brief front-matter"))?;
        }
    }
    super::file_state::atomic_write(&path, text.as_bytes())
}

fn archive_first_attempt(dir: &Path) -> std::io::Result<()> {
    let archive = dir.join("first-attempt");
    std::fs::create_dir(&archive)?;
    // Move files only after the child and its process group are gone.
    // If any move fails, restore files already moved and don't retry.
    let files = ["transcript.jsonl", "report.md"];
    let mut moved = Vec::new();
    for file in files {
        match std::fs::rename(dir.join(file), archive.join(file)) {
            Ok(()) => moved.push(file),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
            Err(e) => {
                for file in moved { let _ = std::fs::rename(archive.join(file), dir.join(file)); }
                return Err(e);
            }
        }
    }
    Ok(())
}

fn prepare_run(
    l: &Launcher,
    agent: &AgentConfig,
    task: &str,
    cwd: &Path,
    label: Option<&str>,
    name: Option<&str>,
    isolation: Option<&str>,
) -> Result<PreparedRun, ToolOutput> {
    prepare_routed_run(l, agent, task, cwd, label, name, isolation, None, None, None, None)
}

/// Pick the first usable route from the preference order (Auto first
/// promotes the Triage choice). Return the remaining roster for failover.
fn select_profile_worker<'a>(
    l: &Launcher, routing: &'a WorkerRouting, parent: &ResolvedEndpoint, needs: BriefNeeds,
    additional: Option<&crate::config::WorkersSection>,
    triaged: Option<Result<crate::router::TriageDecision, String>>,
) -> Result<(ResolvedEndpoint, RouteRecord, Vec<WorkerModel>, Option<String>), ToolOutput> {
    let mut candidates = routing.ranked(additional);
    let mut triage_pick = None;
    let mut note = None;
    match triaged {
        Some(Ok(d)) => {
            if let Some(i) = candidates.iter().position(|m| m.id == d.model) {
                let pick = candidates.remove(i);
                candidates.insert(0, pick);
                triage_pick = Some(d);
            } else {
                note = Some("triage fallback: model is not in the active worker pool".into());
            }
        }
        Some(Err(e)) => note = Some(format!("triage fallback: {e}")),
        None => {}
    }
    let (source, why) = routing.preference_route();
    let mut remaining = candidates.into_iter();
    let mut unavailable = None;
    while let Some(m) = remaining.next() {
        let resolved = needs.check(m).and_then(|()| {
            if let Some(block) = worker_block(&l.registry, &l.spec, &m.account, &m.model) {
                return Err(format!("{}: {block}", m.id));
            }
            routing.endpoint(parent, m, |k| std::env::var(k).ok())
                .map_err(|_| format!("{}: endpoint unavailable", m.id))
        });
        match resolved {
            Ok(ep) => {
                let (source, reason) = if let Some(d) = triage_pick.take() {
                    ("triage", redact(&redact(&d.reason, parent), &ep))
                } else {
                    (source, note.clone().unwrap_or_else(|| why.into()))
                };
                let route = RouteRecord { account: Some(m.account.clone()), model: Some(m.model.clone()),
                    source: Some(source.into()), reason: Some(reason.chars().take(200).collect()) };
                let fallbacks = remaining.filter(|next| routing.may_fallback(m, next)).cloned().collect();
                return Ok((ep, route, fallbacks, note));
            }
            Err(e) => {
                if triage_pick.take().is_some() { note = Some(format!("triage fallback: {e}")); }
                unavailable.get_or_insert(e);
            }
        }
    }
    Err(soft_error(unavailable.unwrap_or_else(|| "No worker models in the active profile/project pool".into())))
}

#[allow(clippy::too_many_arguments)]
fn prepare_routed_run(
    l: &Launcher, agent: &AgentConfig, task: &str, cwd: &Path, label: Option<&str>,
    name: Option<&str>, isolation: Option<&str>, choice: Option<&str>, reason: Option<&str>, role: Option<&str>,
    triaged: Option<Result<crate::router::TriageDecision, String>>,
) -> Result<PreparedRun, ToolOutput> {
    let reg = &*l.registry;
    let tools = agent.tools.clone().unwrap_or_default();
    let mut plan = None;
    let mut route_note = None;
    let (endpoint, route) = if let (Some(routing), Some(parent)) = (&l.spec.routing, &l.spec.parent) {
        let additional = crate::config::project_worker_pool(cwd).map_err(soft_error)?;
        let needs = BriefNeeds::new(task, if agent.system_prompt.trim().is_empty() { &agent.description } else { &agent.system_prompt });
        if routing.preference.is_some() && !routing.pinned(&agent.name, role, agent.model.as_deref()) {
            let (ep, route, fallbacks, note) = select_profile_worker(l, routing, parent, needs, additional.as_ref(), triaged)?;
            route_note = note;
            plan = Some(WorkerPlan { spec: l.spec.clone(), program: l.program.clone(), cwd: cwd.into(), tools: tools.clone(), needs, fallbacks });
            (Some(ep), route)
        } else {
            let (model, mut route) = match triaged {
                None => {
                    let (model, route) = routing.select(&agent.name, role, agent.model.as_deref(), choice, reason, additional.as_ref()).map_err(soft_error)?;
                    needs.check(model).map_err(soft_error)?;
                    (model, route)
                }
                Some(triaged) => {
                    // M6: the triage's pick passes the same guardrails as an
                    // orchestrator pick; any failure falls back to the
                    // orchestrator's suggestion, then the worker default.
                    let mut note = match triaged {
                        Ok(d) => match routing.select_from(&agent.name, role, agent.model.as_deref(), Some(&d.model), Some(&d.reason), "triage", additional.as_ref()) {
                            Err(_) => Err("triage fallback: model is not in the active worker pool".into()),
                            Ok((m, _)) if needs.check(m).is_err() => Err(format!("triage fallback: {}", needs.check(m).unwrap_err())),
                            Ok((m, _)) if worker_block(reg, &l.spec, &m.account, &m.model).is_some() => {
                                Err(format!("triage fallback: {} blocked ({})", m.id, worker_block(reg, &l.spec, &m.account, &m.model).unwrap_or_default()))
                            }
                            Ok(ok) => Ok(ok),
                        },
                        Err(e) => Err(format!("triage fallback: {e}")),
                    };
                    if let Err(n) = &note {
                        let suggested = routing.select(&agent.name, role, agent.model.as_deref(), choice, reason, additional.as_ref())
                            .ok().filter(|(m, _)| needs.check(m).is_ok());
                        let n = n.clone();
                        note = match suggested {
                            Some(ok) => Ok(ok),
                            None => {
                                let (model, route) = routing.select(&agent.name, role, agent.model.as_deref(), None, None, additional.as_ref()).map_err(soft_error)?;
                                needs.check(model).map_err(soft_error)?;
                                Ok((model, route))
                            }
                        };
                        route_note = Some(n);
                    }
                    let (model, mut route) = note.map_err(soft_error)?;
                    if route.reason.is_none() { route.reason = route_note.clone(); }
                    (model, route)
                }
            };
            let mut fallbacks = routing.fallbacks(model, additional.as_ref());
            if let Some(i) = fallbacks.iter().position(|m| m.id == model.id) {
                fallbacks.drain(..=i);
            }
            let mut seen = HashSet::from([model.id.as_str()]);
            let mut worker = WorkerPlan {
                spec: l.spec.clone(), program: l.program.clone(), cwd: cwd.into(), tools: tools.clone(), needs,
                fallbacks: fallbacks.into_iter().filter(|m| seen.insert(m.id.as_str())).cloned().collect(),
            };
            let selected = if let Some(block) = worker_block(reg, &l.spec, &model.account, &model.model) {
                let note = blocked_route_note(&block);
                let selected = worker.fallback(reg, &note).ok_or_else(|| soft_error(format!("Cannot start {}: {block}; no eligible fallback", model.id)))?;
                route_note = Some(note);
                selected
            } else {
                let ep = routing.endpoint(parent, model, |k| std::env::var(k).ok()).map_err(soft_error)?;
                if let Some(reason) = route.reason.as_mut() {
                    *reason = redact(&redact(reason, parent), &ep).chars().take(200).collect();
                }
                (ep, route)
            };
            plan = Some(worker);
            (Some(selected.0), selected.1)
        }
    } else {
        let resolved = resolve_worker_model(&l.spec, agent, cwd, choice, reason, role)?;
        if let Some(ep) = &resolved.0 {
            if let Some(block) = worker_block(reg, &l.spec, &ep.account_id, &ep.model) {
                return Err(soft_error(format!("Cannot start worker: {block}")));
            }
        }
        resolved
    };
    // D-07: register .nanopi/agents/ in the project .gitignore before the
    // first archive directory is created, once per cwd per process.
    ensure_gitignore_once(cwd);
    // D-03: agent dir exists before spawn; max_live enforced here.
    let (id, dir) = reg
        .reserve(&crate::paths::project_agents_dir(cwd))
        .map_err(|e| soft_error(format!("Cannot start agent {:?}: {e}", agent.name)))?;
    let console_note = route_note.as_deref().zip(endpoint.as_ref()).map(|(note, ep)| {
        let note = redact(note, ep);
        match l.spec.parent.as_ref() {
            Some(parent) => redact(&note, parent),
            None => note,
        }
    });
    reg.record_route_with_note(&id, route.clone(), l.spec.routing.is_some(), console_note.as_deref());
    let role = if agent.system_prompt.trim().is_empty() {
        (!agent.description.trim().is_empty()).then(|| agent.description.clone())
    } else {
        Some(agent.system_prompt.clone())
    };

    // ISO-01: opt-in worktree isolation. Outside a git repo (or no
    // `git` on PATH), isolation is ignored and a warning is surfaced in
    // the tool result rather than failing the dispatch (D-08). The
    // worktree path comes only from the registry's run id + the
    // reserved agent id (T-04-13) — never from model-supplied strings.
    let mut worktree = None;
    let mut warning = None;
    let mut child_cwd = cwd.to_path_buf();
    if isolation == Some("worktree") {
        match crate::worktree::detect(cwd) {
            Some(root) => match crate::worktree::create(&root, reg.run_id(), &id) {
                Ok(wt) => {
                    child_cwd = wt.path.clone();
                    worktree = Some(wt);
                }
                Err(e) => {
                    warning = Some(format!(
                        "isolation: \"worktree\" requested but could not be created ({e}); running unisolated"
                    ));
                }
            },
            None => {
                warning = Some(
                    "isolation: \"worktree\" requested but this is not a git repository \
                     (or `git` is unavailable); running unisolated"
                        .to_string(),
                );
            }
        }
    }

    let started = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let brief = render_brief_with_meta(
        &BriefSpec {
            task: task.to_string(),
            role,
            tools: tools.clone(),
            model: route.model.clone(),
        },
        &BriefMeta {
            id: id.clone(),
            state: "queued".to_string(),
            started,
            parent: reg.run_id().to_string(),
            label: label.map(str::to_string),
            name: Some(crate::agent::names::choose(name, &names_in_use(reg, &id))),
            worktree: worktree.as_ref().map(|w| w.path.to_string_lossy().into_owned()),
            branch: worktree.as_ref().map(|w| w.branch.clone()),
            route,
        },
    );
    if let Err(e) = write_private(&dir.join("brief.md"), &brief) {
        ensure_report(&dir, &id, AgentState::Failed, &format!("cannot write brief: {e}"));
        reg.set_state(&id, AgentState::Failed);
        return Err(failed_output(&format!("cannot write brief: {e}"), ""));
    }
    if let Some(run_dir) = dir.parent() {
        if let Err(e) = archive::regenerate_index(run_dir) {
            crate::note!("nanopi: debug: regenerate_index({}): {e}", run_dir.display());
        }
    }

    let mcp = McpAccess::for_tools(&tools);
    // For `send_message` on this agent once it has finished: see
    // `prepare_continue`. Recorded for every agent, restricted or not — a
    // continuation that finds nothing runs with the default set, which for
    // a restricted agent is a wider one — and on disk too, for a
    // continuation from a later process.
    reg.record_agent_tools(&id, tools.clone());
    if let Err(e) = persist_tools(&dir, &tools) {
        // Not fatal to this run; a later process falls back to the brief.
        crate::note!("nanopi: debug: cannot write {TOOLS_RECORD} in {}: {e}", dir.display());
    }

    let mut command = l.program.command();
    command
        .args(build_child_args(
            &l.spec.limits,
            &dir,
            &tools,
            endpoint.as_ref(),
        ))
        .current_dir(&child_cwd);
    configure_child_env(&mut command, &l.spec, endpoint.as_ref(), &id);

    Ok(PreparedRun {
        id,
        dir,
        command,
        endpoint,
        policy: l.spec.clone(),
        plan,
        route_note,
        timeout: l.spec.limits.timeout,
        worktree,
        warning,
        mcp,
        tools_unrecovered: false,
    })
}

/// The async half of a dispatch: acquire the concurrency permit, run
/// the child, cap and attach `report.md`, record the terminal state.
/// Returns the same `ToolOutput` shape `run_single` has always
/// returned. Shared by the foreground path and `spawn_background`'s
/// spawned task.
pub(crate) async fn run_body(reg: &AgentRegistry, prepared: PreparedRun) -> ToolOutput {
    let PreparedRun {
        id,
        dir,
        command,
        mut endpoint,
        policy,
        plan,
        route_note,
        timeout,
        worktree,
        warning,
        mcp,
        tools_unrecovered: _,
    } = prepared;
    let mut sg = StateGuard {
        reg,
        id: id.clone(),
        dir: dir.clone(),
        done: false,
        worktree: worktree.clone(),
        merge: policy.merge.clone(),
    };

    let mut command = Some(command);
    let mut plan = plan;
    let child_cwd = worktree.as_ref().map(|w| w.path.as_path());
    let mut retried = false;
    let mut last_failure = None;
    let mut switched = false;
    let mut notes = route_note.into_iter().collect::<Vec<_>>();
    let mut out = loop {
        let account_limit = endpoint.as_ref().and_then(|ep| {
            policy.account_limits.get(&ep.account_id).map(|&n| (ep.account_id.as_str(), n))
        });
        let frontier_limit = endpoint.as_ref().filter(|ep| crate::models::is_frontier(&ep.model))
            .and(policy.budget.max_frontier_parallel);
        let permits = reg.acquire_worker(account_limit, frontier_limit).await;
        if reg.is_closed() { break failed_output("worker registry is shutting down", ""); }
        let mut remaining = None;
        if let Some(ep) = &endpoint {
            remaining = reg.remaining_tokens(&policy.budget, &ep.account_id, &ep.model);
            if let Some(block) = worker_block(reg, &policy, &ep.account_id, &ep.model) {
                drop(permits);
                let note = blocked_route_note(&block);
                if !retried {
                    if let Some((next, route)) = plan.as_mut().and_then(|p| p.fallback(reg, &note)) {
                        if persist_fallback_route(&dir, &route, ep).is_ok() {
                            reg.record_route(&id, route, true);
                            notes.push(note.into());
                            endpoint = Some(next);
                            switched = true;
                            continue;
                        }
                    }
                }
                notes.push(format!("worker not started: {block}; no eligible fallback"));
                break last_failure.unwrap_or_else(|| failed_output(&format!("worker not started: {block}"), ""));
            }
        }
        if let (Some(plan), Some(ep)) = (&plan, &endpoint) {
            if switched || remaining.is_some_and(|n| n < policy.limits.token_budget) {
                command = Some(plan.command(ep, &dir, child_cwd.unwrap_or(&plan.cwd), &id, remaining));
            }
            if let Some(warning) = plan.context_warning(ep) {
                notes.push(format!("Warning: {warning}"));
            }
        }
        let Some(cmd) = command.take() else { unreachable!("each attempt has a command") };
        reg.set_state(&id, AgentState::Running);
        // No grant while queued. Revoke it before any retry or terminal state.
        let grant = McpGrant::acquire(&mcp, &id);
        let mut out = spawn_and_collect_with(cmd, timeout, |pid| {
            reg.set_pid(&id, pid);
            grant.bind(pid);
        }).await;
        drop(grant);
        let kind = out.metadata.as_ref().filter(|m| m["status"] == "failed")
            .and_then(|m| serde_json::from_value::<ErrorKind>(m["error_kind"].clone()).ok())
            .unwrap_or(ErrorKind::Other);
        if let Some(ep) = &endpoint {
            out.content = redact(&out.content, ep);
            if let Some(meta) = &mut out.metadata {
                if meta.get("usage").is_some_and(Value::is_object) {
                    reg.record_worker_usage(&ep.account_id, &ep.model, &meta["usage"]);
                }
                // Attribute usage and policy events to the launched route,
                // not to identifiers echoed by a child process.
                meta["account"] = json!(ep.account_id);
                meta["model"] = json!(ep.model);
                for key in ["stderr_tail", "error"] {
                    if let Some(text) = meta[key].as_str() { meta[key] = json!(redact(text, ep)); }
                }
            }
            if kind == ErrorKind::Auth && policy.health_home.as_deref().is_none_or(|home| {
                crate::provider::health::snapshot(home).block(&ep.account_id, &ep.model).is_none()
            }) {
                reg.trip_account(&ep.account_id);
                notes.push(format!("account {} circuit opened for 10 minutes", ep.account_id));
            }
        }
        // Publish usage/circuit state before waking any queued child.
        drop(permits);
        if retried || kind == ErrorKind::Other { break out; }
        let (Some(plan), Some(ep)) = (plan.as_mut(), endpoint.as_ref()) else { break out };
        let kind = serde_json::to_value(kind).unwrap();
        let note = format!("fallback: provider {} on {}", kind.as_str().unwrap_or("other"),
            crate::worker_routing::model_label(&ep.account_id, &ep.model));
        let Some((next, route)) = plan.fallback(reg, &note) else { break out };
        if let Some(wt) = worktree.clone() {
            let unchanged = tokio::task::spawn_blocking(move || crate::worktree::unchanged(&wt)).await.unwrap_or(false);
            if !unchanged {
                notes.push("fallback skipped: worktree changed or could not be verified clean".into());
                break out;
            }
        }
        if let Err(e) = archive_first_attempt(&dir).and_then(|()| persist_fallback_route(&dir, &route, ep)) {
            notes.push(format!("fallback skipped: unable to preserve first attempt ({})", e.kind()));
            break out;
        }
        reg.record_route(&id, route, true);
        // The first process is gone. Stop must not target a reused pid while queued.
        reg.clear_pid(&id);
        reg.set_state(&id, AgentState::Queued);
        notes.push(note);
        last_failure = Some(out);
        endpoint = Some(next);
        retried = true;
        switched = true;
    };

    let status = out
        .metadata
        .as_ref()
        .and_then(|m| m.get("status"))
        .and_then(|v| v.as_str())
        .unwrap_or("failed")
        .to_string();
    let state = match status.as_str() {
        "completed" => AgentState::Completed,
        "limit_reached" => AgentState::LimitReached,
        _ => AgentState::Failed,
    };
    // D-04: the child may have died without writing report.md (killed,
    // crashed, timed out) — guarantee one exists before reading it back.
    let error_text = if out.is_error {
        out.content.clone()
    } else {
        String::new()
    };
    ensure_report(&dir, &id, state, &error_text);

    // ISO-02: finish the worktree (commit/remove/merge/conflict) for
    // every terminal state, including failed/limit_reached — partial
    // work is never discarded. Blocking (shells out to `git`), so it
    // runs on a blocking thread rather than the async executor.
    let mut worktree_outcome = None;
    if let Some(wt) = worktree {
        let dir2 = dir.clone();
        let id2 = id.clone();
        let merge = policy.merge.clone();
        worktree_outcome = tokio::task::spawn_blocking(move || {
            finish_worktree_and_record(&dir2, &id2, &wt, &merge)
        })
        .await
        .ok();
    }

    let report = dir.join("report.md");
    if let Ok(text) = std::fs::read_to_string(&report) {
        let text = endpoint.as_ref().map_or_else(|| text.clone(), |ep| redact(&text, ep));
        let text = cap_report(text, &report);
        out.content = if out.is_error {
            format!("{}\n\n--- report.md ---\n{text}", out.content)
        } else if status == "limit_reached" {
            let limit = out
                .metadata
                .as_ref()
                .and_then(|m| m["limit"].as_str())
                .unwrap_or("limit")
                .to_string();
            format!("[agent stopped: {limit} reached]\n\n{text}")
        } else {
            text
        };
        if let Some(m) = out.metadata.as_mut() {
            m["report_path"] = json!(report.to_string_lossy());
        }
    }
    if let Some(m) = out.metadata.as_mut() {
        m["agent_id"] = json!(id);
        m["agent_dir"] = json!(dir.to_string_lossy());
        if let Some(o) = &worktree_outcome {
            m["worktree_outcome"] = json!(o.key());
        }
    }
    // M5: a worktree that failed verification is not merged; say so up
    // front so the orchestrator cannot mistake the run for a landed change.
    if let Some(o @ crate::worktree::WorktreeOutcome::VerifyFailed { branch, .. }) = &worktree_outcome {
        notes.push(format!("verify_failed: {branch} was NOT merged ({})", o.key()));
    }
    if let Some(w) = warning { notes.push(format!("Warning: {w}")); }
    if !notes.is_empty() {
        out.content = format!("{}\n\n{}", notes.join("\n"), out.content);
        if let Some(m) = out.metadata.as_mut() { m["route_notes"] = json!(notes); }
    }

    reg.set_state(&id, state);
    sg.done = true;
    out
}

/// One tracked, capped, briefed child dispatch. Always in-band.
pub async fn run_single(
    l: &Launcher,
    agent: &AgentConfig,
    task: &str,
    cwd: &Path,
    label: Option<&str>,
    name: Option<&str>,
    isolation: Option<&str>,
) -> ToolOutput {
    match prepare_run(l, agent, task, cwd, label, name, isolation) {
        Ok(prepared) => run_body(&l.registry, prepared).await,
        Err(soft) => soft,
    }
}

/// `background: true` dispatch (CTL-01/D-01): prepare synchronously,
/// then hand `run_body` to `tokio::spawn` raced against a cancellation
/// token, and return `{id, state, archive_path}` WITHOUT awaiting the
/// task. When finished (normally or stopped), the capped report is
/// pushed to the registry's outbox for later injection (CTL-05/D-06).
pub(crate) fn spawn_background(reg: &Arc<AgentRegistry>, prepared: PreparedRun) -> ToolOutput {
    let id = prepared.id.clone();
    let archive_path = prepared.archive_path();
    let route_note = prepared.route_note.clone();
    spawn_tracked(reg, prepared, None);
    ToolOutput {
        content: json!({
            "id": id,
            "state": AgentState::Queued.as_str(),
            "archive_path": archive_path,
            "note": BACKGROUND_NOTE,
            "route_note": route_note,
        })
        .to_string(),
        is_error: false,
        metadata: Some(json!({"agent_id": id, "agent_dir": archive_path})),
        images: Vec::new(),
    }
}

/// The tool result recorded for a call of `tool` that the user cancelled
/// before it returned. For `agent` in a session where dispatches are
/// detached (the TUI) it says the agents were NOT stopped: without that,
/// the model reads "cancelled", assumes its agents died, and starts them
/// again.
pub(crate) fn cancelled_call_note(tool: &str) -> String {
    cancelled_call_note_with(tool, agent_registry::global().is_some_and(|r| r.detach_foreground()))
}

fn cancelled_call_note_with(tool: &str, detached: bool) -> String {
    if detached && tool.eq_ignore_ascii_case("agent") {
        "[cancelled by user before the tool returned. The agents it dispatched were NOT stopped: \
         they keep running, and each report is added to the conversation when it finishes. \
         list_agents shows them; do not dispatch them again.]"
            .to_string()
    } else {
        "[cancelled by user before tool completed]".to_string()
    }
}

/// What a detached run hands to whoever awaits it: the tool result, and
/// the outbox text that stands in for it if nobody is there to take it.
struct Finished {
    out: ToolOutput,
    entry: String,
}

/// The waiting half of a detached foreground dispatch. Awaiting
/// [`result`](Self::result) gives the tool result like a plain foreground
/// call would. Dropping it first (the turn was cancelled) leaves the
/// agent running; whatever it produced, now or later, goes to the outbox
/// instead, so a result is delivered exactly once: to the caller or to
/// the next turn, never both and never neither.
struct DetachedWait {
    rx: Option<tokio::sync::oneshot::Receiver<Finished>>,
    reg: Arc<AgentRegistry>,
}

impl DetachedWait {
    fn new(rx: tokio::sync::oneshot::Receiver<Finished>, reg: &Arc<AgentRegistry>) -> Self {
        Self { rx: Some(rx), reg: Arc::clone(reg) }
    }

    async fn result(mut self) -> ToolOutput {
        let got = match self.rx.as_mut() {
            Some(rx) => rx.await,
            None => unreachable!("result consumes the waiter"),
        };
        self.rx = None;
        match got {
            Ok(f) => f.out,
            Err(_) => soft_error("the agent's task ended without a result".to_string()),
        }
    }
}

impl Drop for DetachedWait {
    fn drop(&mut self) {
        // Close first, then look: a result sent before the close is
        // still in the channel and is forwarded here; one that arrives
        // after finds the channel closed and forwards itself.
        if let Some(mut rx) = self.rx.take() {
            rx.close();
            if let Ok(f) = rx.try_recv() {
                self.reg.push_entry(f.entry);
            }
        }
    }
}

/// A foreground dispatch that outlives the call awaiting it: the same
/// tracked, stoppable task as a background agent, plus a way to get the
/// result back to the caller (see [`DetachedWait`]).
fn spawn_detached(reg: &Arc<AgentRegistry>, prepared: PreparedRun) -> DetachedWait {
    let (tx, rx) = tokio::sync::oneshot::channel();
    spawn_tracked(reg, prepared, Some(tx));
    DetachedWait::new(rx, reg)
}

/// Run `prepared` on a detached, registry-tracked task. `reply`, when
/// given, receives the result for a caller still waiting; a report for
/// the outbox is pushed only when nobody takes it (always, if `None`).
fn spawn_tracked(
    reg: &Arc<AgentRegistry>,
    prepared: PreparedRun,
    reply: Option<tokio::sync::oneshot::Sender<Finished>>,
) {
    let id = prepared.id.clone();
    let dir = prepared.dir.clone();
    let endpoint = prepared.endpoint.clone();

    let token = CancellationToken::new();
    let reg_task = Arc::clone(reg);
    let token_task = token.clone();
    let id_task = id.clone();
    let dir_task = dir.clone();

    let handle = tokio::spawn(async move {
        let reg_ref = &*reg_task;
        let (final_state, out) = tokio::select! {
            biased;
            _ = token_task.cancelled() => {
                // `run_body`'s `StateGuard` is dropped mid-flight by the
                // cancellation of this branch's sibling, which already
                // marks the entry Stopped and writes the partial report
                // (ChildGuard in spawn_and_collect_with kills the group
                // on drop too). Nothing left to do here but read it back.
                (AgentState::Stopped, None)
            }
            out = run_body(reg_ref, prepared) => {
                let state = reg_ref
                    .snapshot()
                    .into_iter()
                    .find(|e| e.id == id_task)
                    .map(|e| e.state)
                    .unwrap_or(AgentState::Failed);
                (state, Some(out))
            }
        };
        let report_path = dir_task.join("report.md");
        let text = std::fs::read_to_string(&report_path).unwrap_or_default();
        let text = if let Some(ep) = &endpoint { redact(&text, ep) } else { text };
        let capped = cap_report(text, &report_path);
        let notes = out.as_ref().and_then(|out| out.metadata.as_ref())
            .and_then(|meta| meta["route_notes"].as_array());
        let routed_report = notes.and(out.as_ref()).map(|out| cap_report(out.content.clone(), &report_path));
        let entry = AgentRegistry::report_entry(&id_task, final_state, routed_report.as_deref().unwrap_or(&capped));
        match reply {
            Some(tx) => {
                let out = out.unwrap_or_else(|| ToolOutput {
                    content: format!("[agent {id_task} stopped]\n\n{capped}"),
                    is_error: true,
                    metadata: Some(json!({"agent_id": id_task, "agent_dir": dir_task.to_string_lossy()})),
                    images: Vec::new(),
                });
                if let Err(f) = tx.send(Finished { out, entry }) {
                    reg_task.push_entry(f.entry);
                }
            }
            None => reg_task.push_entry(entry),
        }
    });

    reg.track_background(&id, handle, token);
}

/// Told to the model with every background dispatch: without it, models
/// tend to keep the turn open and poll (`list_agents`, `bash sleep`),
/// which blocks the foreground conversation the dispatch was meant to
/// free up.
const BACKGROUND_NOTE: &str = "The agent is running in the background. Its report will be \
added to the conversation automatically when it finishes. Do not wait, poll list_agents, \
or sleep for it: tell the user it has started and end your turn.";

/// File in an agent's directory holding the `tools` list it was dispatched
/// with, written at dispatch: `{"tools": ["read", "grep"]}`. Empty means
/// the default set. Exists because `brief.md` is a lossy record of it
/// (`fm_value` cuts a long list at 120 characters) and the continuation of
/// an agent from an earlier process has nothing else to go on.
const TOOLS_RECORD: &str = "tools.json";

fn persist_tools(dir: &Path, tools: &[String]) -> std::io::Result<()> {
    write_private(&dir.join(TOOLS_RECORD), &json!({ "tools": tools }).to_string())
}

/// The `tools` list an agent was dispatched with, as an earlier process
/// left it on disk. `Some(vec![])` is a real answer: it was dispatched
/// without a restriction. `None` means no usable record.
///
/// Newest format first: [`TOOLS_RECORD`]. Records from before it existed
/// have only `brief.md`, whose `tools:` front-matter line is read instead;
/// it is `(all)` for no restriction, and a list cut short by `fm_value`
/// ends in `…`, in which case the half-written last name is dropped (a
/// narrower list, never a wider one).
///
/// This only ever supplies `--tools`. It never supplies an MCP grant: an
/// agent can write these files, and nothing it writes may widen what the
/// parent's channel serves it (see [`prepare_continue`]).
fn recover_tools(dir: &Path) -> Option<Vec<String>> {
    let from_record = std::fs::read_to_string(dir.join(TOOLS_RECORD))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| {
            v.get("tools")?
                .as_array()?
                .iter()
                .map(|t| t.as_str().map(str::to_string))
                .collect::<Option<Vec<String>>>()
        });
    if from_record.is_some() {
        return from_record;
    }
    let brief = std::fs::read_to_string(dir.join("brief.md")).ok()?;
    let line = crate::agent::brief::front_matter_get(&brief, "tools")?;
    let line = line.trim();
    if line == "(all)" {
        return Some(Vec::new());
    }
    let cut = line.ends_with('…');
    let mut names: Vec<String> = line
        .trim_end_matches('…')
        .split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    if cut {
        names.pop();
    }
    (!names.is_empty()).then_some(names)
}

/// Build the child command to continue a finished agent (CTL-06): same
/// id and dir, same `--session-file` transcript (which auto-resumes —
/// `session::open_or_create_at`), brief.md re-read as the task (it now
/// carries the amendment appended by the caller). Pure apart from
/// reading `l`'s resolved spec/program.
pub(crate) fn prepare_continue(l: &Launcher, id: &str, dir: &Path, cwd: &Path) -> Result<PreparedRun, String> {
    // A continued agent is spawned afresh, so it needs its `--tools` again
    // — without them it is launched with the default set, which widens a
    // restricted agent — and, for MCP tools, its grant again too (`run_body`
    // revoked the last one when the agent ended).
    //
    // The list comes from what *this process* recorded at dispatch. An
    // agent adopted from an earlier process has no such record, and its
    // list is read off disk (`recover_tools`) — for `--tools` only. The
    // MCP grant is never derived from disk, because the agent can write
    // there: an adopted agent keeps its `mcp__…` names in `--tools` (so it
    // stays as narrow as it was; its proxies are refused at the handshake)
    // but is granted nothing, and the caller says so. When no record of
    // any kind survives, the default set is the only thing left, and the
    // caller says that too.
    let (tools, granted, unrecovered) = match l.registry.recorded_agent_tools(id) {
        Some(t) => (t.clone(), t, false),
        None => match recover_tools(dir) {
            Some(t) => (t, Vec::new(), false),
            None => (Vec::new(), Vec::new(), true),
        },
    };
    let endpoint = if let Some((account, model)) = l.registry.routed_model(id) {
        let routing = l.spec.routing.as_ref().ok_or("The active profile no longer enables worker routing")?;
        let parent = l.spec.parent.as_ref().ok_or("No active worker endpoint")?;
        let restriction = crate::config::project_worker_pool(cwd)?;
        Some(routing.resume(parent, &account, &model, restriction.as_ref(), |k| std::env::var(k).ok())?)
    } else if l.spec.routing.is_some() {
        let (ep, route) = resolve_worker_model(&l.spec, &AgentConfig::general_purpose(), cwd, None, None, None)
            .map_err(|soft| soft.content)?;
        l.registry.record_route(id, route, true);
        ep
    } else {
        let ep = l.spec.parent.clone();
        // This continuation uses today's endpoint, not the one in the old brief.
        l.registry.record_route(id, RouteRecord {
            account: ep.as_ref().map(|ep| ep.account_id.clone()),
            model: ep.as_ref().map(|ep| ep.model.clone()),
            ..Default::default()
        }, false);
        ep
    };
    let mut command = l.program.command();
    command
        .args(build_child_args(&l.spec.limits, dir, &tools, endpoint.as_ref()))
        .current_dir(cwd);
    configure_child_env(&mut command, &l.spec, endpoint.as_ref(), id);
    Ok(PreparedRun {
        id: id.to_string(), dir: dir.to_path_buf(), command, endpoint,
        policy: l.spec.clone(), plan: None, route_note: None,
        timeout: l.spec.limits.timeout,
        worktree: None, warning: None, mcp: McpAccess::for_tools(&granted), tools_unrecovered: unrecovered,
    })
}

/// Continue a finished agent in the background under the same id
/// (CTL-06/D-05). Unlike [`spawn_background`], the previous `report.md`
/// (if any) is preserved: the new run's report is appended after a
/// `## Continued` marker rather than overwriting it.
pub(crate) fn spawn_continue_background(reg: &Arc<AgentRegistry>, prepared: PreparedRun) {
    let id = prepared.id.clone();
    let dir = prepared.dir.clone();
    let endpoint = prepared.endpoint.clone();
    let prev_report = std::fs::read_to_string(dir.join("report.md")).ok();

    let token = CancellationToken::new();
    let reg_task = Arc::clone(reg);
    let token_task = token.clone();
    let id_task = id.clone();
    let dir_task = dir.clone();

    let handle = tokio::spawn(async move {
        let reg_ref = &*reg_task;
        let final_state = tokio::select! {
            biased;
            _ = token_task.cancelled() => AgentState::Stopped,
            out = run_body(reg_ref, prepared) => {
                let _ = out;
                reg_ref
                    .snapshot()
                    .into_iter()
                    .find(|e| e.id == id_task)
                    .map(|e| e.state)
                    .unwrap_or(AgentState::Failed)
            }
        };
        let report_path = dir_task.join("report.md");
        if let Some(prev) = prev_report {
            if let Ok(new_text) = std::fs::read_to_string(&report_path) {
                let merged = format!("{prev}\n\n## Continued\n\n{new_text}");
                if let Err(e) = crate::tool::file_state::atomic_write(&report_path, merged.as_bytes()) {
                    crate::note!("nanopi: debug: merge continued report({}): {e}", report_path.display());
                }
            }
        }
        let text = std::fs::read_to_string(&report_path).unwrap_or_default();
        let text = if let Some(ep) = &endpoint { redact(&text, ep) } else { text };
        let capped = cap_report(text, &report_path);
        reg_task.push_report(&id_task, final_state, &capped);
    });

    reg.track_background(&id, handle, token);
}

/// Max bytes of child stdout retained (T-01-11). A larger envelope is
/// treated as unparseable rather than buffered without bound.
const STDOUT_CAP: usize = 8 * 1024 * 1024;
/// Max bytes of child stderr retained — the *tail* is kept.
const STDERR_TAIL: usize = 64 * 1024;
/// How long to keep draining pipes after the child exits (WR-04).
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// The executable (plus leading args) used to launch a child. Defaults
/// to the running binary; tests substitute `sh -c ...`.
#[derive(Debug, Clone)]
pub struct ChildProgram {
    pub program: PathBuf,
    pub leading_args: Vec<String>,
}

impl Default for ChildProgram {
    fn default() -> Self {
        Self {
            program: nanopi_invocation(),
            leading_args: Vec::new(),
        }
    }
}

impl ChildProgram {
    pub fn command(&self) -> Command {
        let mut c = Command::new(&self.program);
        c.args(&self.leading_args);
        c
    }
}

/// Human name for a common signal number.
///
/// Unix-only: its sole caller sits inside a `cfg(unix)` block (a
/// process cannot be "killed by a signal" on Windows), so without this
/// gate it is dead code there and trips `-D warnings` in CI.
#[cfg(unix)]
fn signal_name(sig: i32) -> &'static str {
    match sig {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        6 => "SIGABRT",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        15 => "SIGTERM",
        _ => "signal",
    }
}

/// In-band failure result: never an `Err`, so one child's fault cannot
/// abort the parent turn or its siblings.
fn failed_output(reason: &str, stderr_tail: &str) -> ToolOutput {
    let tail = stderr_tail.trim();
    let content = if tail.is_empty() {
        format!("Agent failed: {reason}")
    } else {
        format!("Agent failed: {reason}\n--- stderr (tail) ---\n{tail}")
    };
    ToolOutput {
        content,
        is_error: true,
        metadata: Some(json!({
            "status": "failed",
            "error": reason,
            "stderr_tail": tail,
        })),
        images: Vec::new(),
    }
}

/// Read `r` to EOF keeping at most `cap` bytes (head). Returns whether
/// anything was dropped.
async fn drain_head<R: tokio::io::AsyncRead + Unpin>(r: R, buf: &mut Vec<u8>, cap: usize) -> bool {
    let mut r = BufReader::new(r);
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => return truncated,
            Ok(n) => {
                let room = cap.saturating_sub(buf.len());
                if n > room {
                    truncated = true;
                }
                buf.extend_from_slice(&chunk[..n.min(room)]);
            }
        }
    }
}

/// Read `r` to EOF keeping only the last `cap` bytes.
async fn drain_tail<R: tokio::io::AsyncRead + Unpin>(r: R, buf: &mut Vec<u8>, cap: usize) {
    let mut r = BufReader::new(r);
    let mut chunk = [0u8; 8192];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > cap {
                    let excess = buf.len() - cap;
                    buf.drain(..excess);
                }
            }
        }
    }
}

/// Spawn a child and collect its `-p --output json` envelope. Every
/// fault (spawn error, non-zero exit, signal, timeout, garbage stdout)
/// maps to an in-band `failed_output`; this never returns `Err`.
pub async fn spawn_and_collect(command: Command, timeout: Duration) -> ToolOutput {
    spawn_and_collect_with(command, timeout, |_| {}).await
}

/// [`spawn_and_collect`] with a hook invoked with the child pid right
/// after spawn (used to record it in the registry).
async fn spawn_and_collect_with(
    mut command: Command,
    timeout: Duration,
    on_pid: impl FnOnce(u32),
) -> ToolOutput {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // RT-03: own process group, so a terminal SIGINT aimed at the parent's
    // foreground group does not reach the child, and the guard can kill
    // the child together with anything it backgrounded.
    #[cfg(unix)]
    command.process_group(0);

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => return failed_output(&format!("failed to spawn agent: {e}"), ""),
    };
    let pid = child.id();
    // Kills the whole group if this future is dropped (cancel) or times out.
    let guard = ChildGuard::new(pid);
    if let Some(pid) = pid {
        on_pid(pid);
    }

    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return failed_output("agent stdio not captured", "");
    };

    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    // `Ok(status)` = reaped normally; `Err(reason)` = failure already mapped.
    let (outcome, out_truncated) = {
        let drains = async {
            let (t, _) = tokio::join!(
                drain_head(stdout, &mut out_buf, STDOUT_CAP),
                drain_tail(stderr, &mut err_buf, STDERR_TAIL)
            );
            t
        };
        tokio::pin!(drains);
        let mut drained: Option<bool> = None;
        // Wait for the leader to exit WITHOUT reaping it (WR-03): the
        // zombie keeps the pgid reserved, so the group sweep below cannot
        // hit an unrelated group that reused the id.
        let waited = tokio::time::timeout(timeout, async {
            let exit = wait_exited(&mut child, pid);
            tokio::pin!(exit);
            tokio::select! {
                t = &mut drains => {
                    drained = Some(t);
                    (&mut exit).await
                }
                r = &mut exit => r,
            }
        })
        .await;
        match waited {
            Err(_) => {
                drop(guard); // SIGKILL the group
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                (Err(format!("timed out after {}s", timeout.as_secs_f64())), false)
            }
            Ok(Err(e)) => (Err(format!("waiting for agent: {e}")), false),
            Ok(Ok(())) => {
                // WR-04: the leader is gone. Something it spawned may
                // still hold the pipes open; give the drains a short
                // grace period instead of waiting out the full timeout.
                if drained.is_none() {
                    drained = tokio::time::timeout(DRAIN_GRACE, &mut drains).await.ok();
                }
                // Sweep stray grandchildren while the zombie still owns
                // the pgid, then let the drains see EOF and reap.
                drop(guard);
                if drained.is_none() {
                    drained = tokio::time::timeout(DRAIN_GRACE, &mut drains).await.ok();
                }
                match child.wait().await {
                    Ok(s) => (Ok(s), drained.unwrap_or(false)),
                    Err(e) => (Err(format!("waiting for agent: {e}")), false),
                }
            }
        }
    };

    let stderr_tail = String::from_utf8_lossy(&err_buf).to_string();
    let status = match outcome {
        Ok(s) => s,
        Err(reason) => return failed_output(&reason, &stderr_tail),
    };

    if !status.success() {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(sig) = status.signal() {
                return failed_output(
                    &format!("killed by signal {sig} ({})", signal_name(sig)),
                    &stderr_tail,
                );
            }
        }
        // CR-02: a JSON-mode child that fails prints a `status: failed`
        // envelope and exits 1. Prefer that envelope (it carries the real
        // error, agent_id and report_path) over the bare exit code.
        if !out_truncated {
            if let Ok(env) =
                serde_json::from_str::<JsonEnvelope>(String::from_utf8_lossy(&out_buf).trim())
            {
                if env.status.as_deref() == Some("failed") {
                    return envelope_output(env, &stderr_tail);
                }
            }
        }
        let code = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "unknown".into());
        return failed_output(&format!("exit code {code}"), &stderr_tail);
    }
    if out_truncated {
        return failed_output("unparseable output (stdout exceeded 8 MiB)", &stderr_tail);
    }

    let stdout_str = String::from_utf8_lossy(&out_buf);
    let env: JsonEnvelope = match serde_json::from_str(stdout_str.trim()) {
        Ok(e) => e,
        Err(e) => return failed_output(&format!("unparseable output: {e}"), &stderr_tail),
    };
    envelope_output(env, &stderr_tail)
}

/// Resolve once the child has exited. On unix this uses
/// `waitid(WNOWAIT)` so the child is left as a zombie (not reaped) and
/// its pid/pgid cannot be reused until `child.wait()` is called.
async fn wait_exited(child: &mut tokio::process::Child, pid: Option<u32>) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Some(pid) = pid {
        return tokio::task::spawn_blocking(move || loop {
            // SAFETY: zeroed siginfo_t is a valid out-parameter for waitid.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let r = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if r == 0 {
                return Ok(());
            }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e);
            }
        })
        .await
        .map_err(std::io::Error::other)?;
    }
    let _ = pid;
    child.wait().await.map(|_| ())
}

/// Map a parsed child envelope to the tool result.
fn envelope_output(env: JsonEnvelope, stderr_tail: &str) -> ToolOutput {
    let status = match env.status.as_deref() {
        Some(s) => s.to_string(),
        None if env.finish_reason == "error" => "failed".into(),
        None => "completed".into(),
    };
    if status == "failed" {
        let reason = env
            .error
            .clone()
            .unwrap_or_else(|| "child reported failure".into());
        let mut out = failed_output(&reason, stderr_tail);
        if let Some(m) = out.metadata.as_mut() {
            m["agent_id"] = json!(env.agent_id);
            m["report_path"] = json!(env.report_path);
            m["model"] = json!(env.model);
            m["account"] = json!(env.account);
            m["error_kind"] = json!(env.error_kind);
            m["usage"] = env.usage;
        }
        return out;
    }
    let text = final_assistant_text(&env);
    let mut content = if text.trim().is_empty() {
        "(agent produced no output)".to_string()
    } else {
        text
    };
    if status == "limit_reached" {
        let limit = env.limit.clone().unwrap_or_else(|| "limit".into());
        content = format!("[agent stopped: {limit} reached]\n\n{content}");
    }
    ToolOutput {
        content,
        is_error: false,
        metadata: Some(json!({
            "status": status,
            "limit": env.limit,
            "agent_id": env.agent_id,
            "report_path": env.report_path,
            "session_id": env.session_id,
            "model": env.model,
            "account": env.account,
            "error_kind": env.error_kind,
            "finish_reason": env.finish_reason,
            "duration_ms": env.duration_ms,
            "usage": env.usage,
        })),
        images: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_run_and_prepare_continue_strip_nanopi_run_id_from_child_env() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = AgentRegistry::new(&crate::config::AgentConfig::default());
        let l = Launcher {
            registry: reg,
            spec: ChildLaunchSpec::default(),
            program: ChildProgram {
                program: PathBuf::from("true"),
                leading_args: Vec::new(),
            },
        };
        let agent = crate::agent::agents::AgentConfig {
            name: "scout".into(),
            description: "d".into(),
            tools: Some(vec![]),
            model: None,
            system_prompt: String::new(),
            source: crate::agent::agents::AgentSource::User,
            file_path: PathBuf::from("/nonexistent/scout.md"),
        };
        let prepared = prepare_run(&l, &agent, "task", tmp.path(), None, None, None).unwrap();
        let envs: Vec<_> = prepared.command.as_std().get_envs().collect();
        assert!(
            envs.iter().any(|(k, v)| *k == "NANOPI_RUN_ID" && v.is_none()),
            "{envs:?}"
        );

        let dir = tmp.path().join("a1");
        std::fs::create_dir_all(&dir).unwrap();
        let continued = prepare_continue(&l, "a1", &dir, tmp.path()).unwrap();
        let envs2: Vec<_> = continued.command.as_std().get_envs().collect();
        assert!(
            envs2.iter().any(|(k, v)| *k == "NANOPI_RUN_ID" && v.is_none()),
            "{envs2:?}"
        );
    }

    #[test]
    fn legacy_worker_continuation_records_the_endpoint_actually_passed_to_child() {
        let tmp = tempfile::tempdir().unwrap();
        let mut l = Launcher {
            registry: AgentRegistry::new(&crate::config::AgentConfig::default()),
            spec: ChildLaunchSpec::default(),
            program: ChildProgram { program: PathBuf::from("true"), leading_args: Vec::new() },
        };
        let (id, dir) = l.registry.reserve(tmp.path()).unwrap();
        l.registry.record_route(&id, RouteRecord { model: Some("old-model".into()), ..Default::default() }, false);
        l.spec.parent = Some(endpoint_fixture("new-model"));
        let prepared = prepare_continue(&l, &id, &dir, tmp.path()).unwrap();
        assert_eq!(prepared.endpoint.unwrap().model, "new-model");
        assert_eq!(l.registry.snapshot()[0].route.model.as_deref(), Some("new-model"));

        l.spec.parent = None;
        let prepared = prepare_continue(&l, &id, &dir, tmp.path()).unwrap();
        assert!(prepared.endpoint.is_none());
        assert!(l.registry.snapshot()[0].route.model.is_none());
    }

    #[test]
    fn cap_report_leaves_small_report_unchanged() {
        let text = "a".repeat(100);
        let path = Path::new("/tmp/report.md");
        assert_eq!(cap_report(text.clone(), path), text);
    }

    #[test]
    fn cap_report_truncates_at_8kb_with_path_note() {
        let text = "x".repeat(20 * 1024);
        let path = Path::new("/tmp/agents/run/a1/report.md");
        let capped = cap_report(text, path);
        assert!(capped.len() <= PARENT_REPORT_CAP + 200);
        assert!(capped.contains("report truncated"));
        assert!(capped.contains("/tmp/agents/run/a1/report.md"));
    }

    #[test]
    fn cap_report_never_splits_a_utf8_char() {
        // Multi-byte char ('é', 2 bytes) straddling the 8 KiB cut point.
        let mut text = "a".repeat(PARENT_REPORT_CAP - 1);
        text.push('é');
        text.push_str(&"b".repeat(100));
        let path = Path::new("/tmp/report.md");
        let capped = cap_report(text, path);
        // Must be valid UTF-8 (String guarantees this) and must not
        // contain a replacement character from a bad cut.
        assert!(!capped.contains('\u{FFFD}'));
        assert!(capped.contains("report truncated"));
    }

    #[test]
    fn roster_and_all_schema_shapes_share_exactly_the_same_ids() {
        let (home, store, cfg, ep) = crate::worker_routing::tests::fixture();
        let mut spec = ChildLaunchSpec::default();
        spec.configure(home.path(), store, &cfg, ep);
        let r = spec.routing.clone().unwrap();
        let tool = AgentTool { spec: Some(spec), ..Default::default() };
        let schema = tool.spec().parameters;
        let p = &schema["properties"];
        for p in [p, &p["tasks"]["items"]["properties"], &p["chain"]["items"]["properties"]] {
            assert_eq!(p["model"]["enum"], json!(r.ids()));
            assert_eq!(p["model_reason"]["maxLength"], 200);
        }
        let prompt = crate::agent::system_prompt::worker_roster(&r);
        let ids: Vec<_> = prompt.lines().filter_map(|l| l.strip_prefix('`')?.split_once("` | ").map(|(id, _)| id)).collect();
        assert_eq!(ids, r.ids());
        assert!(!prompt.contains("fixture-alpha") && !prompt.contains("127.0.0.1"));
    }

    #[test]
    fn pool_refresh_replaces_roster_for_future_launches_not_existing_snapshots() {
        let (home, store, mut cfg, ep) = crate::worker_routing::tests::fixture();
        let mut spec = ChildLaunchSpec::default();
        spec.configure(home.path(), store.clone(), &cfg, ep.clone());
        let running = spec.clone();
        cfg.workers.as_mut().unwrap().pool.as_mut().unwrap().retain(|r| r.to_string() != "beta/org/custom");
        spec.configure(home.path(), store, &cfg, ep);
        let new = spec.routing.as_ref().unwrap();
        let old = running.routing.as_ref().unwrap();
        assert_eq!(new.mode, old.mode);
        assert!(old.ids().contains(&"beta/org/custom"));
        assert!(!new.ids().contains(&"beta/org/custom"));
        assert!(!crate::agent::system_prompt::worker_roster(new).contains("beta/org/custom"));
        assert_eq!(worker_model_schema(Some(new))["enum"], json!(new.ids()));
    }

    #[test]
    fn orchestrator_only_pool_offers_no_enum_and_roster_says_own_model() {
        let (home, store, mut cfg, ep) = crate::worker_routing::tests::fixture();
        let w = cfg.workers.as_mut().unwrap();
        w.default = None;
        w.pool = Some(vec![]);
        let mut spec = ChildLaunchSpec::default();
        spec.configure(home.path(), store.clone(), &cfg, ep.clone());
        let r = spec.routing.clone().unwrap();
        let tool = AgentTool { spec: Some(spec), ..Default::default() };
        let model = &tool.spec().parameters["properties"]["model"];
        assert!(model.get("enum").is_none() && model.get("not").is_none(), "{model}");
        let roster = crate::agent::system_prompt::worker_roster(&r);
        assert!(roster.contains("`alpha/gpt-5.4`, your own model") && !roster.contains(" | "), "{roster}");
        // With a pool: an enum including the orchestrator model, "your own model" guidance.
        cfg.workers.as_mut().unwrap().pool = Some(vec!["beta/claude-sonnet-4-5".parse().unwrap()]);
        let mut spec = ChildLaunchSpec::default();
        spec.configure(home.path(), store, &cfg, ep);
        let r = spec.routing.clone().unwrap();
        let tool = AgentTool { spec: Some(spec), ..Default::default() };
        assert_eq!(tool.spec().parameters["properties"]["model"]["enum"], json!(["alpha/gpt-5.4", "beta/claude-sonnet-4-5"]));
        let roster = crate::agent::system_prompt::worker_roster(&r);
        assert!(roster.contains("Omit `model` to use your own model; pick a pool model when a task's difficulty or fit warrants it"), "{roster}");
    }

    #[test]
    fn child_injects_only_selected_credential_and_strips_account_env_names() {
        let (home, store, cfg, ep) = crate::worker_routing::tests::fixture();
        let mut spec = ChildLaunchSpec::default();
        spec.configure(home.path(), store, &cfg, ep.clone());
        let (routed, _) = spec.routing.as_ref().unwrap().resolve(&ep, "worker", None, None,
            Some("beta/org/custom"), None, None, crate::worker_routing::tests::key).unwrap();
        let mut cmd = Command::new("unused");
        cmd.env("ALPHA_TEST_TOKEN", "fixture-alpha").env("BETA_TEST_TOKEN", "fixture-beta");
        configure_child_env(&mut cmd, &spec, Some(&routed), "a1");
        let env: std::collections::BTreeMap<_, _> = cmd.as_std().get_envs().map(|(k,v)| (k.to_str().unwrap(), v.map(|v| v.to_str().unwrap()))).collect();
        assert_eq!(env["ALPHA_TEST_TOKEN"], None);
        assert_eq!(env["BETA_TEST_TOKEN"], None);
        assert_eq!(env["OPENAI_API_KEY"], Some("fixture-beta"));
        assert_eq!(env["NANOPI_ROLE"], Some("worker"));
        let argv = build_child_args(&spec.limits, home.path(), &[], Some(&routed)).join(" ");
        assert!(argv.contains("--model org/custom --base-url http://127.0.0.1:12/v1 --api-kind anthropic --provider anthropic --account beta"));
        assert!(!argv.contains("fixture-"));
    }

    #[tokio::test]
    async fn out_of_pool_is_soft_and_does_not_reserve_an_agent() {
        let (home, store, cfg, ep) = crate::worker_routing::tests::fixture();
        let mut spec = ChildLaunchSpec::default();
        spec.configure(home.path(), store, &cfg, ep);
        let reg = AgentRegistry::new(&Default::default());
        let tool = AgentTool::with_parts(reg.clone(), spec, ChildProgram::default());
        let out = tool.execute(json!({"task":"test", "model":"beta/not-allowed"}), &ToolContext { cwd: home.path().into() }).await.unwrap();
        assert!(out.is_error && out.content.contains("beta/org/custom"));
        assert!(reg.snapshot().is_empty());
    }

    #[test]
    fn spec_schema_exposes_inline_overrides_and_optional_agent() {
        let spec = AgentTool::default().spec();
        let params = spec.parameters;
        let props = &params["properties"];
        for key in [
            "agent",
            "task",
            "role",
            "tools",
            "model",
            "description",
            "tasks",
            "chain",
            "agent_scope",
            "cwd",
        ] {
            assert!(props[key].is_object(), "missing top-level property {key}");
        }
        assert_eq!(props["tools"]["type"], json!("array"));
        assert_eq!(props["tools"]["items"]["type"], json!("string"));

        for list in ["tasks", "chain"] {
            let item_props = &props[list]["items"]["properties"];
            for key in ["agent", "task", "cwd", "role", "tools", "model", "description"] {
                assert!(
                    item_props[key].is_object(),
                    "missing {list} item property {key}"
                );
            }
            assert_eq!(props[list]["items"]["required"], json!(["task"]));
        }

        let desc = spec.description;
        assert!(desc.contains("optional"));
        assert!(desc.contains("sequence of dependent steps"));
    }

    #[test]
    fn parse_scope_defaults_to_user() {
        assert_eq!(parse_scope(&json!({})).unwrap(), AgentScope::User);
        assert_eq!(
            parse_scope(&json!({"agent_scope": "project"})).unwrap(),
            AgentScope::Project
        );
        assert_eq!(
            parse_scope(&json!({"agent_scope": "both"})).unwrap(),
            AgentScope::Both
        );
        assert!(parse_scope(&json!({"agent_scope": "nope"})).is_err());
    }

    #[test]
    fn final_assistant_text_picks_last_nonempty_assistant() {
        let env = JsonEnvelope {
            session_id: "s".into(),
            model: "m".into(),
            finish_reason: "stop".into(),
            duration_ms: 0,
            usage: json!({}),
            messages: vec![
                json!({"role": "user", "content": "hi"}),
                json!({"role": "assistant", "content": "first"}),
                json!({"role": "user", "content": "again"}),
                json!({"role": "assistant", "content": "final answer"}),
            ],
            ..Default::default()
        };
        assert_eq!(final_assistant_text(&env), "final answer");
    }

    #[test]
    fn final_assistant_text_empty_when_no_assistant() {
        let env = JsonEnvelope {
            session_id: "s".into(),
            model: "m".into(),
            finish_reason: "stop".into(),
            duration_ms: 0,
            usage: json!({}),
            messages: vec![json!({"role": "user", "content": "hi"})],
            ..Default::default()
        };
        assert_eq!(final_assistant_text(&env), "");
    }

    fn ok_output(content: &str) -> ToolOutput {
        ToolOutput {
            content: content.into(),
            is_error: false,
            metadata: Some(json!({"finish_reason": "stop", "usage": {"input": 1}})),
            images: Vec::new(),
        }
    }

    #[test]
    fn select_mode_requires_exactly_one() {
        assert_eq!(select_mode(&json!({"task": "x"})).unwrap(), Mode::Single);
        assert_eq!(select_mode(&json!({"tasks": []})).unwrap(), Mode::Parallel);
        assert_eq!(select_mode(&json!({"chain": []})).unwrap(), Mode::Chain);
        // none
        assert!(select_mode(&json!({"agent": "a"})).is_err());
        // more than one
        assert!(select_mode(&json!({"task": "x", "tasks": []})).is_err());
        assert!(select_mode(&json!({"tasks": [], "chain": []})).is_err());
        assert!(select_mode(&json!({"task": "x", "tasks": [], "chain": []})).is_err());
    }

    #[test]
    fn substitute_previous_replaces_all_occurrences() {
        assert_eq!(substitute_previous("a {previous} b", "X"), "a X b");
        assert_eq!(substitute_previous("{previous}{previous}", "X"), "XX");
        // first step: empty previous
        assert_eq!(substitute_previous("do {previous}", ""), "do ");
        // no placeholder: untouched
        assert_eq!(substitute_previous("plain", "X"), "plain");
    }

    #[test]
    fn parse_items_validates_shape() {
        let items = parse_items(
            &json!([{"agent": "a", "task": "t"}, {"agent": "b", "task": "u", "cwd": "sub"}]),
            "tasks",
        )
        .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].cwd.as_deref(), Some("sub"));
        assert!(parse_items(&json!({}), "tasks").is_err());
        // `agent` is optional (DYN-01): a bare `{task}` item is valid and
        // resolves to the built-in general-purpose agent downstream.
        let items = parse_items(&json!([{"task": "t"}]), "tasks").unwrap();
        assert_eq!(items[0].agent, None);
        // `task` is still required.
        assert!(parse_items(&json!([{"agent": "a"}]), "tasks").is_err());
    }

    #[test]
    fn parse_item_rejects_non_string_optional_fields() {
        let err = parse_item(&json!({"task": "t", "agent": 1}), "tasks[0]").unwrap_err();
        assert_eq!(err, "`tasks[0].agent` must be a string");
        let err = parse_item(&json!({"task": "t", "role": 1}), "tasks[0]").unwrap_err();
        assert_eq!(err, "`tasks[0].role` must be a string");
        let err = parse_item(&json!({"task": "t", "model": 1}), "tasks[0]").unwrap_err();
        assert_eq!(err, "`tasks[0].model` must be a string");
        let err = parse_item(&json!({"task": "t", "description": 1}), "tasks[0]").unwrap_err();
        assert_eq!(err, "`tasks[0].description` must be a string");
        let err = parse_item(&json!({"task": "t", "tools": "read"}), "tasks[0]").unwrap_err();
        assert_eq!(err, "`tasks[0].tools` must be an array of strings");
        let err = parse_item(&json!({"task": "t", "tools": [1]}), "tasks[0]").unwrap_err();
        assert_eq!(err, "`tasks[0].tools` must be an array of strings");
        let err = parse_item(&json!({"task": "t", "tools": []}), "tasks[0]").unwrap_err();
        assert_eq!(
            err,
            "`tasks[0].tools` must list at least one tool; omit it to allow all tools"
        );
        // single-mode: no prefix.
        let err = parse_item(&json!({"task": "t", "agent": 1}), "").unwrap_err();
        assert_eq!(err, "`agent` must be a string");
    }

    #[test]
    fn single_mode_call_with_only_task_has_no_agent() {
        let item = parse_item(&json!({"task": "do it"}), "").unwrap();
        assert_eq!(item.agent, None);
        assert_eq!(item.task, "do it");
    }

    #[test]
    fn resolve_agent_config_none_is_general_purpose() {
        let dir = std::env::temp_dir();
        let cfg = resolve_agent_config(None, AgentScope::Project, &dir).unwrap();
        assert_eq!(cfg.name, crate::agent::agents::GENERAL_PURPOSE_NAME);
    }

    #[test]
    fn resolve_agent_config_unknown_name_is_soft_error() {
        let dir = std::env::temp_dir();
        let out =
            resolve_agent_config(Some("__definitely_not_an_agent__"), AgentScope::Project, &dir)
                .unwrap_err();
        assert!(out.is_error);
        assert!(out.content.contains("Unknown agent"));
    }

    #[cfg(unix)]
    #[test]
    fn apply_inline_overrides_role_appends_on_builtin_replaces_on_named() {
        let builtin = AgentConfig::general_purpose();
        let out = apply_inline_overrides(builtin.clone(), true, Some("extra role"), None, None);
        assert!(out.system_prompt.starts_with(&builtin.system_prompt));
        assert!(out.system_prompt.ends_with("extra role"));
        assert!(out.system_prompt.contains("\n\nextra role"));

        let named = agent_fixture();
        let out = apply_inline_overrides(named, false, Some("new role"), None, None);
        assert_eq!(out.system_prompt, "new role");
    }

    #[cfg(unix)]
    #[test]
    fn apply_inline_overrides_tools_and_model_always_replace() {
        let named = agent_fixture();
        let out = apply_inline_overrides(
            named,
            false,
            None,
            Some(vec!["bash".into()]),
            Some("some-model"),
        );
        assert_eq!(out.tools, Some(vec!["bash".to_string()]));
        assert_eq!(out.model.as_deref(), Some("some-model"));
    }

    #[cfg(unix)]
    #[test]
    fn apply_inline_overrides_absent_fields_untouched() {
        let named = agent_fixture();
        let out = apply_inline_overrides(named.clone(), false, None, None, None);
        assert_eq!(out.system_prompt, named.system_prompt);
        assert_eq!(out.tools, named.tools);
        assert_eq!(out.model, named.model);
    }

    #[test]
    fn validate_tools_canonicalizes_and_dedupes() {
        let out = validate_tools(&["read".into(), "GREP".into(), "Bash_tool".into()]).unwrap();
        assert_eq!(out, vec!["read".to_string(), "grep".to_string(), "bash".to_string()]);
    }

    #[test]
    fn validate_tools_rejects_unknown_and_lists_allowed() {
        let err = validate_tools(&["read".into(), "nope".into()]).unwrap_err();
        assert!(err.contains("nope"), "{err}");
        assert!(!err.contains("\"agent\""), "{err}");
        // "agent" tool must not appear in the allowed list.
        let allowed_part = err.split("Allowed tools: ").nth(1).unwrap();
        assert!(!allowed_part.split(", ").any(|n| n == "agent"), "{err}");
    }

    #[test]
    fn validate_tools_denies_agent_and_subagent() {
        assert!(validate_tools(&["agent".into()]).is_err());
        assert!(validate_tools(&["subagent".into()]).is_err());
        assert!(validate_tools(&["AGENT".into()]).is_err());
    }

    #[test]
    fn validate_tools_denies_mangled_agent_names() {
        assert!(validate_tools(&["agent_tool".into()]).is_err());
        assert!(validate_tools(&["AGENT_TOOL".into()]).is_err());
        assert!(validate_tools(&["Agent_Tool".into()]).is_err());
    }

    fn mcp_names() -> Vec<String> {
        vec!["mcp__demo__echo".to_string(), "mcp__demo__other".to_string()]
    }

    #[test]
    fn validate_tools_accepts_an_mcp_name_the_channel_serves() {
        let out = validate_tools_with(
            &["read".into(), "MCP__Demo__Echo".into(), "mcp__demo__echo".into()],
            &mcp_names(),
        )
        .unwrap();
        // Lowercase, deduplicated, in input order, beside the built-ins.
        assert_eq!(out, vec!["read".to_string(), "mcp__demo__echo".to_string()]);
    }

    #[test]
    fn validate_tools_rejects_an_unknown_mcp_name_and_lists_the_available_ones() {
        let err = validate_tools_with(&["mcp__demo__nope".into()], &mcp_names()).unwrap_err();
        assert!(err.contains("mcp__demo__nope"), "{err}");
        assert!(err.contains("mcp__demo__echo") && err.contains("mcp__demo__other"), "{err}");
        // A name that merely looks like another tool's is not accepted by
        // prefix or by `_tool` stripping.
        assert!(validate_tools_with(&["mcp__demo__echo_tool".into()], &mcp_names()).is_err());
    }

    #[test]
    fn validate_tools_says_so_when_no_mcp_tool_exists_at_all() {
        let err = validate_tools_with(&["mcp__demo__echo".into()], &[]).unwrap_err();
        assert!(err.contains("No MCP tools are available"), "{err}");
    }

    #[test]
    fn validate_tools_still_denies_agent_next_to_mcp_names() {
        let err = validate_tools_with(
            &["mcp__demo__echo".into(), "agent".into(), "mcp__demo__nope".into()],
            &mcp_names(),
        )
        .unwrap_err();
        // Both complaints survive, and neither hides the other.
        assert!(err.contains("unknown or denied tool(s): agent"), "{err}");
        assert!(err.contains("unknown MCP tool(s): mcp__demo__nope"), "{err}");
    }

    #[test]
    fn validate_tools_lists_mcp_names_among_the_allowed_for_a_typo() {
        let err = validate_tools_with(&["raed".into()], &mcp_names()).unwrap_err();
        let allowed = err.split("Allowed tools: ").nth(1).unwrap();
        assert!(allowed.contains("mcp__demo__echo"), "{err}");
        assert!(!allowed.split(", ").any(|n| n == "agent"), "{err}");
    }

    #[test]
    fn validate_model_parent_model_always_ok() {
        assert!(validate_legacy_model("some-weird-model", Some("some-weird-model"), Some("anthropic")).is_ok());
    }

    #[test]
    fn validate_model_known_model_same_vendor_ok_other_vendor_errors() {
        assert!(validate_legacy_model("claude-opus-4-7", Some("other"), Some("anthropic")).is_ok());
        let err = validate_legacy_model("claude-opus-4-7", Some("other"), Some("deepseek")).unwrap_err();
        assert!(err.contains("anthropic"), "{err}");
        assert!(err.contains("deepseek"), "{err}");
    }

    #[test]
    fn validate_model_unknown_id_lists_vendor_models() {
        let err = validate_legacy_model("no-such-model-xyz", Some("other"), Some("anthropic")).unwrap_err();
        assert!(err.contains("anthropic"), "{err}");
    }

    #[test]
    fn validate_model_no_or_fallback_vendor_accepts_any_known_model() {
        assert!(validate_legacy_model("claude-opus-4-7", Some("other"), None).is_ok());
        assert!(validate_legacy_model("claude-opus-4-7", Some("other"), Some("fallback")).is_ok());
    }

    #[tokio::test]
    async fn parallel_rejects_over_cap() {
        let dir = std::env::temp_dir().join(format!("nanopi-sa-cap-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = AgentTool::new();
        let ctx = ToolContext { cwd: dir.clone() };
        let tasks: Vec<Value> = (0..MAX_TASKS + 1)
            .map(|_| json!({"agent": "x", "task": "y"}))
            .collect();
        let err = tool
            .execute(json!({"tasks": tasks}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_parallel_aggregates_and_flags_errors() {
        let results = vec![
            ("scout".to_string(), ok_output("found it")),
            (
                "lint".to_string(),
                soft_error("Unknown agent \"lint\".".to_string()),
            ),
        ];
        let out = format_parallel(&results);
        assert!(out.is_error, "any failing task marks the batch errored");
        assert!(out.content.contains("Parallel: 1/2 succeeded"));
        assert!(out.content.contains("### [scout] ok"));
        assert!(out.content.contains("### [lint] error"));
        assert!(out.content.contains("found it"));
        let meta = out.metadata.unwrap();
        assert_eq!(meta["mode"], "parallel");
        assert_eq!(meta["tasks"].as_array().unwrap().len(), 2);

        // all ok -> not an error
        let out = format_parallel(&[("a".into(), ok_output("x"))]);
        assert!(!out.is_error);
    }

    #[test]
    fn format_chain_reports_failed_step_and_success() {
        // Failure at step 2 (index 1).
        let steps = vec![
            ("a".to_string(), ok_output("one")),
            ("b".to_string(), soft_error("boom".to_string())),
        ];
        let out = format_chain(&steps, Some(1));
        assert!(out.is_error);
        assert!(out.content.contains("Chain stopped at step 2 (b): boom"));
        assert!(out.content.contains("### Step 1 [a] ok"));

        // Full success: final content is the last step's output.
        let steps = vec![
            ("a".to_string(), ok_output("one")),
            ("b".to_string(), ok_output("two")),
        ];
        let out = format_chain(&steps, None);
        assert!(!out.is_error);
        assert!(out.content.starts_with("two"));
        let meta = out.metadata.unwrap();
        assert_eq!(meta["steps"][1]["step"], 2);
    }

    #[tokio::test]
    async fn parallel_item_unknown_agent_is_soft_error() {
        let dir = std::env::temp_dir().join(format!("nanopi-sa-par-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = run_parallel(
            &AgentTool::new().launcher(),
            vec![AgentItem {
                agent: Some("__definitely_not_an_agent__".into()),
                task: "x".into(),
                cwd: None,
                role: None,
                tools: None,
                model: None,
                model_reason: None,
                description: None,
                isolation: None,
                name: None,
                scope: Vec::new(),
            }],
            AgentScope::Project,
            &dir,
        )
        .await;
        assert!(out.is_error);
        assert!(out.content.contains("Unknown agent"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn chain_stops_at_unknown_agent() {
        let dir = std::env::temp_dir().join(format!("nanopi-sa-chn-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = run_chain(
            &AgentTool::new().launcher(),
            vec![AgentItem {
                agent: Some("__definitely_not_an_agent__".into()),
                task: "x".into(),
                cwd: None,
                role: None,
                tools: None,
                model: None,
                model_reason: None,
                description: None,
                isolation: None,
                name: None,
                scope: Vec::new(),
            }],
            AgentScope::Project,
            &dir,
        )
        .await;
        assert!(out.is_error);
        assert!(out.content.contains("Chain stopped at step 1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unknown_agent_is_a_soft_error_listing_availability() {
        // A cwd with no project agents; scope=user may still pick up the
        // real user dir, so just assert the shape when the agent is
        // absent by using a name that cannot exist.
        let dir = std::env::temp_dir().join(format!("nanopi-sa-test-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = AgentTool::new();
        let ctx = ToolContext { cwd: dir.clone() };
        let out = tool
            .execute(
                json!({"agent": "__definitely_not_an_agent__", "task": "x", "agent_scope": "project"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("Unknown agent"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Task 1: failure isolation (unix) ──

    #[cfg(unix)]
    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.arg("-c").arg(script);
        c
    }

    #[cfg(unix)]
    fn pid_dead(pid: i32) -> bool {
        // Zombies count as dead (container PID 1 may not reap).
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(s) => s
                .rsplit(')')
                .next()
                .map(|r| r.trim_start().starts_with('Z'))
                .unwrap_or(false),
        }
    }

    #[cfg(unix)]
    fn status_of(out: &ToolOutput) -> String {
        out.metadata.as_ref().unwrap()["status"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failure_nonzero_exit_is_in_band() {
        let out = spawn_and_collect(sh("echo boom >&2; exit 3"), Duration::from_secs(10)).await;
        assert!(out.is_error);
        assert_eq!(status_of(&out), "failed");
        assert!(out.content.contains("exit code 3"), "{}", out.content);
        assert!(out.content.contains("boom"), "{}", out.content);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failure_signal_names_sigkill() {
        let out = spawn_and_collect(sh("kill -9 $$"), Duration::from_secs(10)).await;
        assert!(out.is_error);
        assert_eq!(status_of(&out), "failed");
        assert!(
            out.content.contains("SIGKILL") && out.content.contains("signal 9"),
            "{}",
            out.content
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failure_garbage_stdout_is_unparseable() {
        let out = spawn_and_collect(sh("echo not json"), Duration::from_secs(10)).await;
        assert!(out.is_error);
        assert_eq!(status_of(&out), "failed");
        assert!(
            out.content.contains("unparseable output"),
            "{}",
            out.content
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failure_timeout_kills_group() {
        let dir = std::env::temp_dir().join(format!("nanopi-sa-to-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("pid");
        let script = format!("sleep 30 & echo $! > {}; wait", f.display());
        let out = spawn_and_collect(sh(&script), Duration::from_secs(1)).await;
        assert!(out.is_error);
        assert_eq!(status_of(&out), "failed");
        assert!(out.content.contains("timed out"), "{}", out.content);
        let pid: i32 = std::fs::read_to_string(&f).unwrap().trim().parse().unwrap();
        let mut dead = false;
        for _ in 0..50 {
            if pid_dead(pid) {
                dead = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(dead, "grandchild {pid} survived timeout");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failure_spawn_error_is_in_band() {
        let out = spawn_and_collect(
            Command::new("/definitely/not/a/program-xyz"),
            Duration::from_secs(5),
        )
        .await;
        assert!(out.is_error);
        assert_eq!(status_of(&out), "failed");
        assert!(out.content.contains("failed to spawn"), "{}", out.content);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failure_stderr_tail_is_capped() {
        // ~200 KiB of stderr, then a distinctive last line.
        let script = "i=0; while [ $i -lt 2000 ]; do printf '%0100d\\n' 0 >&2; i=$((i+1)); done; echo LAST-LINE >&2; exit 1";
        let out = spawn_and_collect(sh(script), Duration::from_secs(20)).await;
        let tail = out.metadata.as_ref().unwrap()["stderr_tail"]
            .as_str()
            .unwrap();
        assert!(tail.len() <= STDERR_TAIL, "tail {} bytes", tail.len());
        assert!(tail.ends_with("LAST-LINE"), "keeps the tail");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failure_envelope_statuses_map() {
        let ok = r#"{"session_id":"s","model":"m","finish_reason":"stop","duration_ms":1,"usage":{},"messages":[{"role":"assistant","content":"hi"}],"status":"limit_reached","limit":"max_turns"}"#;
        let out = spawn_and_collect(sh(&format!("echo '{ok}'")), Duration::from_secs(5)).await;
        assert!(!out.is_error);
        assert_eq!(status_of(&out), "limit_reached");
        assert!(out.content.contains("max_turns"));
        let bad = r#"{"session_id":"s","model":"m","finish_reason":"error","duration_ms":1,"usage":{},"messages":[],"status":"failed","error":"provider down"}"#;
        let out = spawn_and_collect(sh(&format!("echo '{bad}'")), Duration::from_secs(5)).await;
        assert!(out.is_error);
        assert_eq!(status_of(&out), "failed");
        assert!(out.content.contains("provider down"));
    }

    /// CR-02 regression: a real JSON-mode child prints its failed
    /// envelope and exits 1; the parent must surface the envelope's
    /// error text rather than a bare "exit code 1".
    #[tokio::test]
    async fn failed_envelope_with_exit_1_surfaces_error() {
        let bad = r#"{"session_id":"s","model":"m","finish_reason":"error","duration_ms":1,"usage":{},"messages":[],"status":"failed","error":"provider down: 503","agent_id":"a1","report_path":"/tmp/x/report.md"}"#;
        let out = spawn_and_collect(sh(&format!("echo '{bad}'; exit 1")), Duration::from_secs(5)).await;
        assert!(out.is_error);
        assert_eq!(status_of(&out), "failed");
        assert!(out.content.contains("provider down: 503"), "{}", out.content);
        let m = out.metadata.as_ref().unwrap();
        assert_eq!(m["agent_id"], "a1");
        assert_eq!(m["report_path"], "/tmp/x/report.md");
        // Non-envelope stdout with exit 1 still maps to the exit code.
        let out = spawn_and_collect(sh("echo garbage; exit 1"), Duration::from_secs(5)).await;
        assert!(out.is_error);
        assert!(out.content.contains("exit code 1"), "{}", out.content);
    }

    /// WR-03: the group sweep runs before the leader is reaped, and still
    /// kills a detached grandchild after a normal exit.
    #[cfg(unix)]
    #[tokio::test]
    async fn normal_exit_sweeps_grandchild_before_reap() {
        let dir = std::env::temp_dir().join(format!("nanopi-sa-sw-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("pid");
        let ok = r#"{"session_id":"s","model":"m","finish_reason":"stop","duration_ms":1,"usage":{},"messages":[{"role":"assistant","content":"hi"}],"status":"completed"}"#;
        let script = format!(
            "sleep 300 </dev/null >/dev/null 2>&1 & echo $! > {}; echo '{ok}'",
            f.display()
        );
        let out = spawn_and_collect(sh(&script), Duration::from_secs(10)).await;
        assert!(!out.is_error, "{}", out.content);
        let pid: i32 = std::fs::read_to_string(&f).unwrap().trim().parse().unwrap();
        let mut dead = false;
        for _ in 0..50 {
            if pid_dead(pid) {
                dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(dead, "grandchild {pid} survived the post-exit sweep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// WR-04: a grandchild that inherited stdout must not turn a
    /// finished child into a timeout; the buffered envelope is used.
    #[cfg(unix)]
    #[tokio::test]
    async fn grandchild_holding_stdout_does_not_cause_timeout() {
        let ok = r#"{"session_id":"s","model":"m","finish_reason":"stop","duration_ms":1,"usage":{},"messages":[{"role":"assistant","content":"hi"}],"status":"completed"}"#;
        let script = format!("echo '{ok}'; sleep 300 &");
        let started = std::time::Instant::now();
        let out = spawn_and_collect(sh(&script), Duration::from_secs(60)).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(status_of(&out), "completed");
        assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_on_cancel_kills_backgrounded_grandchild() {
        let dir = std::env::temp_dir().join(format!("nanopi-sa-kc-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("pid");
        let script = format!("sleep 300 & echo $! > {}; wait", f.display());
        let handle = tokio::spawn(spawn_and_collect(sh(&script), Duration::from_secs(600)));
        let mut pid = None;
        for _ in 0..100 {
            if let Ok(s) = std::fs::read_to_string(&f) {
                if let Ok(p) = s.trim().parse::<i32>() {
                    pid = Some(p);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let pid = pid.expect("pidfile appeared");
        assert!(!pid_dead(pid));
        handle.abort();
        let _ = handle.await;
        let mut dead = false;
        for _ in 0..50 {
            if pid_dead(pid) {
                dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(dead, "grandchild {pid} survived cancel");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Task 2: registry, agent dir, brief, argv/env ──

    fn endpoint_fixture(model: &str) -> ResolvedEndpoint {
        ResolvedEndpoint {
            model: model.into(), base_url: "U".into(), api_kind: Some("openai".into()),
            api_key: "sk-SECRET-123".into(), account_id: "fixture".into(), provider: Some("deepseek".into()),
            inline_think_tags: None, legacy_inline_key: false,
        }
    }

    #[test]
    fn build_child_args_contract() {
        let dir = Path::new("/tmp/agents/run/a1");
        let a = build_child_args(&ChildLimits::default(), dir, &["a".into(), "b".into()], Some(&endpoint_fixture("M")));
        let j = a.join(" ");
        assert!(j.starts_with("-p --output json --brief /tmp/agents/run/a1/brief.md --session-file /tmp/agents/run/a1/transcript.jsonl --max-turns 200 --token-budget 10000000"), "{j}");
        for want in [
            "--model M",
            "--base-url U",
            "--api-kind openai",
            "--provider deepseek",
            "--account fixture",
            "--tools a,b",
            "--distrust",
        ] {
            assert!(j.contains(want), "missing {want}: {j}");
        }
        assert!(!a.iter().any(|x| x == "--no-session"));
        // agent model overrides the inherited one
        let a = build_child_args(&ChildLimits::default(), dir, &[], Some(&endpoint_fixture("X")));
        assert!(a.join(" ").contains("--model X"));
        assert!(!a.iter().any(|x| x == "--tools"));
    }

    /// T-04-06: control tool names are stripped from `--tools` even if
    /// they somehow end up in the `tools` slice (e.g. a bypassed
    /// `validate_tools`), since a child must never obtain them.
    #[test]
    fn build_child_args_strips_control_tools() {
        let dir = Path::new("/tmp/agents/run/a1");
        let a = build_child_args(
            &ChildLimits::default(),
            dir,
            &["read".into(), "send_message".into(), "stop_agent".into(), "list_agents".into()],
            None,
        );
        let j = a.join(" ");
        assert!(j.contains("--tools read"), "{j}");
        for denied in ["send_message", "stop_agent", "list_agents"] {
            assert!(!j.contains(denied), "control tool leaked: {denied} in {j}");
        }
    }

    #[test]
    fn no_key_in_argv() {
        let a = build_child_args(&ChildLimits::default(), Path::new("/d"), &[], Some(&endpoint_fixture("M")));
        assert!(
            !a.iter().any(|x| x.contains("SECRET")),
            "api key must not contain argv: {a:?}"
        );
    }

    #[test]
    fn build_child_env_sets_ids_and_key() {
        let e = build_child_env(Some(&endpoint_fixture("M")), "a7");
        let get = |k: &str| e.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("NANOPI_AGENT_ID").as_deref(), Some("a7"));
        assert_eq!(
            get("NANOPI_PARENT_PID"),
            Some(std::process::id().to_string())
        );
        assert_eq!(get("OPENAI_API_KEY").as_deref(), Some("sk-SECRET-123"));
    }

    #[cfg(unix)]
    const OK_ENV: &str = r#"{"session_id":"s","model":"m","finish_reason":"stop","duration_ms":1,"usage":{},"messages":[{"role":"assistant","content":"DONE"}],"status":"completed"}"#;

    #[cfg(unix)]
    fn agent_fixture() -> AgentConfig {
        AgentConfig {
            name: "scout".into(),
            description: "d".into(),
            tools: Some(vec!["read".into(), "grep".into()]),
            model: None,
            system_prompt: "You are a scout.".into(),
            source: AgentSource::User,
            file_path: PathBuf::from("/nonexistent/scout.md"),
        }
    }

    /// `sh -c script` as the child; argv after the script becomes $0.., so
    /// `$4` is the brief path.
    #[cfg(unix)]
    fn launcher(script: &str, max_live: usize, max_conc: usize) -> Launcher {
        let cfg = crate::config::AgentConfig {
            max_live,
            max_concurrency: max_conc,
            ..crate::config::AgentConfig::default()
        };
        AgentTool::with_parts(
            AgentRegistry::new(&cfg),
            ChildLaunchSpec { parent: Some(endpoint_fixture("M")), ..Default::default() },
            ChildProgram {
                program: "sh".into(),
                leading_args: vec!["-c".into(), script.into()],
            },
        )
        .launcher()
    }

    #[cfg(unix)]
    fn guarded_launcher(script: &str) -> (tempfile::TempDir, Launcher) {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("accounts.toml"), r#"
[accounts.alpha]
base_url = 'http://127.0.0.1:11/v1'
key = 'm4-fake-key-alpha'
max_concurrency = 1
[accounts.beta]
base_url = 'http://127.0.0.1:12/v1'
key = 'm4-fake-key-beta'
"#).unwrap();
        let cfg = toml::from_str(r#"
[orchestrator]
model = 'alpha/gpt-5.4'
[workers]
default = 'alpha/gpt-5.4'
pool = ['alpha/gpt-5.4', 'alpha/gpt-5.4-mini', 'beta/org/fallback', 'beta/org/third', 'beta/claude-opus-4-7']
fallback = ['beta/org/fallback', 'beta/org/third']
"#).unwrap();
        let store = crate::account::AccountStore::load_in(home.path()).unwrap();
        let parent = store.resolve_profile("default", &cfg, |_| None, Default::default()).unwrap();
        let mut l = launcher(script, 8, 4);
        l.spec.configure(home.path(), store, &cfg, parent);
        (home, l)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn profile_preferences_route_only_eligible_workers_and_fail_over() {
        use crate::config::WorkPreference;
        let (home, mut l) = guarded_launcher(&fake_provider("server", ""));
        let store = crate::account::AccountStore::load_in(home.path()).unwrap();
        let parent = l.spec.parent.clone().unwrap();
        let mut cfg: crate::config::Config = toml::from_str(r#"
[orchestrator]
model = 'alpha/gpt-5.4'
triage_model = 'beta/triage-only'
preference = 'fast'
[workers]
pool = ['alpha/gpt-5.4', 'beta/org/fallback', 'alpha/gpt-5.4-mini']
[workers.tiers]
'beta/org/fallback' = 'frontier'
'alpha/gpt-5.4' = 'mid'
"#).unwrap();
        let configure = |l: &mut Launcher, cfg: &crate::config::Config| l.spec.configure(home.path(), store.clone(), cfg, parent.clone());
        configure(&mut l, &cfg);
        let routing = l.spec.routing.as_ref().unwrap();
        assert_eq!(routing.ranked(None)[0].id, "alpha/gpt-5.4");
        let record = |id, ms| crate::provider::latency::record(home.path(), id, None, Duration::from_millis(ms)).unwrap();
        record("beta/triage-only", 1);
        record("beta/org/fallback", 50);
        record("alpha/gpt-5.4", 7);
        record("alpha/gpt-5.4", 13);
        assert_eq!(routing.ranked(None).iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["alpha/gpt-5.4", "beta/org/fallback", "alpha/gpt-5.4-mini"]);
        let prepared = prepare_routed_run(&l, &agent_fixture(), "fixed brief body", home.path(), None, None, None,
            Some("alpha/gpt-5.4-mini"), None, None, None).unwrap();
        let out = run_body(&l.registry, prepared).await.metadata.unwrap();
        assert_eq!(out["model"], "org/fallback");
        assert_eq!(out["status"], "completed");

        cfg.orchestrator.as_mut().unwrap().preference = Some(WorkPreference::HighQuality);
        cfg.workers.as_mut().unwrap().pool.as_mut().unwrap().push("beta/gpt-5.6".parse().unwrap());
        configure(&mut l, &cfg);
        let r = l.spec.routing.as_ref().unwrap();
        assert_eq!(r.ranked(None)[0].id, "beta/gpt-5.6");
        cfg.workers.as_mut().unwrap().pool.as_mut().unwrap().pop();
        let project = crate::config::WorkersSection { pool: Some(vec!["alpha/gpt-5.4-mini".parse().unwrap()]), ..Default::default() };
        assert_eq!(r.ranked(Some(&project))[0].id, "alpha/gpt-5.4-mini");

        cfg.orchestrator.as_mut().unwrap().preference = Some(WorkPreference::Auto);
        configure(&mut l, &cfg);
        let r = l.spec.routing.as_ref().unwrap();
        assert_eq!(l.spec.parent.as_ref().unwrap().model, "gpt-5.4");
        assert_eq!(r.triage_endpoint(&parent, |_| None).unwrap().model, "triage-only");
        let needs = BriefNeeds::new("", "");
        let decide = |model: &str| Some(Ok(crate::router::TriageDecision { model: model.into(), reason: "fit".into() }));
        let (ep, route, _, _) = select_profile_worker(&l, r, &parent, needs, None, decide("beta/org/fallback")).unwrap();
        assert_eq!(ep.model, "org/fallback");
        assert_eq!(route.source.as_deref(), Some("triage"));
        let (ep, _, _, note) = select_profile_worker(&l, r, &parent, needs, Some(&project), decide("beta/org/fallback")).unwrap();
        assert_eq!(ep.model, "gpt-5.4-mini");
        assert!(note.unwrap().contains("not in the active worker pool"));
    }

    #[cfg(unix)]
    fn fake_provider(kind: &str, extra: &str) -> String {
        let failure = json!({"session_id":"s","model":"untrusted","account":"untrusted",
            "finish_reason":"error","duration_ms":1,"usage":{"input_tokens":3},"messages":[],
            "status":"failed","error_kind":kind,"error":"fixture failure"});
        format!(r#"
            case "${{12}}" in
                gpt-5.4)
                    {extra}
                    echo first-transcript > "$6"
                    echo first-report > "$(dirname "$4")/report.md"
                    echo '{failure}'; exit 1 ;;
                org/fallback)
                    test ! -e "$6" || exit 7
                    grep -q 'fixed brief body' "$4" || exit 8
                    echo '{OK_ENV}' ;;
                *) exit 9 ;;
            esac
        "#)
    }

    #[cfg(unix)]
    fn triaged_launcher(reply: &'static str, delay: Duration) -> (tempfile::TempDir, Launcher) {
        let (home, mut l) = guarded_launcher(&format!("echo '{OK_ENV}'"));
        let mut r = (**l.spec.routing.as_ref().unwrap()).clone();
        r.mode = crate::config::RoutingMode::Triage;
        r.triage_timeout = Duration::from_millis(200);
        r.triage_provider = Some(Arc::new(crate::router::tests::Canned(reply, delay)));
        l.spec.routing = Some(Arc::new(r));
        (home, l)
    }

    fn triaged_item(model: Option<&str>) -> AgentItem {
        AgentItem {
            agent: None, task: "rename a variable".into(), cwd: None, role: None, tools: None,
            model: model.map(Into::into), model_reason: model.map(|_| "suggested".into()),
            description: Some("tiny edit".into()), isolation: None, name: None, scope: Vec::new(),
        }
    }

    /// M6: the triage decides; every triage failure falls back to the
    /// orchestrator's suggestion, then the default, and still dispatches.
    #[cfg(unix)]
    #[tokio::test]
    async fn m6_triage_routes_and_every_failure_falls_back_without_blocking() {
        let ok = r#"{"model":"alpha/gpt-5.4-mini","reason":"small edit"}"#;
        for (reply, delay, suggestion, model, source, note) in [
            (ok, Duration::ZERO, Some("beta/org/third"), "gpt-5.4-mini", "triage", None),
            ("I would pick the mini one", Duration::ZERO, Some("beta/org/third"), "org/third", "orchestrator", Some("triage fallback: triage reply has no JSON")),
            (r#"{"model":"beta/outside","reason":"x"}"#, Duration::ZERO, Some("beta/org/third"), "org/third", "orchestrator", Some("triage fallback: model is not in the active worker pool")),
            (r#"{"model":"beta/outside"}"#, Duration::ZERO, None, "gpt-5.4", "default", Some("not in the active worker pool")),
            (ok, Duration::from_secs(60), Some("beta/org/third"), "org/third", "orchestrator", Some("triage fallback: triage timed out")),
        ] {
            let (cwd, l) = triaged_launcher(reply, delay);
            let item = triaged_item(suggestion);
            let started = std::time::Instant::now();
            let out = run_item(&l, &item, &item.task, AgentScope::User, cwd.path()).await;
            // The slow triage would answer after 60s; the 200ms timeout wins.
            assert!(started.elapsed() < Duration::from_secs(30), "triage must not block dispatch: {:?}", started.elapsed());
            assert!(!out.is_error, "{}", out.content);
            let e = &l.registry.snapshot()[0];
            assert_eq!(e.route.model.as_deref(), Some(model), "{reply}");
            assert_eq!(e.route.source.as_deref(), Some(source), "{reply}");
            let brief = std::fs::read_to_string(e.dir.join("brief.md")).unwrap();
            assert!(brief.contains(&format!("route_source: {source}\n")), "{brief}");
            match note {
                None => assert!(brief.contains("route_reason: small edit"), "{brief}"),
                Some(n) => assert!(out.content.contains(n), "{reply}: {}", out.content),
            }
        }
    }

    /// Overrides and fixed routing keep the triage out entirely.
    #[cfg(unix)]
    #[tokio::test]
    async fn m6_triage_skipped_when_an_override_pins_the_model() {
        let (cwd, mut l) = triaged_launcher(r#"{"model":"alpha/gpt-5.4-mini"}"#, Duration::ZERO);
        let mut item = triaged_item(None);
        item.role = Some("verifier".into());
        let mut r = (**l.spec.routing.as_ref().unwrap()).clone();
        r.triage_provider = Some(Arc::new(crate::router::tests::Canned("{}", Duration::from_secs(60))));
        r.policy_overrides_for_test("verifier", "beta/org/third");
        l.spec.routing = Some(Arc::new(r));
        let started = std::time::Instant::now();
        let out = run_item(&l, &item, &item.task, AgentScope::User, cwd.path()).await;
        assert!(!out.is_error && started.elapsed() < Duration::from_secs(30), "{:?} {}", started.elapsed(), out.content);
        assert_eq!(l.registry.snapshot()[0].route.source.as_deref(), Some("override"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn m4_rate_limit_restarts_once_with_same_brief_and_fresh_session() {
        let (cwd, l) = guarded_launcher(&fake_provider("rate_limit", ""));
        let out = run_single(&l, &agent_fixture(), "fixed brief body", cwd.path(), None, None, None).await;
        assert!(!out.is_error && out.content.contains("fallback: provider rate_limit"), "{}", out.content);
        let entries = l.registry.snapshot();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].route.account.as_deref(), Some("beta"));
        let dir = &entries[0].dir;
        let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap();
        assert!(brief.contains("route_source: fallback\n") && brief.contains("route_previous: alpha/gpt-5.4"));
        assert!(dir.join("first-attempt/transcript.jsonl").exists());
        let usage = l.registry.worker_usage(&l.spec.budget);
        assert_eq!(usage.accounts.iter().find(|a| a.account == "alpha").unwrap().total.input, 3);
        assert!(!usage.accounts.iter().any(|a| a.account == "untrusted"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn m4_auth_circuit_applies_to_future_dispatch_and_fallback_runs_only_once() {
        let (cwd, mut l) = guarded_launcher(&fake_provider("auth", ""));
        let out = run_single(&l, &agent_fixture(), "fixed brief body", cwd.path(), None, None, None).await;
        assert!(!out.is_error && l.registry.account_down("alpha"));
        let out = run_single(&l, &agent_fixture(), "fixed brief body", cwd.path(), None, None, None).await;
        assert!(!out.is_error && out.content.contains("fallback: account circuit open"));
        // Every model fails. The third candidate must never execute.
        let failed = r#"{"session_id":"s","model":"m","finish_reason":"error","duration_ms":0,"usage":{},"messages":[],"status":"failed","error_kind":"server"}"#;
        l.program.leading_args[1] = format!(r#"echo "${{12}}" >> attempts; echo '{failed}'; exit 1"#);
        let out = run_single(&l, &agent_fixture(), "fixed brief body", cwd.path(), None, None, None).await;
        assert!(out.is_error);
        assert_eq!(std::fs::read_to_string(cwd.path().join("attempts")).unwrap(), "org/fallback\norg/third\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn disabled_and_unhealthy_workers_are_skipped_before_launch() {
        let (cwd, mut l) = guarded_launcher(&format!("echo \"${{12}}\" >> attempts; echo '{OK_ENV}'"));
        let home = tempfile::tempdir().unwrap();
        l.spec.health_home = Some(home.path().into());
        l.spec.disabled_models = vec!["alpha/*".parse().unwrap()];
        let out = run_single(&l, &agent_fixture(), "fixed brief body", cwd.path(), None, None, None).await;
        assert!(!out.is_error && out.content.contains("fallback: disabled by profile rule alpha/*"), "{}", out.content);
        assert_eq!(out.metadata.unwrap()["account"], "beta");
        l.spec.disabled_models.clear();
        crate::provider::health::observe(home.path(), "alpha", "gpt-5.4", crate::provider::health::now(),
            Some(crate::provider::ErrorKind::RateLimit)).unwrap();
        let out = run_single(&l, &agent_fixture(), "fixed brief body", cwd.path(), None, None, None).await;
        assert!(out.content.contains("model temporarily unavailable: rate limited"), "{}", out.content);
        assert_eq!(out.metadata.unwrap()["account"], "beta");
        assert!(!std::fs::read_to_string(cwd.path().join("attempts")).unwrap().contains("gpt-5.4"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn m4_budget_downgrades_queued_work_then_stops_at_run_cap() {
        let success = OK_ENV.replace(r#""usage":{}"#, r#""usage":{"input_tokens":8,"output_tokens":2,"cache_read_tokens":4}"#);
        let (cwd, mut l) = guarded_launcher(&format!("echo '{success}'"));
        l.spec.budget = toml::from_str(r#"
            max_tokens_per_run = 20
            per_model_tokens = { 'alpha/gpt-5.4' = 10 }
        "#).unwrap();
        let cfg = agent_fixture();
        let first = prepare_run(&l, &cfg, "job", cwd.path(), None, None, None).unwrap();
        let queued = prepare_run(&l, &cfg, "queued job", cwd.path(), None, None, None).unwrap();
        assert!(!run_body(&l.registry, first).await.is_error);
        let out = run_body(&l.registry, queued).await;
        assert!(!out.is_error && out.content.contains("downgraded: budget"), "{}", out.content);
        assert_eq!(out.metadata.unwrap()["account"], "beta");
        let out = run_single(&l, &cfg, "third job", cwd.path(), None, None, None).await;
        assert!(out.is_error && out.content.contains("budget"));
        assert_eq!(l.registry.snapshot().len(), 2);
        let usage = l.registry.worker_usage(&l.spec.budget);
        assert_eq!(usage.run_remaining, Some(0));
        assert!(usage.accounts.iter().any(|a| a.total.cache_read == 4));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn m4_worktree_dirty_blocks_provider_retry() {
        for dirty in [false, true] {
            let script = fake_provider("server", if dirty { "echo preserved > changed.txt" } else { "" });
            let (cwd, l) = guarded_launcher(&script);
            let git = |args: &[&str]| {
                assert!(std::process::Command::new("git").current_dir(cwd.path()).args(args).status().unwrap().success());
            };
            git(&["init", "-q"]);
            git(&["config", "user.name", "nanopi"]);
            git(&["config", "user.email", "test@example.invalid"]);
            git(&["commit", "-q", "--allow-empty", "-m", "init"]);
            let out = run_single(&l, &agent_fixture(), "fixed brief body", cwd.path(), None, None, Some("worktree")).await;
            assert_eq!(out.is_error, dirty, "{}", out.content);
            assert_eq!(cwd.path().join("changed.txt").exists(), dirty);
            assert_eq!(out.content.contains("fallback skipped: worktree changed"), dirty);
        }
    }

    #[test]
    fn m4_capability_checks_and_context_warning() {
        let (_, _, _, ep) = crate::worker_routing::tests::fixture();
        let mut model = WorkerModel { id: "tiny".into(), account: ep.account_id, model: ep.model, tags: crate::models::Tags::EMPTY, context: Some(100) };
        model.tags.vision = Some(false);
        assert!(BriefNeeds::new("![photo](a.png)", "").check(&model).unwrap_err().contains("vision"));
        assert!(BriefNeeds::new("read metadata from a.png", "").check(&model).is_ok());
        model.tags.tools = Some(false);
        assert!(BriefNeeds::new("task", "").check(&model).unwrap_err().contains("tools"));
        assert!(BriefNeeds::new(&"x".repeat(240), "").context_warning(&model).is_none());
        assert!(BriefNeeds::new(&"x".repeat(241), "").context_warning(&model).unwrap().contains("60%"));
    }

    #[cfg(unix)]
    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nanopi-sa-{tag}-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn brief_and_dir_exist_before_spawn() {
        use std::os::unix::fs::PermissionsExt;
        let cwd = tmp("brief");
        // Child fails (exit 7) unless brief.md is already there.
        let script = format!(
            "[ -f \"$4\" ] || exit 7; [ \"$NANOPI_AGENT_ID\" = a1 ] || exit 8; echo '{OK_ENV}'"
        );
        let l = launcher(&script, 8, 4);
        let out = run_single(&l, &agent_fixture(), "find the thing", &cwd, None, None, None).await;
        assert!(!out.is_error, "{}", out.content);
        let dir = cwd
            .join(".nanopi/agents")
            .join(l.registry.run_id())
            .join("a1");
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let brief = dir.join("brief.md");
        assert_eq!(
            std::fs::metadata(&brief).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let b = std::fs::read_to_string(&brief).unwrap();
        for want in [
            "find the thing",
            "You are a scout.",
            "- read",
            "- grep",
            "M",
        ] {
            assert!(b.contains(want), "brief missing {want}: {b}");
        }
        assert_eq!(l.registry.snapshot()[0].state, AgentState::Completed);
        assert!(l.registry.snapshot()[0].pid.is_some());
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_dispatch_returns_immediately() {
        let cwd = tmp("bg");
        // Slow fake child: a synchronous await would take 60s, so the bound
        // below is generous enough to hold on a loaded machine.
        let l = launcher(&format!("sleep 60; echo '{OK_ENV}'"), 8, 4);
        let start = std::time::Instant::now();
        let out = AgentTool::with_parts(
            l.registry.clone(),
            l.spec.clone(),
            l.program.clone(),
        )
        .execute(
            json!({"task": "slow task", "background": true}),
            &ToolContext { cwd: cwd.clone() },
        )
        .await
        .expect("in-band dispatch");
        assert!(start.elapsed() < Duration::from_secs(30), "must not block on the child");
        assert!(!out.is_error, "{}", out.content);
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v["id"].as_str(), Some("a1"));
        assert!(
            matches!(v["state"].as_str(), Some("queued") | Some("running")),
            "{v}"
        );
        assert!(v["archive_path"].as_str().unwrap().contains("a1"));
        l.registry.stop_all();
        l.registry.wait_background().await;
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_default_applies_when_flag_omitted() {
        let cwd = tmp("bg-default");
        let l = launcher(&format!("sleep 60; echo '{OK_ENV}'"), 8, 4);
        l.registry.set_background_default(true);
        let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
        let start = std::time::Instant::now();
        let out = tool
            .execute(json!({"task": "slow task"}), &ToolContext { cwd: cwd.clone() })
            .await
            .expect("in-band dispatch");
        assert!(start.elapsed() < Duration::from_secs(30), "must not block on the child");
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v["id"].as_str(), Some("a1"));
        l.registry.stop_all();
        l.registry.wait_background().await;
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_rejected_outside_single_mode() {
        let cwd = tmp("bg-reject");
        let l = launcher(&format!("echo '{OK_ENV}'"), 8, 4);
        let tool = AgentTool::with_parts(
            l.registry.clone(),
            l.spec.clone(),
            l.program.clone(),
        );
        let err = tool
            .execute(
                json!({"tasks": [{"task": "t1"}], "background": true}),
                &ToolContext { cwd: cwd.clone() },
            )
            .await
            .expect_err("background must be rejected outside single mode");
        let msg = match err {
            ToolError::InvalidArgs(m) => m,
            other => panic!("expected InvalidArgs, got {other:?}"),
        };
        assert!(msg.contains("single mode"), "{msg}");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn max_live_returns_in_band_limit_error() {
        let cwd = tmp("live");
        let l = launcher(&format!("echo '{OK_ENV}'"), 1, 4);
        l.registry.reserve(&cwd.join(".nanopi/agents")).unwrap(); // one live entry
        let out = run_single(&l, &agent_fixture(), "t", &cwd, None, None, None).await;
        assert!(out.is_error);
        assert!(
            out.content.contains("agent limit reached"),
            "{}",
            out.content
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn max_concurrency_one_runs_sequentially() {
        let cwd = tmp("conc");
        let l = launcher(&format!("sleep 0.4; echo '{OK_ENV}'"), 8, 1);
        let a = agent_fixture();
        let t0 = std::time::Instant::now();
        let (x, y) = tokio::join!(run_single(&l, &a, "1", &cwd, None, None, None), run_single(&l, &a, "2", &cwd, None, None, None));
        assert!(!x.is_error && !y.is_error);
        assert!(
            t0.elapsed() >= Duration::from_millis(800),
            "ran concurrently: {:?}",
            t0.elapsed()
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn registry_state_tracks_outcome_and_report_is_used() {
        let cwd = tmp("state");
        let lim = r#"{"session_id":"s","model":"m","finish_reason":"stop","duration_ms":1,"usage":{},"messages":[],"status":"limit_reached","limit":"max_turns"}"#;
        let script = format!(
            "case \"$NANOPI_AGENT_ID\" in a1) exit 3;; a2) echo REPORT-BODY > \"$(dirname \"$4\")/report.md\"; echo '{OK_ENV}';; *) echo '{lim}';; esac"
        );
        let l = launcher(&script, 8, 4);
        let a = agent_fixture();
        let f = run_single(&l, &a, "t", &cwd, None, None, None).await;
        assert!(f.is_error);
        let ok = run_single(&l, &a, "t", &cwd, None, None, None).await;
        assert!(!ok.is_error);
        assert!(ok.content.contains("REPORT-BODY"), "{}", ok.content);
        let rp = ok.metadata.as_ref().unwrap()["report_path"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(rp.ends_with("/a2/report.md"), "{rp}");
        let lr = run_single(&l, &a, "t", &cwd, None, None, None).await;
        assert!(!lr.is_error);
        let st: Vec<AgentState> = l.registry.snapshot().iter().map(|e| e.state).collect();
        assert_eq!(
            st,
            vec![
                AgentState::Failed,
                AgentState::Completed,
                AgentState::LimitReached
            ]
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fallback_report_written_when_child_leaves_none() {
        let cwd = tmp("fallback");
        let script = "exit 3";
        let l = launcher(script, 8, 4);
        let out = run_single(&l, &agent_fixture(), "t", &cwd, None, None, None).await;
        assert!(out.is_error);
        let dir = cwd
            .join(".nanopi/agents")
            .join(l.registry.run_id())
            .join("a1");
        let report = std::fs::read_to_string(dir.join("report.md")).unwrap();
        assert_eq!(
            crate::agent::brief::front_matter_get(&report, "state").as_deref(),
            Some("failed")
        );
        assert!(out.content.contains(&report) || out.content.contains("report.md"));
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fallback_report_not_overwritten_when_child_writes_one() {
        let cwd = tmp("fallback-keep");
        let script = format!(
            "echo MINE > \"$(dirname \"$4\")/report.md\"; echo '{OK_ENV}'"
        );
        let l = launcher(&script, 8, 4);
        let out = run_single(&l, &agent_fixture(), "t", &cwd, None, None, None).await;
        assert!(!out.is_error);
        let dir = cwd
            .join(".nanopi/agents")
            .join(l.registry.run_id())
            .join("a1");
        let report = std::fs::read_to_string(dir.join("report.md")).unwrap();
        assert!(report.contains("MINE"), "{report}");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn brief_front_matter_and_index_after_dispatch() {
        let cwd = tmp("frontmatter");
        let l = launcher(&format!("echo '{OK_ENV}'"), 8, 4);
        let out = run_single(&l, &agent_fixture(), "t", &cwd, None, None, None).await;
        assert!(!out.is_error, "{}", out.content);
        let run_dir = cwd.join(".nanopi/agents").join(l.registry.run_id());
        let brief = std::fs::read_to_string(run_dir.join("a1").join("brief.md")).unwrap();
        assert_eq!(
            crate::agent::brief::front_matter_get(&brief, "state").as_deref(),
            Some("done")
        );
        assert_eq!(
            crate::agent::brief::front_matter_get(&brief, "parent").as_deref(),
            Some(l.registry.run_id())
        );
        let index = std::fs::read_to_string(run_dir.join("index.md")).unwrap();
        assert!(index.contains("a1"));
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dispatch_registers_gitignore_entry() {
        let cwd = tmp("gitignore");
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        let l = launcher(&format!("echo '{OK_ENV}'"), 8, 4);
        let out = run_single(&l, &agent_fixture(), "t", &cwd, None, None, None).await;
        assert!(!out.is_error, "{}", out.content);
        let gi = std::fs::read_to_string(cwd.join(".gitignore")).unwrap_or_default();
        assert!(gi.contains(".nanopi/agents"), "{gi}");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// WR-03: a broader existing ignore line (e.g. `.nanopi/`) already
    /// covers a more specific entry (`.nanopi/worktrees/`) — don't
    /// append a redundant, more-specific line on top of it.
    #[test]
    fn ensure_gitignore_entry_skips_when_prefix_dir_already_ignored() {
        let dir = tmp("gitignore-prefix");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".gitignore"), ".nanopi/\n").unwrap();
        ensure_gitignore_entry(&dir, ".nanopi/worktrees/");
        let gi = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
        assert_eq!(gi, ".nanopi/\n", "should not append a redundant entry: {gi}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Sibling directories must not false-positive on a naive prefix
    /// check (e.g. `.nanopi-old/` must not be treated as covering
    /// `.nanopi/worktrees/`).
    #[test]
    fn ensure_gitignore_entry_does_not_false_positive_on_sibling_prefix() {
        let dir = tmp("gitignore-sibling");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".gitignore"), ".nanopi-old/\n").unwrap();
        ensure_gitignore_entry(&dir, ".nanopi/worktrees/");
        let gi = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
        assert!(gi.contains(".nanopi/worktrees/"), "{gi}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// D-04/D-05: a dispatch whose inline `tools`/`model` fail validation
    /// is rejected in-band before any spawn — no agent dir is reserved.
    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_inline_override_fails_before_spawn() {
        let cwd = tmp("novspawn");
        let l = launcher(&format!("echo '{OK_ENV}'"), 8, 4);
        let item = AgentItem {
            agent: None,
            task: "t".into(),
            cwd: None,
            role: None,
            tools: Some(vec!["nope".into()]),
            model: None,
            model_reason: None,
            description: None,
            isolation: None,
            name: None,
            scope: Vec::new(),
        };
        let out = run_item(&l, &item, &item.task, AgentScope::Project, &cwd).await;
        assert!(out.is_error);
        assert!(out.content.contains("unknown or denied tool"), "{}", out.content);
        let run_dir = cwd.join(".nanopi/agents").join(l.registry.run_id());
        assert!(!run_dir.exists(), "no agent dir should have been reserved");

        let item = AgentItem {
            agent: None,
            task: "t".into(),
            cwd: None,
            role: None,
            tools: None,
            model: Some("no-such-model-xyz".into()),
            model_reason: None,
            description: None,
            isolation: None,
            name: None,
            scope: Vec::new(),
        };
        let out = run_item(&l, &item, &item.task, AgentScope::Project, &cwd).await;
        assert!(out.is_error);
        assert!(out.content.contains("unknown model"), "{}", out.content);
        assert!(!run_dir.exists(), "no agent dir should have been reserved");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    // ── Plan 04-05: worktree isolation wiring ──

    #[cfg(unix)]
    fn tmp_repo(tag: &str) -> PathBuf {
        let d = tmp(tag);
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&d)
                .args(args)
                .output()
                .expect("spawn git");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-q"]);
        run(&["config", "user.name", "nanopi-test"]);
        run(&["config", "user.email", "nanopi-test@example.com"]);
        std::fs::write(d.join("README.md"), "init\n").unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "init"]);
        d
    }

    /// ISO-02/D-11: with direct access to `prepare_run`/`run_body` we can
    /// dirty the main tree *after* the worktree's base is captured but
    /// *before* `finish()`'s merge attempt — reproducing a real
    /// concurrent-edit conflict deterministically (the window isn't
    /// reachable from a black-box integration test). The merge is
    /// aborted, the worktree and branch are kept (nothing lost), and the
    /// report/brief carry CONFLICT text rather than a blocking gate.
    #[tokio::test]
    async fn worktree_merge_conflict_aborts_and_keeps_branch() {
        let repo = tmp_repo("wtconflict");
        let script = "echo 'worktree change' > README.md; echo '{OK_ENV}'".replace("{OK_ENV}", OK_ENV);
        let l = launcher(&script, 8, 4);

        let prepared = prepare_run(&l, &agent_fixture(), "t", &repo, None, None, Some("worktree"))
            .expect("prepare_run should create the worktree");
        let wt = prepared.worktree.clone().expect("worktree created");

        // Diverge the main tree on the same file *after* the worktree's
        // base was captured, so the subsequent merge genuinely conflicts.
        std::fs::write(repo.join("README.md"), "main change\n").unwrap();
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .expect("spawn git")
        };
        assert!(run(&["add", "-A"]).status.success());
        assert!(run(&["commit", "-q", "-m", "main edit"]).status.success());

        let out = run_body(&l.registry, prepared).await;
        assert!(!out.is_error, "{}", out.content);

        let dir = repo
            .join(".nanopi/agents")
            .join(l.registry.run_id())
            .join("a1");
        let report = std::fs::read_to_string(dir.join("report.md")).unwrap();
        assert!(report.contains("CONFLICT"), "{report}");
        let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap();
        assert_eq!(
            crate::agent::brief::front_matter_get(&brief, "worktree_outcome").as_deref(),
            Some("conflict")
        );
        assert!(wt.path.exists(), "conflicted worktree should be kept");
        let branch_list = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .arg("branch")
            .arg("--list")
            .arg(&wt.branch)
            .output()
            .unwrap();
        assert!(!String::from_utf8_lossy(&branch_list.stdout).trim().is_empty(), "branch should be kept");

        let _ = std::fs::remove_dir_all(&repo);
    }

    fn scoped(name: &str, scope: &[&str]) -> AgentItem {
        let mut it = parse_item(&json!({"task": "t", "name": name}), "tasks[0]").unwrap();
        it.scope = scope.iter().map(|s| s.to_string()).collect();
        it
    }

    #[test]
    fn m5_scope_parses_and_rejects_bad_shapes() {
        let it = parse_item(&json!({"task": "t", "scope": ["src/a/**", "README.md"]}), "tasks[0]").unwrap();
        assert_eq!(it.scope, vec!["src/a/**", "README.md"]);
        assert!(parse_item(&json!({"task": "t", "scope": "src/**"}), "tasks[0]").unwrap_err().contains("tasks[0].scope"));
        assert!(parse_item(&json!({"task": "t", "scope": [""]}), "tasks[0]").is_err());
        assert!(parse_item(&json!({"task": "t", "scope": [1]}), "tasks[0]").is_err());
        let props = &AgentTool::default().spec().parameters["properties"]["tasks"]["items"]["properties"];
        assert_eq!(props["scope"]["type"], "array");
        assert_eq!(props["isolation"]["enum"], json!(["worktree"]));
        assert!(with_scope_note("do it", &["src/a/**".into()]).contains("Write scope: `src/a/**`"));
        assert_eq!(with_scope_note("do it", &[]), "do it");
    }

    #[test]
    fn m5_scope_overlap_is_a_pairwise_soft_warning() {
        assert!(scopes_overlap("src/a/**", "src/a/x.rs"));
        assert!(scopes_overlap("src/**", "src/b/**"));
        assert!(scopes_overlap("src/a", "src/a/x.rs"));
        assert!(scopes_overlap("./src/foo*", "src/foobar.rs"));
        assert!(scopes_overlap("**/*.rs", "src/x.rs"));
        assert!(!scopes_overlap("src/a/**", "src/b/**"));
        assert!(!scopes_overlap("src/a.rs", "src/ab.rs"));
        assert!(!scopes_overlap("src/a/**", "docs/**"));
        let items = vec![scoped("Ada", &["src/net/**"]), scoped("Bo", &["src/ui/**"]), scoped("Cy", &["src/net/http.rs"]), scoped("Di", &[])];
        let w = scope_overlap_warnings(&items);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("Ada") && w[0].contains("Cy") && w[0].contains("chain"), "{}", w[0]);
    }

    #[test]
    fn m5_auto_worktree_isolates_parallel_writers_in_a_repo_only() {
        let repo = tmp_repo("m5auto");
        let on = MergePolicy { auto_worktree: true, ..Default::default() };
        let mut items = vec![scoped("A", &[]), scoped("B", &[]), scoped("R", &[])];
        items[2].tools = Some(vec!["read".into(), "grep".into()]);
        // Off: untouched.
        assert!(apply_auto_worktree(&MergePolicy::default(), &mut items, &repo).is_none());
        assert!(items.iter().all(|i| i.isolation.is_none()));
        let note = apply_auto_worktree(&on, &mut items, &repo).expect("note");
        assert!(note.contains("2 parallel write task"), "{note}");
        assert_eq!(items.iter().map(|i| i.isolation.is_some()).collect::<Vec<_>>(), [true, true, false]);
        // One writer only: nothing to isolate from.
        let mut single = vec![scoped("A", &[]), items[2].clone()];
        assert!(apply_auto_worktree(&on, &mut single, &repo).is_none());
        // Not a git repo: left alone.
        let plain = tmp("m5auto-plain");
        let mut two = vec![scoped("A", &[]), scoped("B", &[])];
        assert!(apply_auto_worktree(&on, &mut two, &plain).is_none());
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&plain);
    }

    /// M5 end to end through the tool: two parallel worktree writers both
    /// merge (serialized), the integration verify runs on the main tree.
    /// A failing per-worktree verify keeps the branch and tells the
    /// orchestrator `verify_failed`.
    #[cfg(unix)]
    #[tokio::test]
    async fn m5_parallel_worktrees_merge_then_verify_on_main_tree() {
        let repo = tmp_repo("m5par");
        // The child writes a file named after its agent id.
        let script = "echo x > \"file-$NANOPI_AGENT_ID.txt\"; echo '{OK_ENV}'".replace("{OK_ENV}", OK_ENV);
        let mut l = launcher(&script, 8, 4);
        l.spec.merge = MergePolicy {
            verify: Some("ls file-*.txt > /dev/null && touch .verified-$(ls file-*.txt | wc -l | tr -d ' ')".into()),
            auto_worktree: true,
            ..Default::default()
        };
        let items = vec![scoped("A", &["file-a1.txt"]), scoped("B", &["file-a2.txt"])];
        let out = run_parallel(&l, items, AgentScope::User, &repo).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("auto_worktree: isolated 2"), "{}", out.content);
        assert!(out.content.contains("integration verify on main tree after 2 merge(s): passed"), "{}", out.content);
        assert!(repo.join("file-a1.txt").exists() && repo.join("file-a2.txt").exists());
        // Verify in each worktree saw 1 file; on the main tree, 2.
        assert!(repo.join(".verified-2").exists());

        // Now a verify that always fails: nothing lands.
        l.spec.merge.verify = Some("echo nope >&2; exit 1".into());
        let item = scoped("C", &[]);
        let task = item.task.clone();
        let mut item = item;
        item.isolation = Some("worktree".into());
        let out = run_item(&l, &item, &task, AgentScope::User, &repo).await;
        assert!(out.content.contains("verify_failed"), "{}", out.content);
        assert_eq!(out.metadata.as_ref().unwrap()["worktree_outcome"], "verify_failed");
        assert!(!repo.join("file-a3.txt").exists());
        let dir = repo.join(".nanopi/agents").join(l.registry.run_id()).join("a3");
        assert!(std::fs::read_to_string(dir.join("report.md")).unwrap().contains("VERIFY FAILED"));

        // `/agents merge` with a passing verify lands the kept branch.
        l.spec.merge.verify = None;
        let (_, wt) = check_mergeable(&l.registry, "a3").unwrap();
        let line = {
            let out = crate::worktree::retry(&wt, "a3", &l.spec.merge.options());
            record_worktree_outcome(&dir, &wt, &out);
            wt.report_line(&out)
        };
        assert!(line.contains("merged"), "{line}");
        assert!(repo.join("file-a3.txt").exists());
        assert!(check_mergeable(&l.registry, "a3").unwrap_err().contains("merged"));
        assert!(check_mergeable(&l.registry, "a1").unwrap_err().contains("merged"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// M5: a dirty main tree no longer counts as a conflict: the run is
    /// recorded `pending` (no waiter when the window is zero).
    #[cfg(unix)]
    #[tokio::test]
    async fn m5_dirty_main_tree_records_pending() {
        let repo = tmp_repo("m5pend");
        let script = "echo 'worktree change' > other.txt; echo '{OK_ENV}'".replace("{OK_ENV}", OK_ENV);
        let l = launcher(&script, 8, 4);
        let prepared = prepare_run(&l, &agent_fixture(), "t", &repo, None, None, Some("worktree")).unwrap();
        std::fs::write(repo.join("README.md"), "user is editing\n").unwrap();
        let out = run_body(&l.registry, prepared).await;
        assert_eq!(out.metadata.as_ref().unwrap()["worktree_outcome"], "pending");
        let dir = repo.join(".nanopi/agents").join(l.registry.run_id()).join("a1");
        assert!(std::fs::read_to_string(dir.join("report.md")).unwrap().contains("PENDING"));
        assert_eq!(std::fs::read_to_string(repo.join("README.md")).unwrap(), "user is editing\n");
        assert!(!repo.join("other.txt").exists());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn m5_resolve_brief_stays_in_the_worktree() {
        let wt = crate::worktree::from_front_matter("/r/.nanopi/worktrees/x-a4", "nanopi/x/a4").unwrap();
        let b = resolve_brief(&wt, "main", "CONFLICT (content): README.md", Some("cargo test -q"));
        assert!(b.contains("git merge main") && b.contains("/r/.nanopi/worktrees/x-a4"));
        assert!(b.contains("never edit") && b.contains("cargo test -q") && b.contains("README.md"));
    }

    /// ISO-02: an agent stopped mid-run (the dispatch future dropped,
    /// `StateGuard`'s Drop path) still finishes its worktree — partial
    /// work is committed and kept/merged, never silently discarded.
    #[tokio::test]
    async fn stopped_agent_still_finishes_worktree() {
        let repo = tmp_repo("wtstop");
        let script = "echo feature > feature.txt; sleep 300";
        let l = launcher(script, 8, 4);
        let prepared = prepare_run(&l, &agent_fixture(), "t", &repo, None, None, Some("worktree"))
            .expect("prepare_run should create the worktree");
        let wt = prepared.worktree.clone().expect("worktree created");
        let reg = l.registry.clone();

        let handle = tokio::spawn(async move { run_body(&reg, prepared).await });
        // Give the shell time to write feature.txt before cancelling.
        for _ in 0..50 {
            if wt.path.join("feature.txt").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        handle.abort();
        let _ = handle.await;

        // StateGuard::drop hands the blocking worktree finish off to
        // `spawn_blocking` (WR-01) rather than running it synchronously,
        // so give it a moment to complete on the blocking pool, then
        // assert the outcome landed.
        let dir = repo
            .join(".nanopi/agents")
            .join(l.registry.run_id())
            .join("a1");
        for _ in 0..50 {
            if dir.join("report.md").exists()
                && std::fs::read_to_string(dir.join("report.md"))
                    .map(|t| t.contains("worktree:"))
                    .unwrap_or(false)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let report = std::fs::read_to_string(dir.join("report.md")).unwrap();
        assert!(report.contains("worktree:"), "{report}");
        // Either removed (if the write hadn't landed yet) or merged —
        // never left dangling without being recorded.
        assert!(!wt.path.exists() || report.contains("merged") || report.contains("CONFLICT"));

        let _ = std::fs::remove_dir_all(&repo);
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn child_env_removals_are_the_referenced_names_less_what_a_child_needs() {
        let sets = vec![("NANOPI_AGENT_ID".to_string(), "a1".to_string())];
        assert_eq!(
            child_env_removals(&names(&["GATEWAY_TOKEN", "OTHER_SECRET"]), &sets),
            names(&["GATEWAY_TOKEN", "OTHER_SECRET"])
        );
        // Kept even when referenced: what the child cannot run without,
        // the provider key, and everything NANOPI_*.
        assert!(child_env_removals(
            &names(&["PATH", "HOME", "TMPDIR", "OPENAI_API_KEY", "NANOPI_HOME", "NANOPI_RUN_ID"]),
            &sets
        )
        .is_empty());
        // Something `build_child_env` sets itself is not removed first.
        let sets = vec![("SHARED".to_string(), "v".to_string())];
        assert!(child_env_removals(&names(&["SHARED"]), &sets).is_empty());
        assert!(child_env_removals(&[], &sets).is_empty());
    }

    /// The child's environment as the parent's spawn leaves it: every
    /// variable the loaded `mcp.json` references is gone, the rest is
    /// inherited, for both the first spawn and a `send_message`
    /// continuation. The child is a fake `sh` that dumps `env`.
    #[cfg(unix)]
    mod child_env_hygiene {
        use super::*;

        /// Appends a marker and its whole environment on every run.
        const DUMP: &str = r#"d="$(dirname "$4")"; { echo "--run--"; env; } >> "$d/env.log"; echo '{"session_id":"s","model":"m","finish_reason":"stop","duration_ms":1,"usage":{},"messages":[{"role":"assistant","content":"DONE"}],"status":"completed"}'"#;

        /// One entry per run: the variable names and values it saw.
        fn runs(cwd: &Path, l: &Launcher) -> Vec<std::collections::BTreeMap<String, String>> {
            let log = cwd
                .join(".nanopi/agents")
                .join(l.registry.run_id())
                .join("a1/env.log");
            std::fs::read_to_string(log)
                .unwrap()
                .split("--run--\n")
                .skip(1)
                .map(|run| {
                    run.lines()
                        .filter_map(|l| l.split_once('='))
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect()
                })
                .collect()
        }

        #[tokio::test]
        async fn a_variable_mcp_json_references_is_not_inherited_by_a_child() {
            // Names unique to this test: the process environment is
            // shared with every other test, and the recorded set is
            // process-wide and only grows.
            const IN_HEADER: &str = "GATEWAY_TOKEN_TEST_hdr_5e1c";
            const IN_URL: &str = "GATEWAY_HOST_TEST_url_5e1c";
            const IN_SKIPPED: &str = "GATEWAY_TOKEN_TEST_skipped_5e1c";
            const UNREFERENCED: &str = "NOT_IN_MCP_JSON_TEST_5e1c";
            const SECRET: &str = "SECRET-5e1c-value";
            std::env::set_var(IN_HEADER, SECRET);
            std::env::set_var(IN_URL, "127.0.0.1");
            std::env::set_var(IN_SKIPPED, SECRET);
            std::env::set_var(UNREFERENCED, "plain");

            let cwd = tmp("env-hygiene");
            let mcp_json = cwd.join("mcp.json");
            std::fs::write(
                &mcp_json,
                format!(
                    r#"{{"mcpServers": {{
                        "gw": {{"url": "http://${{{IN_URL}}}:9/mcp",
                                "headers": {{"Authorization": "Bearer ${{{IN_HEADER}}}"}}}},
                        "bad": {{"command": "x", "url": "http://127.0.0.1:9/",
                                 "headers": {{"X": "${{{IN_SKIPPED}}}"}}}}
                    }}}}"#
                ),
            )
            .unwrap();
            let loaded = crate::mcp::config::load(&mcp_json);
            assert_eq!(loaded.servers.len(), 1, "{:?}", loaded.diagnostics);
            assert_eq!(loaded.skipped.len(), 1, "a skipped server still counts");

            let l = launcher(DUMP, 8, 4);
            let out = run_single(&l, &agent_fixture(), "t", &cwd, None, None, None).await;
            assert!(!out.is_error, "{}", out.content);

            l.registry.reactivate("a1").unwrap();
            let again = prepare_continue(
                &l,
                "a1",
                &cwd.join(".nanopi/agents").join(l.registry.run_id()).join("a1"),
                &cwd,
            ).unwrap();
            let out = run_body(&l.registry, again).await;
            assert!(!out.is_error, "{}", out.content);

            let seen = runs(&cwd, &l);
            assert_eq!(seen.len(), 2, "the dispatch and the send_message continuation");
            for (which, env) in ["dispatch", "continuation"].iter().zip(&seen) {
                for gone in [IN_HEADER, IN_URL, IN_SKIPPED] {
                    assert!(!env.contains_key(gone), "{which}: {gone} leaked into the child");
                }
                assert!(
                    !env.values().any(|v| v == SECRET),
                    "{which}: the secret's value is in the child's environment"
                );
                // Not a cleared environment.
                assert!(env.contains_key("PATH"), "{which}: PATH");
                if std::env::var_os("HOME").is_some() {
                    assert!(env.contains_key("HOME"), "{which}: HOME");
                }
                assert_eq!(env.get(UNREFERENCED).map(String::as_str), Some("plain"), "{which}");
                assert_eq!(env.get("NANOPI_AGENT_ID").map(String::as_str), Some("a1"), "{which}");
            }
            let _ = std::fs::remove_dir_all(&cwd);
        }
    }

    /// A continued agent must keep the `--tools` restriction it was
    /// dispatched with. `send_message` re-spawns the child, and a respawn
    /// that forgets the list silently widens the agent to the default set.
    #[cfg(unix)]
    mod continuation_tools {
        use super::*;

        /// Records its argv and exits at once.
        fn logging_script() -> String {
            format!("d=\"$(dirname \"$4\")\"; echo \"$*\" >> \"$d/argv.log\"; echo '{OK_ENV}'")
        }

        fn dir(l: &Launcher, cwd: &Path, id: &str) -> PathBuf {
            cwd.join(".nanopi/agents").join(l.registry.run_id()).join(id)
        }

        fn with_tools(tools: Option<Vec<&str>>) -> AgentConfig {
            AgentConfig {
                tools: tools.map(|t| t.into_iter().map(String::from).collect()),
                ..agent_fixture()
            }
        }

        fn argv_of(prepared: &PreparedRun) -> Vec<String> {
            prepared
                .command
                .as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        }

        /// The value after `--tools`, if the flag is there at all.
        fn tools_flag(argv: &[String]) -> Option<String> {
            argv.iter().position(|a| a == "--tools").map(|i| argv[i + 1].clone())
        }

        /// What `send_message` does to a finished agent, minus the
        /// process-wide launcher it cannot be given.
        fn continue_it(l: &Launcher, cwd: &Path, id: &str) -> PreparedRun {
            l.registry.reactivate(id).ok();
            prepare_continue(l, id, &dir(l, cwd, id), cwd).unwrap()
        }

        /// Another process of the same run: same agent dirs on disk,
        /// nothing in memory.
        fn later_process(l: &Launcher) -> Launcher {
            Launcher {
                registry: AgentRegistry::with_run_id(
                    &crate::config::AgentConfig::default(),
                    l.registry.run_id().to_string(),
                ),
                spec: l.spec.clone(),
                program: l.program.clone(),
            }
        }

        #[tokio::test]
        async fn a_continuation_keeps_the_restriction_the_agent_was_dispatched_with() {
            let cwd = tmp("cont-restricted");
            let l = launcher(&logging_script(), 8, 4);
            let agent = with_tools(Some(vec!["read", "grep"]));
            let out = run_single(&l, &agent, "t", &cwd, None, None, None).await;
            assert!(!out.is_error, "{}", out.content);

            let again = continue_it(&l, &cwd, "a1");
            assert_eq!(tools_flag(&argv_of(&again)).as_deref(), Some("read,grep"));
            let out = run_body(&l.registry, again).await;
            assert!(!out.is_error, "{}", out.content);

            let argv = std::fs::read_to_string(dir(&l, &cwd, "a1").join("argv.log")).unwrap();
            let runs: Vec<&str> = argv.lines().collect();
            assert_eq!(runs.len(), 2, "{argv}");
            for r in &runs {
                assert!(r.contains("--tools read,grep"), "every run keeps the restriction: {r}");
            }
            let _ = std::fs::remove_dir_all(&cwd);
        }

        /// The same, for a process that was not the one that dispatched:
        /// nothing in memory, so the restriction has to come off disk.
        #[tokio::test]
        async fn an_agent_adopted_from_an_earlier_process_keeps_its_restriction() {
            let cwd = tmp("cont-adopted");
            let first = launcher(&logging_script(), 8, 4);
            let agent = with_tools(Some(vec!["read", "grep"]));
            run_single(&first, &agent, "t", &cwd, None, None, None).await;

            let second = later_process(&first);
            assert_eq!(second.registry.recorded_agent_tools("a1"), None);
            let again = continue_it(&second, &cwd, "a1");
            assert_eq!(tools_flag(&argv_of(&again)).as_deref(), Some("read,grep"));
            assert!(!again.tools_unrecovered());
            let _ = std::fs::remove_dir_all(&cwd);
        }

        /// No restriction in, no restriction out — in this process and the
        /// next, and without anything being reported as lost.
        #[tokio::test]
        async fn an_unrestricted_agent_continues_unrestricted() {
            let cwd = tmp("cont-open");
            let first = launcher(&logging_script(), 8, 4);
            run_single(&first, &with_tools(None), "t", &cwd, None, None, None).await;

            let same = continue_it(&first, &cwd, "a1");
            assert_eq!(tools_flag(&argv_of(&same)), None);
            let later = continue_it(&later_process(&first), &cwd, "a1");
            assert_eq!(tools_flag(&argv_of(&later)), None);
            assert!(!later.tools_unrecovered(), "an `(all)` record is a record");
            let _ = std::fs::remove_dir_all(&cwd);
        }

        /// A record written before `tools.json` existed: only `brief.md`,
        /// whose `tools:` line is the one thing to go on.
        #[tokio::test]
        async fn an_old_record_without_tools_json_falls_back_to_the_brief() {
            let cwd = tmp("cont-old");
            let first = launcher(&logging_script(), 8, 4);
            run_single(&first, &with_tools(Some(vec!["read", "grep"])), "t", &cwd, None, None, None).await;
            let d = dir(&first, &cwd, "a1");
            std::fs::remove_file(d.join(TOOLS_RECORD)).unwrap();

            let again = continue_it(&later_process(&first), &cwd, "a1");
            assert_eq!(tools_flag(&argv_of(&again)).as_deref(), Some("read,grep"));
            assert!(!again.tools_unrecovered());

            // `(all)` was how an unrestricted agent was recorded.
            let brief = std::fs::read_to_string(d.join("brief.md")).unwrap();
            std::fs::write(d.join("brief.md"), brief.replace("tools: read, grep", "tools: (all)")).unwrap();
            let open = continue_it(&later_process(&first), &cwd, "a1");
            assert_eq!(tools_flag(&argv_of(&open)), None);
            assert!(!open.tools_unrecovered());
            let _ = std::fs::remove_dir_all(&cwd);
        }

        /// `fm_value` cuts the brief's line at 120 characters; the name it
        /// cut in half must not become a tool.
        #[test]
        fn a_truncated_brief_line_loses_its_half_written_last_name() {
            let cwd = tmp("cont-cut");
            let d = cwd.join("a1");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("brief.md"), "---\nid: a1\ntools: read, grep, fi…\n---\n\nt\n").unwrap();
            assert_eq!(recover_tools(&d), Some(vec!["read".to_string(), "grep".to_string()]));
            std::fs::write(d.join("brief.md"), "---\nid: a1\ntools: rea…\n---\n\nt\n").unwrap();
            assert_eq!(recover_tools(&d), None, "nothing whole is left to go on");
            let _ = std::fs::remove_dir_all(&cwd);
        }

        /// Nothing at all survives: the default set is all that is left,
        /// and the caller is told so rather than the agent quietly
        /// widening.
        #[tokio::test]
        async fn with_no_record_anywhere_the_default_is_used_and_flagged() {
            let cwd = tmp("cont-none");
            let first = launcher(&logging_script(), 8, 4);
            run_single(&first, &with_tools(Some(vec!["read"])), "t", &cwd, None, None, None).await;
            let d = dir(&first, &cwd, "a1");
            std::fs::remove_file(d.join(TOOLS_RECORD)).unwrap();
            std::fs::write(d.join("brief.md"), "---\nid: a1\nstate: done\n---\n\nt\n").unwrap();

            let again = continue_it(&later_process(&first), &cwd, "a1");
            assert_eq!(tools_flag(&argv_of(&again)), None);
            assert!(again.tools_unrecovered());
            let _ = std::fs::remove_dir_all(&cwd);
        }

        /// An adopted agent with MCP tools keeps its `--tools` as it was —
        /// so it is no wider than before — and is granted nothing: the
        /// grant is the parent's memory, which a later process does not
        /// have. (The M10 behaviour, unchanged.)
        #[tokio::test]
        async fn an_adopted_agent_keeps_its_mcp_names_but_is_not_granted_them() {
            let cwd = tmp("cont-mcp");
            let first = launcher(&logging_script(), 8, 4);
            let agent = with_tools(Some(vec!["read", "mcp__fake__echo"]));
            run_single(&first, &agent, "t", &cwd, None, None, None).await;

            let again = continue_it(&later_process(&first), &cwd, "a1");
            assert_eq!(tools_flag(&argv_of(&again)).as_deref(), Some("read,mcp__fake__echo"));
            assert!(again.mcp.tools.is_empty(), "{:?}", again.mcp.tools);
            let _ = std::fs::remove_dir_all(&cwd);
        }

        /// Within the dispatching process the parent's memory wins, so an
        /// agent that rewrites its own record gains nothing.
        #[tokio::test]
        async fn what_an_agent_writes_into_its_records_does_not_widen_its_own_process_continuation() {
            let cwd = tmp("cont-forged");
            let l = launcher(&logging_script(), 8, 4);
            run_single(&l, &with_tools(Some(vec!["read"])), "t", &cwd, None, None, None).await;
            let d = dir(&l, &cwd, "a1");
            std::fs::write(d.join(TOOLS_RECORD), r#"{"tools":["bash"]}"#).unwrap();
            let brief = std::fs::read_to_string(d.join("brief.md")).unwrap();
            std::fs::write(d.join("brief.md"), brief.replace("tools: read", "tools: (all)")).unwrap();

            let again = continue_it(&l, &cwd, "a1");
            assert_eq!(tools_flag(&argv_of(&again)).as_deref(), Some("read"));
            let _ = std::fs::remove_dir_all(&cwd);
        }

        /// A record in a format this code does not understand is no record.
        #[test]
        fn a_malformed_tools_json_falls_through_to_the_brief() {
            let cwd = tmp("cont-bad");
            let d = cwd.join("a1");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(TOOLS_RECORD), r#"{"tools": [1, 2]}"#).unwrap();
            std::fs::write(d.join("brief.md"), "---\nid: a1\ntools: grep\n---\n\nt\n").unwrap();
            assert_eq!(recover_tools(&d), Some(vec!["grep".to_string()]));
            let _ = std::fs::remove_dir_all(&cwd);
        }
    }

    /// The parent's side of MCP for agents: a real channel in front of a
    /// real (fake) server, and children that are `sh` scripts.
    #[cfg(unix)]
    mod mcp_grants {
        use super::*;
        use crate::mcp::ipc::{IpcClient, IpcError, IpcServer};
        use crate::mcp::manager::{testing::fake_server, ManagerOptions, McpManager};
        use std::time::Instant;

        const TOOL: &str = "mcp__fake__echo";

        /// Records its argv, announces itself, then waits for a release
        /// file in its own agent dir — long enough for the test to look.
        fn waiting_script() -> String {
            format!(
                "d=\"$(dirname \"$4\")\"; echo \"$*\" >> \"$d/argv.log\"; touch \"$d/started\"; \
                 while [ ! -f \"$d/release\" ]; do sleep 0.01; done; echo '{OK_ENV}'"
            )
        }

        struct World {
            manager: McpManager,
            server: Arc<IpcServer>,
            cwd: PathBuf,
            l: Launcher,
        }

        impl World {
            async fn new(tag: &str) -> Self {
                let cwd = tmp(tag);
                let cfg = fake_server("fake", "", &["echo"]);
                let manager = McpManager::connect(vec![cfg], ManagerOptions::default()).await;
                assert_eq!(manager.tool_count(), 1, "{:?}", manager.status());
                let server = IpcServer::start_in(&cwd, &manager).expect("channel");
                let l = launcher(&waiting_script(), 8, 4);
                Self { manager, server, cwd, l }
            }

            fn agent(&self) -> AgentConfig {
                AgentConfig {
                    tools: Some(vec!["read".into(), TOOL.into()]),
                    ..agent_fixture()
                }
            }

            fn dir(&self, id: &str) -> PathBuf {
                self.cwd.join(".nanopi/agents").join(self.l.registry.run_id()).join(id)
            }

            /// Run `prepared` to completion on its own task, with this
            /// world's channel in front of it.
            fn run(&self, mut prepared: PreparedRun) -> tokio::task::JoinHandle<ToolOutput> {
                prepared.mcp.server = Some(Arc::clone(&self.server));
                let reg = Arc::clone(&self.l.registry);
                tokio::spawn(async move { run_body(&reg, prepared).await })
            }

            async fn finish(self) {
                self.server.shutdown();
                self.manager.shutdown().await;
                let _ = std::fs::remove_dir_all(&self.cwd);
            }
        }

        /// Wait on the fact, not a clock; the deadline only fires when
        /// something is genuinely broken.
        async fn until(what: &str, mut cond: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !cond() {
                assert!(Instant::now() < deadline, "never saw: {what}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        fn granted(w: &World, id: &str) -> Option<Vec<String>> {
            w.server.granted_tools(id)
        }

        /// One run, start to finish: granted before the child exists,
        /// bound to the child's pid, revoked when it ends.
        async fn one_run(w: &World, id: &str, prepared: PreparedRun) -> ToolOutput {
            let dir = w.dir(id);
            let _ = std::fs::remove_file(dir.join("started"));
            let _ = std::fs::remove_file(dir.join("release"));
            let run = w.run(prepared);

            until("the child to start", || dir.join("started").exists()).await;
            // The child is up, so the grant must already be there: it was
            // made before the spawn, not after.
            assert_eq!(granted(w, id), Some(vec![TOOL.to_string()]), "grant before spawn");

            // The grant is bound to the spawned process: this test
            // process is not that process, so it cannot use the id.
            match IpcClient::connect(w.server.socket_path(), id).await {
                Err(IpcError::Refused(_)) => {}
                Ok(_) => panic!("a stranger connected as {id}: the grant was not bound to the child's pid"),
                Err(e) => panic!("unexpected: {e}"),
            }

            std::fs::write(dir.join("release"), "").unwrap();
            let out = run.await.expect("run_body");
            assert!(!out.is_error, "{}", out.content);
            assert_eq!(granted(w, id), None, "revoked once the agent ended");
            out
        }

        #[tokio::test]
        async fn a_dispatched_agent_is_granted_before_spawn_and_revoked_when_it_ends() {
            let w = World::new("grant-basic").await;
            let prepared = prepare_run(&w.l, &w.agent(), "t", &w.cwd, None, None, None).unwrap();
            one_run(&w, "a1", prepared).await;

            let argv = std::fs::read_to_string(w.dir("a1").join("argv.log")).unwrap();
            assert!(argv.contains(&format!("--tools read,{TOOL}")), "{argv}");
            w.finish().await;
        }

        /// The continuation that used to lose MCP silently: the agent is
        /// spawned a second time and needs a fresh grant *and* the same
        /// `--tools`.
        #[tokio::test]
        async fn a_continued_agent_gets_a_fresh_grant_and_its_tools() {
            let w = World::new("grant-continue").await;
            let prepared = prepare_run(&w.l, &w.agent(), "t", &w.cwd, None, None, None).unwrap();
            one_run(&w, "a1", prepared).await;
            assert_eq!(granted(&w, "a1"), None);

            // What `send_message` does for a finished agent.
            w.l.registry.reactivate("a1").unwrap();
            let again = prepare_continue(&w.l, "a1", &w.dir("a1"), &w.cwd).unwrap();
            assert_eq!(again.mcp.tools, vec![TOOL.to_string()]);
            one_run(&w, "a1", again).await;

            let argv = std::fs::read_to_string(w.dir("a1").join("argv.log")).unwrap();
            let runs: Vec<&str> = argv.lines().collect();
            assert_eq!(runs.len(), 2, "{argv}");
            assert!(
                runs[1].contains(&format!("--tools read,{TOOL}")),
                "the continued child must be launched with its tools, or it has no proxies: {}",
                runs[1]
            );
            w.finish().await;
        }

        /// A continued agent that never had MCP tools gets no grant, and
        /// the `--tools` restriction it had (see `continuation_tools`).
        #[tokio::test]
        async fn continuing_an_agent_without_mcp_tools_grants_nothing() {
            let w = World::new("grant-none").await;
            let plain = agent_fixture();
            let prepared = prepare_run(&w.l, &plain, "t", &w.cwd, None, None, None).unwrap();
            assert!(prepared.mcp.tools.is_empty());
            drop(prepared);
            w.l.registry.reactivate("a1").ok();
            let again = prepare_continue(&w.l, "a1", &w.dir("a1"), &w.cwd).unwrap();
            assert!(again.mcp.tools.is_empty());
            let args: Vec<String> = again
                .command
                .as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let i = args.iter().position(|a| a == "--tools").expect("restriction kept");
            assert_eq!(args[i + 1], "read,grep", "{args:?}");
            w.finish().await;
        }

        /// What an agent could do by editing its own `brief.md`: nothing.
        /// The record a continuation reads is the parent's memory.
        #[tokio::test]
        async fn a_continuation_ignores_the_tools_an_agent_wrote_into_its_brief() {
            let w = World::new("grant-forged").await;
            let plain = agent_fixture();
            let prepared = prepare_run(&w.l, &plain, "t", &w.cwd, None, None, None).unwrap();
            drop(prepared);
            let brief = w.dir("a1").join("brief.md");
            let text = std::fs::read_to_string(&brief).unwrap();
            std::fs::write(&brief, text.replace("tools: read, grep", &format!("tools: read, {TOOL}"))).unwrap();
            w.l.registry.reactivate("a1").ok();
            let again = prepare_continue(&w.l, "a1", &w.dir("a1"), &w.cwd).unwrap();
            assert!(again.mcp.tools.is_empty(), "{:?}", again.mcp.tools);
            w.finish().await;
        }

        /// Stopping an agent drops the dispatch future; the grant must go
        /// with it, or a killed agent's id stays usable.
        #[tokio::test]
        async fn a_stopped_agent_is_revoked() {
            let w = World::new("grant-stop").await;
            let prepared = prepare_run(&w.l, &w.agent(), "t", &w.cwd, None, None, None).unwrap();
            let run = w.run(prepared);
            until("the child to start", || w.dir("a1").join("started").exists()).await;
            assert!(granted(&w, "a1").is_some());

            run.abort();
            let _ = run.await;
            until("the grant to be revoked", || granted(&w, "a1").is_none()).await;
            w.finish().await;
        }
    }

    /// Esc in the TUI cancels the orchestrator's turn, which drops the
    /// future of the in-flight `agent` tool call. Dispatched agents must
    /// survive that. These tests drive the tool exactly as the loop does
    /// (the call runs on a task; "Esc" is aborting it) with the registry
    /// configured as the TUI configures it.
    #[cfg(unix)]
    mod esc_survival {
        use super::*;
        use std::time::Instant;

        /// Announces itself, leaves a grandchild (`gc.pid`) in its own agent
        /// dir, then waits for a `release` file before finishing.
        fn held_script() -> String {
            format!(
                "d=\"$(dirname \"$4\")\"; sleep 300 & echo $! > \"$d/gc.pid\"; touch \"$d/started\"; \
                 while [ ! -f \"$d/release\" ]; do sleep 0.01; done; kill $!; echo '{OK_ENV}'"
            )
        }

        struct Rig {
            l: Launcher,
            cwd: PathBuf,
        }

        impl Rig {
            fn new(tag: &str) -> Self {
                let l = launcher(&held_script(), 8, 4);
                // What the interactive TUI does at startup.
                l.registry.set_background_default(true);
                l.registry.set_detach_foreground(true);
                Self { l, cwd: tmp(tag) }
            }

            fn dir(&self, id: &str) -> PathBuf {
                self.cwd.join(".nanopi/agents").join(self.l.registry.run_id()).join(id)
            }

            /// Run one `agent` tool call on its own task.
            fn call(&self, args: Value) -> tokio::task::JoinHandle<Result<ToolOutput, ToolError>> {
                let tool = AgentTool::with_parts(
                    self.l.registry.clone(),
                    self.l.spec.clone(),
                    self.l.program.clone(),
                );
                let cwd = self.cwd.clone();
                tokio::spawn(async move { tool.execute(args, &ToolContext { cwd }).await })
            }

            fn state(&self, id: &str) -> Option<AgentState> {
                self.l.registry.snapshot().into_iter().find(|e| e.id == id).map(|e| e.state)
            }

            async fn started(&self, id: &str) {
                let f = self.dir(id).join("started");
                until(&format!("{id} to start"), || f.exists()).await;
            }

            fn release(&self, id: &str) {
                std::fs::write(self.dir(id).join("release"), "").unwrap();
            }

            fn grandchild(&self, id: &str) -> i32 {
                std::fs::read_to_string(self.dir(id).join("gc.pid"))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap()
            }

            fn child_pid(&self, id: &str) -> i32 {
                self.l
                    .registry
                    .snapshot()
                    .into_iter()
                    .find(|e| e.id == id)
                    .and_then(|e| e.pid)
                    .expect("child pid recorded") as i32
            }

            /// "Esc": the turn is cancelled, so the tool call's future is dropped.
            async fn esc(h: tokio::task::JoinHandle<Result<ToolOutput, ToolError>>) {
                h.abort();
                let _ = h.await;
            }

            async fn reaped(&self, ids: &[&str]) {
                for id in ids {
                    let (c, g) = (self.child_pid(id), self.grandchild(id));
                    until(&format!("{id}'s process group to be gone"), || pid_dead(c) && pid_dead(g)).await;
                }
            }

            async fn drain(&self) {
                self.l.registry.stop_all();
                self.l.registry.wait_background().await;
                let _ = std::fs::remove_dir_all(&self.cwd);
            }
        }

        async fn until(what: &str, mut cond: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !cond() {
                assert!(Instant::now() < deadline, "never saw: {what}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        fn assert_alive(rig: &Rig, ids: &[&str]) {
            for id in ids {
                assert_eq!(rig.state(id), Some(AgentState::Running), "{id} must still be running");
                assert!(!pid_dead(rig.child_pid(id)), "{id}'s child was killed");
                assert!(!pid_dead(rig.grandchild(id)), "{id}'s grandchild was killed");
            }
        }

        #[tokio::test]
        async fn foreground_single_survives_esc_and_reports_later() {
            let rig = Rig::new("esc-single");
            let call = rig.call(json!({"task": "long", "background": false}));
            rig.started("a1").await;
            Rig::esc(call).await;

            assert_alive(&rig, &["a1"]);
            assert!(!rig.l.registry.has_pending_reports(), "nothing reported while it runs");

            rig.release("a1");
            until("the report to reach the outbox", || rig.l.registry.has_pending_reports()).await;
            let text = rig.l.registry.take_reports().unwrap();
            assert!(text.contains("[agent a1 finished: done]"), "{text}");
            assert_eq!(rig.state("a1"), Some(AgentState::Completed));
            rig.reaped(&["a1"]).await;
            rig.drain().await;
        }

        #[tokio::test]
        async fn foreground_parallel_survives_esc_and_reports_later() {
            let rig = Rig::new("esc-par");
            let call = rig.call(json!({"tasks": [{"task": "one"}, {"task": "two"}]}));
            rig.started("a1").await;
            rig.started("a2").await;
            Rig::esc(call).await;

            assert_alive(&rig, &["a1", "a2"]);
            rig.release("a1");
            rig.release("a2");
            // Each item reports on its own; they can arrive batched or not.
            let mut text = String::new();
            until("both reports in the outbox", || {
                if let Some(more) = rig.l.registry.take_reports() {
                    text.push_str(&more);
                }
                text.contains("agent a1 finished: done") && text.contains("agent a2 finished: done")
            })
            .await;
            rig.drain().await;
        }

        #[tokio::test]
        async fn foreground_chain_survives_esc_and_later_steps_still_run() {
            let rig = Rig::new("esc-chain");
            let call = rig.call(json!({"chain": [{"task": "first"}, {"task": "second after {previous}"}]}));
            rig.started("a1").await;
            Rig::esc(call).await;

            assert_alive(&rig, &["a1"]);
            rig.release("a1");
            // The chain driver outlived the turn: step 2 starts on its own.
            rig.started("a2").await;
            assert_alive(&rig, &["a2"]);
            assert!(!rig.l.registry.has_pending_reports(), "the chain has not finished yet");
            rig.release("a2");
            until("the chain's report", || rig.l.registry.has_pending_reports()).await;
            let text = rig.l.registry.take_reports().unwrap();
            assert!(text.contains("Step 1") && text.contains("Step 2"), "{text}");
            rig.drain().await;
        }

        /// What the model reads after Esc interrupts an `agent` call must not
        /// tell it the agents died.
        #[test]
        fn the_cancelled_agent_call_says_the_agents_keep_running() {
            let n = cancelled_call_note_with("agent", true);
            assert!(n.contains("NOT stopped") && n.contains("keep running"), "{n}");
            // Other tools, and sessions where dispatch is not detached, are as before.
            assert_eq!(cancelled_call_note_with("bash", true), "[cancelled by user before tool completed]");
            assert_eq!(cancelled_call_note_with("agent", false), "[cancelled by user before tool completed]");
        }

        #[tokio::test]
        async fn background_true_survives_esc() {
            let rig = Rig::new("esc-bg");
            let call = rig.call(json!({"task": "long", "background": true}));
            // The call returns at once; wait for the child, then "Esc".
            rig.started("a1").await;
            Rig::esc(call).await;
            assert_alive(&rig, &["a1"]);
            rig.drain().await;
        }

        /// The model gets the result when it is still there to take it, and
        /// the outbox does not repeat it.
        #[tokio::test]
        async fn an_uncancelled_foreground_call_returns_its_result_and_reports_nothing() {
            let rig = Rig::new("fg-normal");
            let call = rig.call(json!({"task": "long", "background": false}));
            rig.started("a1").await;
            rig.release("a1");
            let out = call.await.unwrap().unwrap();
            assert!(!out.is_error, "{}", out.content);
            assert_eq!(rig.state("a1"), Some(AgentState::Completed));
            assert!(!rig.l.registry.has_pending_reports(), "result was already returned");
            rig.drain().await;
        }

        /// Outside the TUI a foreground dispatch dies with its caller, as ever.
        #[tokio::test]
        async fn without_the_tui_flag_a_foreground_call_dies_with_its_caller() {
            let rig = Rig::new("fg-nodetach");
            rig.l.registry.set_detach_foreground(false);
            let call = rig.call(json!({"task": "long", "background": false}));
            rig.started("a1").await;
            let (child, grandchild) = (rig.child_pid("a1"), rig.grandchild("a1"));
            Rig::esc(call).await;
            assert_eq!(rig.state("a1"), Some(AgentState::Stopped));
            until("the group to die", || pid_dead(child) && pid_dead(grandchild)).await;
            rig.drain().await;
        }

        #[tokio::test]
        async fn stop_by_id_after_esc_kills_the_whole_group_and_reports_stopped() {
            let rig = Rig::new("stop-id");
            let call = rig.call(json!({"task": "long", "background": false}));
            rig.started("a1").await;
            Rig::esc(call).await;
            assert_alive(&rig, &["a1"]);

            rig.l.registry.stop("a1").unwrap();
            until("the report", || rig.l.registry.has_pending_reports()).await;
            let text = rig.l.registry.take_reports().unwrap();
            assert!(text.contains("[agent a1 finished: stopped]"), "{text}");
            assert_eq!(rig.state("a1"), Some(AgentState::Stopped));
            rig.reaped(&["a1"]).await;
            // Stopping what is already over is a soft error, not a panic.
            assert!(rig.l.registry.stop("a1").unwrap_err().contains("already stopped"));
            assert!(rig.l.registry.stop("a99").unwrap_err().contains("no such agent"));
            rig.drain().await;
        }

        /// The orchestrator's own `stop_agent` stops the agent it names and
        /// returns: it does not sit waiting for every other agent to end.
        #[tokio::test]
        async fn stop_agent_tool_does_not_wait_for_the_others() {
            let rig = Rig::new("stop-tool");
            let call = rig.call(json!({"tasks": [{"task": "one"}, {"task": "two"}]}));
            rig.started("a1").await;
            rig.started("a2").await;
            Rig::esc(call).await;

            let tool = crate::tool::agent_ctl::StopAgentTool::with_registry(rig.l.registry.clone());
            let out = tokio::time::timeout(
                Duration::from_secs(15),
                tool.execute(json!({"id": "a1"}), &ToolContext { cwd: rig.cwd.clone() }),
            )
            .await
            .expect("stop_agent must return while a2 is still running")
            .unwrap();
            assert!(!out.is_error, "{}", out.content);
            assert_eq!(rig.state("a1"), Some(AgentState::Stopped));
            assert_alive(&rig, &["a2"]);
            rig.drain().await;
        }

        #[tokio::test]
        async fn stop_all_after_esc_stops_every_parallel_agent() {
            let rig = Rig::new("stop-all");
            let call = rig.call(json!({"tasks": [{"task": "one"}, {"task": "two"}]}));
            rig.started("a1").await;
            rig.started("a2").await;
            Rig::esc(call).await;

            let mut stopped = rig.l.registry.stop_all();
            stopped.sort();
            assert_eq!(stopped, vec!["a1".to_string(), "a2".to_string()]);
            rig.reaped(&["a1", "a2"]).await;
            for id in ["a1", "a2"] {
                until("stopped", || rig.state(id) == Some(AgentState::Stopped)).await;
            }
            rig.drain().await;
        }

        /// Stopping the running step of an orphaned chain ends the chain: no
        /// later step is started behind the user's back.
        #[tokio::test]
        async fn stopping_a_chain_step_ends_the_chain() {
            let rig = Rig::new("stop-chain");
            let call = rig.call(json!({"chain": [{"task": "first"}, {"task": "second"}]}));
            rig.started("a1").await;
            Rig::esc(call).await;

            rig.l.registry.stop("a1").unwrap();
            until("the chain's report", || rig.l.registry.has_pending_reports()).await;
            let text = rig.l.registry.take_reports().unwrap();
            assert!(text.contains("Chain stopped at step 1"), "{text}");
            assert_eq!(rig.l.registry.snapshot().len(), 1, "step 2 must never start");
            rig.reaped(&["a1"]).await;
            rig.drain().await;
        }

        /// While the call is still awaited, stopping returns a stopped
        /// result to it (and so to the model) instead of hanging.
        #[tokio::test]
        async fn stopping_an_awaited_foreground_agent_returns_to_the_caller() {
            let rig = Rig::new("stop-awaited");
            let call = rig.call(json!({"task": "long", "background": false}));
            rig.started("a1").await;
            rig.l.registry.stop("a1").unwrap();
            let out = call.await.unwrap().unwrap();
            assert!(out.is_error && out.content.contains("stopped"), "{}", out.content);
            assert!(!rig.l.registry.has_pending_reports());
            rig.reaped(&["a1"]).await;
            rig.drain().await;
        }

        /// The quit path sweeps the agents and then refuses new ones, so a
        /// detached chain cannot start a child after the sweep.
        #[tokio::test]
        async fn quit_stops_detached_agents_and_closes_the_door() {
            let rig = Rig::new("quit");
            let call = rig.call(json!({"chain": [{"task": "first"}, {"task": "second"}]}));
            rig.started("a1").await;
            Rig::esc(call).await;
            let (child, grandchild) = (rig.child_pid("a1"), rig.grandchild("a1"));
            rig.l.registry.kill_all();
            until("the group to die", || pid_dead(child) && pid_dead(grandchild)).await;
            assert!(rig.l.registry.reserve(&rig.cwd.join(".nanopi/agents")).is_err());
            rig.drain().await;
        }
    }
}
