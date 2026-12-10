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
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::future::join_all;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::agent::agents::{discover_agents, AgentConfig, AgentScope, AgentSource, GENERAL_PURPOSE_NAME};
use crate::agent::brief::{
    duration_ms, render_brief_with_meta, render_report, BriefMeta, BriefSpec, LifecycleTimings,
    ReportMeta, POSTBATCH_TIMING, WORKER_TIMINGS, WORKTREE_TIMINGS,
};
use crate::agent::context::ToolSpec;
use crate::account::ResolvedEndpoint;
use crate::archive;
use crate::worker_routing::{RouteRecord, WorkerModel, WorkerRouting};
use crate::feedback::Difficulty;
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
    pub premerge_command: Option<String>,
    pub postbatch_command: Option<String>,
    pub verify_timeout: Option<Duration>,
    /// How long a `pending` worktree keeps retrying in the background
    /// (`[workers] merge_wait_minutes`). Zero: no waiter.
    pub wait: Duration,
    /// `[workers] auto_worktree`: isolate parallel write batches.
    pub auto_worktree: bool,
}

impl MergePolicy {
    pub fn options(&self) -> crate::worktree::MergeOptions {
        crate::worktree::MergeOptions {
            verify: self.stage_command(self.premerge_command.as_deref()).map(str::to_owned),
            verify_timeout: self.verify_timeout,
        }
    }

    fn stage_command<'a>(&'a self, stage: Option<&'a str>) -> Option<&'a str> {
        stage.or(self.verify.as_deref()).filter(|cmd| !cmd.trim().is_empty())
    }
}

#[derive(Debug, Clone)]
pub struct ChildLimits {
    pub trust: Option<bool>,
    pub max_turns: u32,
    /// `None` = unlimited (the default): no `--token-budget` is passed.
    pub token_budget: Option<u64>,
    pub timeout: Duration,
}

/// The per-child budget actually passed to a child: the configured
/// `[agent] token_budget` (`None` = unlimited) capped by the account
/// `[budget]` remainder when one applies.
pub(crate) fn effective_token_budget(configured: Option<u64>, remaining: Option<u64>) -> Option<u64> {
    match (configured, remaining) {
        (Some(c), Some(r)) => Some(c.min(r)),
        (c, r) => c.or(r),
    }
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
            verify: verify.command,
            premerge_command: verify.premerge_command,
            postbatch_command: verify.postbatch_command,
            verify_timeout: verify.timeout_secs.map(Duration::from_secs),
            wait: Duration::from_secs(60 * workers.merge_wait_minutes.unwrap_or(10)),
            auto_worktree: workers.auto_worktree.unwrap_or(false),
        };
        self.routing = WorkerRouting::new(home, store, cfg, &parent).map(Arc::new);
        self.parent = Some(parent);
    }

    /// The post-batch check Fast integration rounds run, when the profile
    /// prefers Fast and a post-batch check is configured.
    pub(crate) fn fast_round_check(&self) -> Option<super::fast_rounds::Check> {
        if self.routing.as_ref()?.preference != Some(crate::config::WorkPreference::Fast) {
            return None;
        }
        let command = self.merge.stage_command(self.merge.postbatch_command.as_deref())?;
        Some(super::fast_rounds::Check {
            command: command.to_owned(),
            timeout: self.merge.verify_timeout.unwrap_or(crate::worktree::DEFAULT_VERIFY_TIMEOUT),
        })
    }

    /// Hold a Fast round open on `repo` while some activity may merge there.
    fn fast_round(&self, repo: &Path, outbox: Option<&Arc<AgentRegistry>>) -> Option<super::fast_rounds::Lease> {
        self.fast_round_check().map(|check| super::fast_rounds::Lease::begin(repo, check, outbox.cloned()))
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

/// Change the installed launch settings in place (a `/profile use`
/// switched the model/endpoint/key). No-op when none was installed.
pub fn update_launch_spec(f: impl FnOnce(&mut ChildLaunchSpec)) {
    if let Some(spec) = LAUNCH_SPEC.write().unwrap_or_else(|e| e.into_inner()).as_mut() {
        f(spec);
    }
}

pub(crate) fn installed_launch_spec() -> Option<ChildLaunchSpec> {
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
    description: Option<String>,
    /// The agent's name for people (`agent::names`).
    name: Option<String>,
    /// ISO-01: opt-in `"worktree"` isolation. Validated in [`parse_item`]
    /// so an invalid value is an in-band error before anything spawns.
    isolation: Option<String>,
    /// M5: declared write scope (path globs). Advisory: shown to the
    /// agent and checked pairwise for overlap in parallel batches.
    scope: Vec<String>,
    /// The dispatch contract: 1–2 goals and 1–12 steps (each naming its
    /// goal), carried into the brief's `## Goals`/`## Steps` and
    /// `plan.json`. Its step count decides the task's difficulty.
    plan: crate::agent::brief::DispatchPlan,
}

impl AgentItem {
    /// Decided by the plan's step count: 1–4 easy, 5–8 medium, 9–12 hard.
    fn difficulty(&self) -> crate::feedback::Difficulty {
        self.plan.difficulty()
    }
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
    let description = opt_str_field(it, prefix, "description")?;
    let name = opt_str_field(it, prefix, "name")?;
    let isolation = opt_str_field(it, prefix, "isolation")?;
    if it.get("difficulty").is_some() {
        return Err(format!(
            "`{}` is not a parameter: difficulty follows from the number of plan steps",
            errkey(prefix, "difficulty")
        ));
    }
    let plan = crate::agent::brief::plan_from_value(it, prefix)?;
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
        description,
        name,
        isolation,
        scope,
        plan,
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
    let mut item = json!({
        "agent": agent,
        "finish_reason": out.metadata.as_ref().and_then(|m| m.get("finish_reason").cloned()),
        "usage": out.metadata.as_ref().and_then(|m| m.get("usage").cloned()),
    });
    if let Some(timings) = out.metadata.as_ref().and_then(|m| m.get("timings")) {
        item["timings"] = timings.clone();
    }
    item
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
        // Single-endpoint mode only (no profile worker routing): the field is
        // removed below whenever a profile routes workers, and an explicit
        // `model` is then refused, so the LLM never chooses worker models.
        let model = json!({"type":"string", "description":"optional: model id; must be served by the active provider; defaults to yours."});
        let goals_schema = json!({
            "type": "array",
            "description": "required: the agent's 1-2 goals, each with how its result is accepted. More than 2 goals: split into several tasks (chain or parallel).",
            "items": {
                "type": "object",
                "properties": {
                    "goal": {"type": "string", "maxLength": 300, "description": "what this agent must achieve, one line."},
                    "acceptance": {"type": "string", "maxLength": 500, "description": "the checkable result that shows the goal is met."}
                },
                "required": ["goal", "acceptance"]
            },
            "minItems": 1,
            "maxItems": 2
        });
        let plan_schema = json!({
            "type": "object",
            "description": "required: the agent's steps (1-12), each ending in a checkable result and naming the goal it serves. Fold investigation and code reading into the step they serve; do not list them as steps. The step count sets the task's difficulty (1-4 easy, 5-8 medium, 9-12 hard), and only worker models that take that difficulty run it. More than 12 steps: split into several tasks (chain or parallel). `estimated_calls`: {min?, max?}, optional: your estimate of the model requests the worker will need, shown as an estimate, never a quota.",
            "properties": {
                "steps": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "text": {"type": "string", "maxLength": 200, "description": "the step, one short line."},
                            "goal": {"type": "integer", "minimum": 1, "maximum": 2, "description": "number of the goal (1-based, in `goals`) this step serves."}
                        },
                        "required": ["text", "goal"]
                    },
                    "minItems": 1,
                    "maxItems": 12,
                    "description": "the steps, in order."
                },
                "estimated_calls": {
                    "type": "object",
                    "properties": {
                        "min": {"type": "integer", "minimum": 1, "description": "fewest model calls you realistically expect."},
                        "max": {"type": "integer", "minimum": 1, "description": "most model calls before the plan should be revisited."}
                    },
                    "description": "estimated model calls; at least one of min/max; omit entirely when unknown."
                }
            },
            "required": ["steps"]
        });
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
                "Every agent gets a contract: `goals` (1-2, each {goal, acceptance}) and ",
                "`plan.steps` (1-12, each {text, goal}). The step count is the task's ",
                "difficulty: 1-4 easy, 5-8 medium, 9-12 hard. A task harder than every ",
                "available worker model takes is refused with the highest difficulty ",
                "available; split it into smaller tasks (chain or parallel) to fit.\n\n",
                "Provide EXACTLY ONE of three modes:\n",
                "- single: {task, goals, plan, agent?, role?, tools?, model?, description?} — one ",
                "agent, returns its final answer.\n",
                "- parallel: {tasks: [{task, goals, plan, agent?, role?, tools?, model?, ",
                "description?, cwd?}, ...]} — runs concurrently (max 8 tasks, 4 at a ",
                "time); returns a section per task.\n",
                "- chain: {chain: [{task, goals, plan, agent?, role?, tools?, model?, ",
                "description?, cwd?}, ...]} — runs sequentially; the literal ",
                "`{previous}` in each task is replaced by the prior step's output ",
                "(empty for the first step); stops at the first failed step.\n\n",
                "`background` works in every mode. In the background the call returns ",
                "at once (single: the agent id; parallel: one id per task; chain: a chain ",
                "id with its queued steps), and each agent's report arrives in the ",
                "conversation when it finishes (a chain also ends with one ",
                "[chain cN finished: ...] notice)."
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
                        "description": "optional: exactly these tools (by name); `agent` is never allowed. `step_done` is automatic; do not list it."
                    },
                    "model": model,
                    "description": {
                        "type": "string",
                        "description": "optional: short label (aim for 3-6 words; may be truncated if longer), shown in listings."
                    },
                    "name": {
                        "type": "string",
                        "description": "optional: the agent's name, shown to the user in place of its id: pick the one that suits the task from this session's agent names in your instructions; never reuse one."
                    },
                    "goals": goals_schema,
                    "plan": plan_schema,
                    "isolation": {
                        "type": "string",
                        "enum": ["worktree"],
                        "description": "optional: run the agent in its own git worktree/branch (opt-in). The task is not dispatched if Git or the worktree is unavailable; on finish an unchanged worktree is removed, a changed one is merged or (on conflict) kept with the branch for manual follow-up."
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
                                "tools": {"type": "array", "items": {"type": "string"}, "description": "optional: exactly these tools (by name); `agent` is never allowed. `step_done` is automatic; do not list it."},
                                "model": model,
                                "goals": goals_schema,
                                "plan": plan_schema,
                                "description": {"type": "string", "description": "optional: short label (aim for 3-6 words; may be truncated if longer), shown in listings."},
                                "name": {"type": "string", "description": "optional: the agent's name, shown to the user in place of its id: pick the one that suits the task from this session's agent names in your instructions; never reuse one."},
                                "isolation": {"type": "string", "enum": ["worktree"], "description": "optional: run this task in its own git worktree/branch; merged into the main tree through a serialized queue when it finishes. The task is not dispatched if isolation is unavailable."},
                                "scope": {"type": "array", "items": {"type": "string"}, "description": "optional: path globs this task will write (e.g. [\"src/net/**\"]). Advisory: told to the agent, and overlapping scopes across the batch produce a warning."}
                            },
                            "required": ["task", "goals", "plan"]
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
                                "tools": {"type": "array", "items": {"type": "string"}, "description": "optional: exactly these tools (by name); `agent` is never allowed. `step_done` is automatic; do not list it."},
                                "model": model,
                                "goals": goals_schema,
                                "plan": plan_schema,
                                "description": {"type": "string", "description": "optional: short label (aim for 3-6 words; may be truncated if longer), shown in listings."},
                                "name": {"type": "string", "description": "optional: the agent's name, shown to the user in place of its id: pick the one that suits the task from this session's agent names in your instructions; never reuse one."}
                            },
                            "required": ["task", "goals", "plan"]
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
                        "description": "any mode: if true, return immediately (single: {id, state, archive_path}; parallel: one {id, name, state, archive_path} per task; chain: a chain id and its queued steps) and run the agents in the background; each report is injected into your context when that agent finishes, and a chain ends with a final chain notice. Default true in the interactive TUI, false otherwise; pass false to wait for the result. Never poll or sleep waiting for background agents."
                    }
                }
            }),
        };
        if routing.is_some() {
            // Profile routing chooses worker models in code; the orchestrator
            // has no model field to fill in.
            let p = &mut spec.parameters["properties"];
            p.as_object_mut().unwrap().remove("model");
            for list in ["tasks", "chain"] {
                p[list]["items"]["properties"].as_object_mut().unwrap().remove("model");
            }
        }
        spec
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let scope = parse_scope(&args).map_err(ToolError::InvalidArgs)?;
        let mode = select_mode(&args).map_err(ToolError::InvalidArgs)?;
        let l = self.launcher();
        let background = match args.get("background") {
            None | Some(Value::Null) => l.registry.background_default(),
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(ToolError::InvalidArgs("`background` must be a boolean".into())),
        };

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
                if background {
                    Ok(run_parallel_background(&l, items, scope, &ctx.cwd).await)
                } else {
                    Ok(run_parallel(&l, items, scope, &ctx.cwd).await)
                }
            }
            Mode::Chain => {
                let items = parse_items(&args["chain"], "chain").map_err(ToolError::InvalidArgs)?;
                if background {
                    Ok(run_chain_background(&l, items, scope, &ctx.cwd))
                } else {
                    Ok(run_chain(&l, items, scope, &ctx.cwd).await)
                }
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
pub(crate) const CONTROL_TOOLS: &[&str] = &["send_message", "stop_agent", "list_agents", "pause_agent", "resume_agent"];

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
        if t.trim().eq_ignore_ascii_case(crate::tool::step_done::NAME) {
            return Err("step_done is added automatically; omit it from tools".into());
        }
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
    if let (Some(_), Some(routing)) = (&item.model, &l.spec.routing) {
        let policy = routing.preference.map_or("fixed worker default", |p| p.label());
        return Err(soft_error(format!(
            "`model` is not accepted: the active profile ({policy}) selects worker models. \
             Omit it; pin a model with [workers.overrides] or an agent file's `model:`."
        )));
    }
    if let Some(model) = item.model.as_ref().filter(|_| l.spec.routing.is_none()) {
        let vendor = l.spec.parent.as_ref().map(|p| p.vendor());
        if let Err(e) = validate_legacy_model(model, l.spec.parent.as_ref().map(|p| p.model.as_str()), vendor.as_ref().map(|v| v.id())) {
            return Err(soft_error(e));
        }
    }
    Ok(cfg)
}

/// Outcome of Auto's decision step. Status labels are fixed strings;
/// neither a service reply nor an error body is persisted as such.
#[derive(Default)]
struct DecisionRun {
    /// The eligible candidate the decision service chose (after any
    /// `needs_review` escalation).
    pick: Option<String>,
    status: String,
    /// The parsed SystemOne answer, when the service replied.
    decision: Option<crate::decision::Decision>,
}

impl DecisionRun {
    fn status(status: impl Into<String>) -> Self { Self { status: status.into(), ..Default::default() } }

    fn decided(d: crate::decision::Decision, candidates: &[&WorkerModel]) -> Self {
        let pick = d.pick(candidates).to_owned();
        Self { pick: Some(pick), status: "decision service chose".into(), decision: Some(d) }
    }

    /// The model `needs_review` escalated away from, if the pick differs.
    fn escalated_from(&self) -> Option<&str> {
        let d = self.decision.as_ref()?;
        (self.pick.as_deref() != Some(d.choice.as_str())).then_some(d.choice.as_str())
    }
}

/// Stable `failure_kind` for a route blocked before it ran. The block text
/// itself is free-form, so only fixed tokens are stored.
fn block_failure_kind(block: &str) -> &'static str {
    match block {
        "budget" => "blocked_budget",
        "account circuit open" => "blocked_circuit",
        b if b.contains("disabled") => "blocked_disabled",
        _ => "blocked_health",
    }
}

/// `route_attempt` from the brief (written on every failover), if present.
fn attempt_from_brief(dir: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(dir.join("brief.md")).ok()?;
    crate::agent::brief::front_matter_get(&text, "route_attempt")?.parse::<u32>().ok()
}

/// Phase of a decision's local history, each one a separate write point.
#[derive(Debug, Clone, PartialEq)]
enum DecisionPhase {
    /// Dispatch: the decision itself plus attempt 1.
    Dispatch { decision: crate::decision::Decision, service_host: Option<String>, session_id: Option<String> },
    /// A provider failure (or blocked route) ended attempt `attempt - 1`
    /// on `from`; `attempt` is the one that starts now.
    Failover { from: String, failure: String, latency_ms: Option<i64> },
    /// The run ended in `state`; `verify` is the worktree outcome when known.
    Finished { state: AgentState, verify: Option<String>, latency_ms: Option<i64> },
}

/// Record a SystemOne decision's local history in the ratings DB. Local only:
/// no network, and nothing here can fail or delay the run
/// (see `feedback::submit_write`). Upserts keep resumes from duplicating rows.
fn record_decision_attempt(dir: &Path, decision_id: Option<&str>, attempt: u32, route: &RouteRecord, phase: DecisionPhase) {
    let Some(decision_id) = decision_id.filter(|d| !d.is_empty()).map(str::to_owned) else { return };
    let attempt_index = i64::from(attempt);
    let model = crate::worker_routing::model_label(route.account.as_deref().unwrap_or(""), route.model.as_deref().unwrap_or(""));
    let archive_dir = dir.to_string_lossy().into_owned();
    let agent_id = dir.file_name().map(|n| n.to_string_lossy().into_owned());
    match phase {
        DecisionPhase::Dispatch { decision, service_host, session_id } => {
            let row = crate::feedback::DecisionRow {
                decision_id: decision_id.clone(),
                session_id,
                agent_id,
                archive_dir: Some(archive_dir),
                service_host,
                chosen_model: Some(decision.choice.clone()),
                explore: decision.explore,
                needs_review: decision.needs_review,
                tier: decision.tier.clone(),
            };
            crate::feedback::submit_write(move |s| {
                s.record_decision(&row)?;
                s.record_attempt(&crate::feedback::AttemptRow {
                    decision_id, attempt_index, model_used: model, ..Default::default()
                })
            });
        }
        DecisionPhase::Failover { from, failure, latency_ms } => {
            crate::feedback::submit_write(move |s| {
                // The attempt that failed keeps its row and gains the failure.
                s.record_attempt(&crate::feedback::AttemptRow {
                    decision_id: decision_id.clone(),
                    attempt_index: attempt_index - 1,
                    model_used: from.clone(),
                    failure_kind: Some(failure),
                    latency_ms,
                    end_state: Some("failed".into()),
                    ..Default::default()
                })?;
                s.record_attempt(&crate::feedback::AttemptRow {
                    decision_id, attempt_index, model_used: model, escalated_from: Some(from), ..Default::default()
                })
            });
        }
        DecisionPhase::Finished { state, verify, latency_ms } => {
            let end_state = state.as_str().to_owned();
            crate::feedback::submit_write(move |s| {
                s.finish_attempt(&decision_id, attempt_index, &end_state, verify.as_deref(), latency_ms).map(|_| ())
            });
        }
    }
}

/// Move the decision's fallback ladder to the front of `fallbacks`, in ladder
/// order. Only ids already present (i.e. eligible, not yet tried, allowed by
/// the cross-account policy) are moved; the rest keep the generic order.
fn apply_ladder(fallbacks: &mut Vec<WorkerModel>, ladder: &[String]) {
    let mut front = Vec::new();
    for id in ladder {
        if let Some(i) = fallbacks.iter().position(|m| &m.id == id) {
            front.push(fallbacks.remove(i));
        }
    }
    front.append(fallbacks);
    *fallbacks = front;
}

/// Auto only: ask the configured decision service (once) to choose among
/// the candidates that pass every dispatch guard. Without a service there
/// is no call at all; the caller picks uniformly at random.
async fn decide_item(
    l: &Launcher, cfg: &AgentConfig, item: &AgentItem, task: &str, cwd: &Path,
) -> Option<DecisionRun> {
    let routing = l.spec.routing.as_ref()?;
    if routing.preference != Some(crate::config::WorkPreference::Auto) { return None; }
    if routing.pinned(&cfg.name, item.role.as_deref(), cfg.model.as_deref()) {
        return Some(DecisionRun::status("skipped: pinned model"));
    }
    let additional = crate::config::project_worker_pool(cwd).ok()?;
    let needs = BriefNeeds::new(task, if cfg.system_prompt.trim().is_empty() { &cfg.description } else { &cfg.system_prompt });
    let difficulty = item.difficulty();
    let mut candidates: Vec<&WorkerModel> = routing.models.iter().filter(|m| {
        routing.allows(m, additional.as_ref()) && m.max_difficulty >= difficulty && needs.check(m).is_ok()
            && worker_block(&l.registry, &l.spec, &m.account, &m.model).is_none()
    }).collect();
    if candidates.is_empty() {
        return Some(DecisionRun::status("skipped: no eligible candidates"));
    }
    if candidates.len() == 1 {
        return Some(DecisionRun::status("skipped: only one eligible candidate"));
    }
    let Some(service) = routing.decision.as_ref() else {
        return Some(DecisionRun::status("random: no decision service"));
    };
    // Present options in a random order so position carries no signal.
    routing.shuffle(&mut candidates);
    let role = item.role.as_deref().or((!cfg.description.trim().is_empty()).then_some(cfg.description.as_str()));
    let latency = crate::decision::latency_ms(&routing.latency());
    let input = crate::decision::Input {
        summary: task, description: item.description.as_deref(), role, candidates: &candidates,
        has_image: None, latency_ms: Some(&latency),
    };
    Some(match crate::decision::ask(service, &input, |k| std::env::var(k).ok()).await {
        Ok(d) => DecisionRun::decided(d, &candidates),
        Err(f) => DecisionRun::status(format!("decision service {}; random fallback", f.label())),
    })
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
    let decided = decide_item(l, &cfg, item, task, run_cwd).await;
    match prepare_routed_run(l, &cfg, task, run_cwd, item.description.as_deref(), item.name.as_deref(), item.isolation.as_deref(), item.role.as_deref(), decided, Some(&item.plan)) {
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
    match prepare_item(l, item, task, scope, run_cwd).await {
        Ok(prepared) => spawn_background(&l.registry, prepared),
        Err(soft) => soft,
    }
}

/// Resolve/override/validate one item, ask the decision service (bounded
/// by its timeout), and reserve + brief its agent without starting it.
async fn prepare_item(
    l: &Launcher,
    item: &AgentItem,
    task: &str,
    scope: AgentScope,
    run_cwd: &Path,
) -> Result<PreparedRun, ToolOutput> {
    let cfg = build_item_config(l, item, scope, run_cwd)?;
    let decided = decide_item(l, &cfg, item, task, run_cwd).await;
    prepare_routed_run(l, &cfg, task, run_cwd, item.description.as_deref(), item.name.as_deref(), item.isolation.as_deref(), item.role.as_deref(), decided, Some(&item.plan))
}

/// How a queued chain step / batch item is labelled for people.
fn item_label(item: &AgentItem) -> String {
    item.name.clone()
        .or_else(|| item.description.clone())
        .or_else(|| item.agent.clone())
        .unwrap_or_else(|| {
            let t: String = item.task.chars().take(60).collect();
            if t.len() < item.task.len() { format!("{t}…") } else { t }
        })
}

/// The agent's name for people, as written into its brief.
fn brief_name(dir: &Path) -> Option<String> {
    let brief = std::fs::read_to_string(dir.join("brief.md")).ok()?;
    crate::agent::brief::front_matter_get(&brief, "name").filter(|n| !n.trim().is_empty() && n != "(none)")
}

/// `background: true` parallel: prepare every task (decision waits run
/// concurrently, so the whole call is bounded by one decision timeout),
/// start each as a tracked background agent, and return at once with one
/// entry per task. Each report reaches the conversation on its own as
/// that agent finishes; a batch supervisor holds the batch's Fast rounds
/// and runs the post-batch integration check once all have finished.
async fn run_parallel_background(
    l: &Launcher,
    mut items: Vec<AgentItem>,
    scope: AgentScope,
    base_cwd: &Path,
) -> ToolOutput {
    let rounds = batch_rounds(l, base_cwd, &items);
    let mut notes = scope_overlap_warnings(&items);
    if let Some(n) = apply_auto_worktree(&l.spec.merge, &mut items) {
        notes.push(n);
    }
    let prepared: Vec<(AgentItem, Result<PreparedRun, ToolOutput>)> = join_all(items.into_iter().map(|item| {
        let run_cwd = resolve_cwd(base_cwd, item.cwd.as_deref());
        async move {
            let task = with_scope_note(&item.task, &item.scope);
            let p = prepare_item(l, &item, &task, scope, &run_cwd).await;
            (item, p)
        }
    })).await;
    let batch_id = l.registry.next_group_id('b');
    let mut agents = Vec::new();
    let mut waits = Vec::new();
    let mut any_error = false;
    for (item, p) in prepared {
        match p {
            Ok(prepared) => {
                let id = prepared.id.clone();
                let archive_path = prepared.archive_path();
                let name = brief_name(&prepared.dir).unwrap_or_else(|| item_label(&item));
                let route_note = prepared.route_note.clone();
                let (tx, rx) = tokio::sync::oneshot::channel();
                spawn_tracked(&l.registry, prepared, Some(tx));
                waits.push(rx);
                let mut line = json!({"id": id, "name": name, "state": AgentState::Queued.as_str(), "archive_path": archive_path});
                if let Some(n) = route_note { line["route_note"] = json!(n); }
                agents.push(line);
            }
            Err(soft) => {
                any_error = true;
                agents.push(json!({"id": null, "name": item_label(&item), "state": "failed", "error": soft.content}));
            }
        }
    }
    let started: Vec<Value> = agents.iter().filter_map(|a| a["id"].as_str().map(|s| json!(s))).collect();
    if !waits.is_empty() {
        let reg = Arc::clone(&l.registry);
        let spec = l.spec.clone();
        let batch = batch_id.clone();
        let handle = tokio::spawn(async move {
            let _rounds = rounds;
            // Each report goes out as soon as its agent finishes.
            let outs: Vec<ToolOutput> = join_all(waits.into_iter().map(|rx| {
                let reg = Arc::clone(&reg);
                async move {
                    let f = rx.await.ok()?;
                    reg.push_entry(f.entry);
                    Some(f.out)
                }
            })).await.into_iter().flatten().collect();
            let mut summary = format_parallel(&outs.iter().map(|o| (String::new(), o.clone())).collect::<Vec<_>>());
            if let Some(v) = batch_verify(&spec, outs.iter(), &mut summary).await {
                reg.push_entry(format!("[batch {batch} integration] {v}"));
            }
        });
        l.registry.track_background(&batch_id, handle, CancellationToken::new());
    }
    let mut content = json!({
        "batch": batch_id,
        "agents": agents,
        "note": BACKGROUND_NOTE,
    });
    if !notes.is_empty() {
        content["warnings"] = json!(notes);
    }
    ToolOutput {
        content: content.to_string(),
        is_error: any_error && started.is_empty(),
        metadata: Some(json!({"agent_ids": started, "background": true})),
        images: Vec::new(),
    }
}

/// `background: true` chain: register the steps (all `queued`) under a
/// chain id and return at once. A registry-tracked supervisor runs the
/// steps in order, each a tracked background agent: step k+1 starts only
/// after step k ended `done`, with `{previous}` = step k's report. Every
/// step's report is delivered as it finishes, then one
/// `[chain cN finished: ...]` notice. Stopping a step (or the chain id)
/// stops the chain; the steps not yet started are marked skipped.
fn run_chain_background(
    l: &Launcher,
    items: Vec<AgentItem>,
    scope: AgentScope,
    base_cwd: &Path,
) -> ToolOutput {
    let reg = Arc::clone(&l.registry);
    let chain_id = reg.next_group_id('c');
    let total = items.len();
    let labels: Vec<String> = items.iter().map(item_label).collect();
    let token = CancellationToken::new();
    reg.register_chain(&chain_id, labels.clone(), token.clone());
    let steps: Vec<Value> = labels.iter().enumerate().map(|(i, label)| json!({
        "step": format!("{}/{total}", i + 1), "label": label, "state": "queued",
    })).collect();
    let (l2, base, cid) = (l.clone(), base_cwd.to_path_buf(), chain_id.clone());
    let handle = tokio::spawn(async move {
        let notice = supervise_chain(&l2, &cid, items, scope, &base, token).await;
        l2.registry.skip_rest_of_chain(&cid);
        l2.registry.push_entry(notice);
    });
    reg.track_background(&chain_id, handle, CancellationToken::new());
    ToolOutput {
        content: json!({
            "chain": chain_id,
            "state": "running",
            "steps": steps,
            "note": format!("{BACKGROUND_NOTE} The steps run one after another (each starts only when the \
                previous one finished done); each step's report arrives as it finishes, then a final \
                [chain {chain_id} finished: ...] notice. stop_agent {chain_id} stops the chain."),
        }).to_string(),
        is_error: false,
        metadata: Some(json!({"chain_id": chain_id, "background": true})),
        images: Vec::new(),
    }
}

/// The background chain's driver; returns the final chain notice.
async fn supervise_chain(
    l: &Launcher,
    chain_id: &str,
    items: Vec<AgentItem>,
    scope: AgentScope,
    base_cwd: &Path,
    token: CancellationToken,
) -> String {
    let reg = &l.registry;
    let _rounds = batch_rounds(l, base_cwd, &items);
    let total = items.len();
    let mut previous = String::new();
    let mut outs: Vec<ToolOutput> = Vec::new();
    let mut ending: Option<String> = None;
    for (i, item) in items.into_iter().enumerate() {
        let step = i + 1;
        if token.is_cancelled() {
            ending = Some(format!("stopped before step {step}/{total}"));
            break;
        }
        let task = substitute_previous(&item.task, &previous);
        let run_cwd = resolve_cwd(base_cwd, item.cwd.as_deref());
        let prepared = match prepare_item(l, &item, &task, scope, &run_cwd).await {
            Ok(p) => p,
            Err(soft) => {
                reg.set_chain_step(chain_id, step, "failed", None);
                ending = Some(format!("failed at step {step}/{total}: {}", soft.content));
                break;
            }
        };
        let id = prepared.id.clone();
        reg.set_chain_step(chain_id, step, "started", Some(&id));
        let (tx, rx) = tokio::sync::oneshot::channel();
        spawn_tracked(reg, prepared, Some(tx));
        if token.is_cancelled() {
            // Stopped while this step was being prepared.
            let _ = reg.stop(&id);
        }
        let Ok(f) = rx.await else {
            ending = Some(format!("failed at step {step}/{total} ({id}): the agent's task ended without a result"));
            break;
        };
        reg.push_entry(f.entry);
        let state = reg.snapshot().into_iter().find(|e| e.id == id).map(|e| e.state).unwrap_or(AgentState::Failed);
        previous = f.out.content.clone();
        outs.push(f.out);
        if state == AgentState::Stopped || token.is_cancelled() {
            ending = Some(format!("stopped at step {step}/{total} ({id})"));
            break;
        }
        if state != AgentState::Completed {
            ending = Some(format!("failed at step {step}/{total} ({id}: {})", state.as_str()));
            break;
        }
    }
    token.cancel();
    let mut summary = format_parallel(&outs.iter().map(|o| (String::new(), o.clone())).collect::<Vec<_>>());
    let verify = batch_verify(&l.spec, outs.iter(), &mut summary).await;
    let head = format!("[chain {chain_id} finished: {}]", ending.as_deref().unwrap_or("done"));
    match verify {
        Some(v) => format!("{head} {v}"),
        None => head,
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
    let started = Instant::now();
    let _rounds = batch_rounds(l, base_cwd, &items);
    let mut notes = scope_overlap_warnings(&items);
    if let Some(n) = apply_auto_worktree(&l.spec.merge, &mut items) {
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
    let mut out = format_parallel(&results);
    if let Some(v) = batch_verify(&l.spec, results.iter().map(|(_, o)| o), &mut out).await {
        notes.push(v);
    }
    if !notes.is_empty() {
        out.content = format!("{}\n\n{}", notes.join("\n"), out.content);
    }
    if let Some(meta) = out.metadata.as_mut() {
        meta["batch_elapsed_ms"] = json!(duration_ms(started.elapsed()));
    }
    out
}

/// Fast: keep the round of every repo a batch works in open for the whole
/// batch, so a gap between items (a chain step, a slow triage) does not
/// settle the round early.
fn batch_rounds(l: &Launcher, base: &Path, items: &[AgentItem]) -> Vec<super::fast_rounds::Lease> {
    if l.spec.fast_round_check().is_none() {
        return Vec::new();
    }
    let repos: std::collections::BTreeSet<PathBuf> = items.iter()
        .filter_map(|i| crate::worktree::detect(&resolve_cwd(base, i.cwd.as_deref())))
        .collect();
    repos.iter().filter_map(|repo| l.spec.fast_round(repo, Some(&l.registry))).collect()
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
    item.tools.as_ref().is_none_or(|tools| tools.iter().any(|tool| {
        matches!(crate::tool::normalize_tool_name(tool).as_str(), "write" | "edit" | "bash")
    }))
}

/// Require a worktree for every write-capable task in a parallel batch
/// with two or more writers. Launch must enforce the requirement, even
/// when Git is unavailable or a task's cwd is outside a repository.
fn apply_auto_worktree(policy: &MergePolicy, items: &mut [AgentItem]) -> Option<String> {
    if !policy.auto_worktree || items.iter().filter(|i| writes_files(i)).count() < 2 {
        return None;
    }
    let mut n = 0;
    for item in items.iter_mut().filter(|i| i.isolation.is_none() && writes_files(i)) {
        item.isolation = Some("worktree".into());
        n += 1;
    }
    (n > 0).then(|| format!("auto_worktree: required isolation for {n} parallel write task(s)"))
}

/// Run the integration check once per repo in which this batch landed
/// changes, with that repo's merge queue held for the duration of the check.
/// Under Fast the check belongs to the repo's integration round instead
/// (see `fast_rounds`), so the batch only says it was deferred.
async fn batch_verify<'a>(
    spec: &ChildLaunchSpec, outs: impl Iterator<Item = &'a ToolOutput>, batch: &mut ToolOutput,
) -> Option<String> {
    let policy = &spec.merge;
    let cmd = policy.stage_command(policy.postbatch_command.as_deref())?;
    let mut repos = BTreeMap::new();
    for meta in outs.filter_map(|o| o.metadata.as_ref()).filter(|m| m["worktree_outcome"] == "merged") {
        if let Some(root) = meta["worktree_repo"].as_str() {
            repos.entry(PathBuf::from(root)).or_insert_with(Vec::new)
                .push(meta["agent_dir"].as_str().map(PathBuf::from));
        }
    }
    if repos.is_empty() {
        return None;
    }
    if spec.fast_round_check().is_some() {
        if let Some(meta) = batch.metadata.as_mut() {
            meta["integration_verify"] = json!("deferred");
        }
        let merged: usize = repos.values().map(Vec::len).sum();
        return Some(format!(
            "integration verify after {merged} merge(s): deferred (Fast) — runs once on the main tree when all Fast \
             worker activity and pending merges there have settled; the result arrives as a separate agent report"
        ));
    }
    let timeout = policy.verify_timeout.unwrap_or(crate::worktree::DEFAULT_VERIFY_TIMEOUT);
    let multiple_repos = repos.len() > 1;
    let mut lines = Vec::new();
    let mut passed = true;
    let mut verification_ms = 0u64;
    let mut measured = false;
    for (root, contributors) in repos {
        let merged = contributors.len();
        let tree = if multiple_repos { format!("main tree {}", root.display()) } else { "main tree".into() };
        let cmd = cmd.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            let (v, ms) = crate::worktree::with_merge_lock(&root, || {
                let started = Instant::now();
                let v = crate::worktree::run_verify(&cmd, &root, timeout);
                (v, duration_ms(started.elapsed()))
            });
            let timings = LifecycleTimings { postbatch_verify_ms: Some(ms), ..Default::default() };
            for dir in contributors.into_iter().flatten() {
                timings.publish(&dir, POSTBATCH_TIMING);
            }
            (v, ms)
        }).await;
        let (ok, detail, timing) = match result {
            Ok((v, ms)) => {
                measured = true;
                verification_ms = verification_ms.saturating_add(ms);
                (v.ok, v.detail, format!(" [{ms} ms]"))
            }
            Err(e) => (false, format!("could not complete integration check: {e}"), String::new()),
        };
        passed &= ok;
        let summary = if ok {
            format!("passed ({detail})")
        } else {
            format!("FAILED — changes were already merged; no rollback was performed. {detail}")
        };
        lines.push(format!("integration verify on {tree} after {merged} merge(s): {summary}{timing}"));
    }
    if let Some(meta) = batch.metadata.as_mut() {
        meta["integration_verify"] = json!(if passed { "passed" } else { "failed" });
        if measured {
            meta["postbatch_verify_ms"] = json!(verification_ms);
        }
    }
    batch.is_error |= !passed;
    Some(lines.join("\n"))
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
    let started = Instant::now();
    // Fast: one round across all steps, not one per step.
    let _rounds = batch_rounds(l, base_cwd, &items);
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
    if let Some(v) = batch_verify(&l.spec, steps.iter().map(|(_, o)| o), &mut out).await {
        out.content = format!("{v}\n\n{}", out.content);
    }
    if let Some(meta) = out.metadata.as_mut() {
        meta["batch_elapsed_ms"] = json!(duration_ms(started.elapsed()));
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
    ];
    if let Some(budget) = limits.token_budget {
        a.extend(["--token-budget".into(), budget.to_string()]);
    }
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
pub(crate) fn configure_child_env(command: &mut Command, spec: &ChildLaunchSpec, endpoint: Option<&ResolvedEndpoint>, id: &str) {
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
    clock: WorkerClock,
    /// Fast: keeps the repo's integration round open until the worktree
    /// is finished (merged, or handed to a pending waiter).
    round: Option<super::fast_rounds::Lease>,
    /// Timeline for this worker directory (design §1.2). Recorded here so a
    /// dropped (stopped) dispatch still closes its run and its child process.
    timeline: crate::agent::worker_timeline::TimelineWriter,
    dispatch: crate::agent::worker_timeline::Id,
    /// Random identity of the child process this dispatch started.
    child: crate::agent::worker_timeline::Id,
    /// Whether `proc_exit` for `child` has not been written yet.
    child_live: bool,
}

/// Accumulate only the time spent acquiring permits and running child
/// attempts. Routing, retry decisions and worktree operations are separate.
#[derive(Default)]
struct WorkerClock {
    queue: Option<Duration>,
    execution: Option<Duration>,
    active: Option<(WorkerPhase, Instant)>,
    /// Timeline writer and dispatch the queue/startup spans belong to
    /// (design §1.2: `queue` and `startup` come from these two points).
    timeline: Option<(crate::agent::worker_timeline::TimelineWriter, crate::agent::worker_timeline::Id)>,
    /// Writer clock at `start`, for the span's `from_mono`.
    started_mono: Option<u64>,
}

#[derive(Clone, Copy)]
enum WorkerPhase {
    Queue,
    Execution,
}

impl WorkerClock {
    fn start(&mut self, phase: WorkerPhase) {
        debug_assert!(self.active.is_none());
        self.active = Some((phase, Instant::now()));
        self.started_mono = Some(crate::agent::worker_timeline::mono_now());
    }

    fn stop(&mut self) {
        if let Some((phase, started)) = self.active.take() {
            let total = match phase {
                WorkerPhase::Queue => &mut self.queue,
                WorkerPhase::Execution => &mut self.execution,
            };
            *total = Some(total.unwrap_or_default().saturating_add(started.elapsed()));
            // Timeline: the permit wait is the `queue` bucket (design §1.2).
            // The execution window is NOT written from here — it is the whole
            // child run, and only `startup` (spawn handshake) belongs to the
            // supervisor; everything else is the child's own spans.
            let from = self.started_mono.take();
            if let (Some((writer, dispatch)), Some(from), WorkerPhase::Queue) =
                (&self.timeline, from, phase)
            {
                writer.complete_span(
                    crate::agent::worker_timeline::Phase::Queue,
                    crate::agent::worker_timeline::Ids::new().with_dispatch(*dispatch),
                    from,
                    crate::agent::worker_timeline::mono_now(),
                    crate::agent::worker_timeline::Outcome::Ok,
                    Default::default(),
                );
            }
        }
    }

    fn timings(&self) -> LifecycleTimings {
        LifecycleTimings {
            queue_ms: self.queue.map(duration_ms),
            execution_ms: self.execution.map(duration_ms),
            ..Default::default()
        }
    }
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        if !self.done {
            // Timeline: a dropped (stopped) dispatch must still close its
            // child and its run, so the journal has no phantom event that is
            // still running (design §5.4).
            if self.child_live {
                self.timeline.proc_exit(
                    self.dispatch,
                    self.child,
                    crate::agent::worker_timeline::Outcome::Interrupted,
                    None,
                );
                self.child_live = false;
            }
            self.timeline.end_run(self.dispatch, crate::agent::worker_timeline::Outcome::Interrupted);
            // Never wait here: this Drop runs on a tokio worker, and the
            // writer may sit behind the child's `.timeline.lock` (finding 22).
            self.timeline.request_drain();
            self.clock.stop();
            let timings = self.clock.timings();
            if !timings.is_empty() {
                timings.publish(&self.dir, WORKER_TIMINGS);
            }
            ensure_report(&self.dir, &self.id, AgentState::Stopped, "stopped by parent");
            if let Some(wt) = self.worktree.take() {
                let dir = self.dir.clone();
                let id = self.id.clone();
                let merge = self.merge.clone();
                let round = self.round.take();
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
                let dispatch = self.dispatch;
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn_blocking(move || {
                        finish_worktree_and_record(&dir, &id, &wt, &merge, round.as_ref(), dispatch);
                    });
                } else {
                    // No runtime available (e.g. dropped outside any
                    // tokio context, such as a plain unit test) — fall
                    // back to the old synchronous behavior rather than
                    // silently losing the worktree.
                    finish_worktree_and_record(&dir, &id, &wt, &merge, round.as_ref(), dispatch);
                }
            }
            // Fast: a watched (unisolated) lease runs `git` when dropped.
            if let Some(r) = self.round.take() {
                match tokio::runtime::Handle::try_current() {
                    Ok(handle) if r.watching() => { handle.spawn_blocking(move || drop(r)); }
                    _ => drop(r),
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
fn finish_worktree_and_record(
    dir: &Path, id: &str, wt: &crate::worktree::Worktree, policy: &MergePolicy,
    round: Option<&super::fast_rounds::Lease>, dispatch: crate::agent::worker_timeline::Id,
) -> (crate::worktree::WorktreeOutcome, LifecycleTimings) {
    let opts = policy.options();
    let mut verify: Option<Duration> = None;
    let started = Instant::now();
    // Timeline: the pre-merge verify is measured by the observer, so its
    // span is exact; the rest of this call is the merge bucket (design §1.2
    // `merge` / `verify` around archive publication).
    let timeline = crate::agent::worker_timeline::TimelineWriter::for_dir(dir);
    let ids = crate::agent::worker_timeline::Ids::new().with_dispatch(dispatch);
    let merge_from = crate::agent::worker_timeline::mono_now();
    let mut verified: Option<(u64, u64)> = None;
    let outcome = crate::worktree::finish_with_verify_observer(wt, id, &opts, |elapsed| {
        verify = Some(elapsed);
        let to = crate::agent::worker_timeline::mono_now();
        verified = Some((to.saturating_sub(duration_ms(elapsed)), to));
    });
    let merge_to = crate::agent::worker_timeline::mono_now();
    match verified {
        Some((verify_from, verify_to)) => {
            timeline.complete_span(
                crate::agent::worker_timeline::Phase::Verify,
                ids,
                verify_from,
                verify_to,
                crate::agent::worker_timeline::Outcome::Ok,
                Default::default(),
            );
            // Merge is split around the verify window so the two buckets
            // never overlap (the sweep line gives merge the higher priority,
            // which would otherwise hide verification entirely).
            timeline.complete_span(
                crate::agent::worker_timeline::Phase::Merge,
                ids,
                merge_from,
                verify_from,
                crate::agent::worker_timeline::Outcome::Ok,
                Default::default(),
            );
            timeline.complete_span(
                crate::agent::worker_timeline::Phase::Merge,
                ids,
                verify_to,
                merge_to,
                crate::agent::worker_timeline::Outcome::Ok,
                Default::default(),
            );
        }
        None => timeline.complete_span(
            crate::agent::worker_timeline::Phase::Merge,
            ids,
            merge_from,
            merge_to,
            crate::agent::worker_timeline::Outcome::Ok,
            Default::default(),
        ),
    }
    // Includes Git preparation, lock wait and cleanup, but not verification
    // or any later pending/manual retry.
    let timings = LifecycleTimings {
        merge_ms: Some(duration_ms(started.elapsed().saturating_sub(verify.unwrap_or_default()))),
        premerge_verify_ms: verify.map(duration_ms),
        ..Default::default()
    };
    timings.publish(dir, WORKTREE_TIMINGS);
    record_worktree_outcome(dir, wt, &outcome, round);
    if matches!(outcome, crate::worktree::WorktreeOutcome::Pending { .. }) && !policy.wait.is_zero() {
        spawn_pending_waiter(dir.to_path_buf(), id.to_string(), wt.clone(), policy.clone(), round.map(|r| r.share()));
    }
    (outcome, timings)
}

/// Append the outcome line to `report.md` and set `worktree_outcome:`.
/// A landed merge joins the Fast integration round `round`, if any.
fn record_worktree_outcome(
    dir: &Path, wt: &crate::worktree::Worktree, outcome: &crate::worktree::WorktreeOutcome,
    round: Option<&super::fast_rounds::Lease>,
) {
    // A late retry (the pending waiter and `/agents merge` racing) finds
    // the worktree already gone; never let that bury a landed merge.
    if matches!(outcome, crate::worktree::WorktreeOutcome::Error(_))
        && matches!(recorded_worktree_outcome(dir).as_deref(), Some("merged" | "removed"))
    {
        return;
    }
    if let (Some(round), crate::worktree::WorktreeOutcome::Merged { .. }) = (round, outcome) {
        round.merged(Some(dir));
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
    // Locked read-modify-write + atomic replace: a concurrent
    // `set_agent_state` (or amendment) can no longer be overwritten.
    let _ = crate::agent::brief::update_front_matter(dir, &[("worktree_outcome", outcome.key())]);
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
fn spawn_pending_waiter(
    dir: PathBuf, id: String, wt: crate::worktree::Worktree, policy: MergePolicy,
    round: Option<super::fast_rounds::Lease>,
) {
    let _ = std::thread::Builder::new().name(format!("nanopi-merge-{id}")).spawn(move || {
        let deadline = std::time::Instant::now() + policy.wait;
        let still_pending = || recorded_worktree_outcome(&dir).as_deref() == Some("pending");
        let out = crate::worktree::wait_pending(&wt, &id, &policy.options(), deadline, PENDING_POLL, still_pending);
        let Some(out) = out else { return };
        if !matches!(out, crate::worktree::WorktreeOutcome::Pending { .. }) {
            record_worktree_outcome(&dir, &wt, &out, round.as_ref());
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
        drop(round);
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
pub(crate) fn merge_agent_now(reg: &Arc<AgentRegistry>, id: &str) -> Result<String, String> {
    merge_agent_with(reg, &installed_launch_spec().unwrap_or_default(), id)
}

fn merge_agent_with(reg: &Arc<AgentRegistry>, spec: &ChildLaunchSpec, id: &str) -> Result<String, String> {
    let (dir, wt) = check_mergeable(reg, id)?;
    // Fast: a manual merge is integration activity too; after settling it
    // starts (or joins) a round.
    let round = spec.fast_round(&wt.repo_root, Some(reg));
    let out = crate::worktree::retry(&wt, id, &spec.merge.options());
    record_worktree_outcome(&dir, &wt, &out, round.as_ref());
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
    let task = resolve_brief(&wt, &main, &detail, l.spec.merge.stage_command(l.spec.merge.premerge_command.as_deref()));
    let cfg = AgentConfig::general_purpose();
    // Archived and gitignored under the main tree, but run in the worktree.
    let mut prepared = prepare_routed_run(&l, &cfg, &task, &wt.repo_root, Some(&format!("resolve {id} conflict")), None, None, Some("conflict resolver"), None, None)
        .map_err(|o| o.content)?;
    prepared.command.current_dir(&wt.path);
    if let Some(plan) = prepared.plan.as_mut() { plan.cwd = wt.path.clone(); }
    let fixer = prepared.id.clone();
    let fixer_task = fixer.clone();
    let reg2 = Arc::clone(reg);
    let (id2, policy) = (id.to_string(), l.spec.merge.clone());
    // Fast: the round stays open from the resolver's start to the re-merge.
    let round = l.spec.fast_round(&wt.repo_root, Some(reg));
    let id_for_note = id.to_string();
    let path_display = wt.path.display().to_string();
    handle.spawn(async move {
        let mut round = round;
        let out = spawn_detached(&reg2, prepared).result().await;
        let line = if out.is_error {
            format!("resolver {fixer_task} failed; branch {} kept, not merged", wt.branch)
        } else {
            let (dir, wt2) = (dir.clone(), wt.clone());
            let held = round.take();
            let (line, held) = tokio::task::spawn_blocking(move || {
                let out = crate::worktree::retry(&wt2, &id2, &policy.options());
                record_worktree_outcome(&dir, &wt2, &out, held.as_ref());
                (wt2.report_line(&out), held)
            }).await.unwrap_or_else(|e| (format!("worktree: error — {e}"), None));
            round = held;
            line
        };
        reg2.push_entry(format!("[agent {orig} worktree, after resolve by {fixer_task}] {line}", orig = id_for_note));
        drop(round);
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
/// to return / show. A parent stop supersedes a report left by a prior
/// attempt or a worker that finished while cancellation was being delivered.
fn ensure_report(dir: &Path, id: &str, state: AgentState, error_text: &str) {
    let report = dir.join("report.md");
    if state != AgentState::Stopped && std::fs::metadata(&report).is_ok_and(|m| m.len() > 0) {
        return;
    }
    let ended = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let summary = if error_text.trim().is_empty() {
        "agent ended without a report".to_string()
    } else {
        error_text.to_string()
    };
    let body = render_report(
        dir,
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
    if let Err(e) = write_private(&report, &body) {
        crate::note!("nanopi: debug: ensure_report({}): {e}", report.display());
    }
}

/// Private atomic write (0600 from creation, fsync, rename): never a
/// window where the file is world-readable or half-written.
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    crate::agent::brief::write_private_atomic(path, text)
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
    /// requested. `run_body` finishes it after the child exits.
    worktree: Option<crate::worktree::Worktree>,
    /// The MCP tools this run's agent may call through the parent. Granted
    /// in `run_body`, which both dispatch paths and `send_message`
    /// continuation reach, so there is one place that has to be right.
    mcp: McpAccess,
    continuation: bool,
    /// Fast: this worker's activity in its repo's integration round, from
    /// reservation until its worktree is finished.
    round: Option<super::fast_rounds::Lease>,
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

    fn available(&self) -> bool {
        if self.tools.is_empty() { return true; }
        #[cfg(unix)]
        if let Some(server) = &self.server {
            let names = server.tool_names();
            return server.socket_path().exists() && self.tools.iter().all(|tool| names.contains(tool));
        }
        false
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
    spec: &ChildLaunchSpec, agent: &AgentConfig, cwd: &Path, role: Option<&str>, difficulty: Difficulty, steps: usize,
) -> Result<(Option<ResolvedEndpoint>, RouteRecord), ToolOutput> {
    if let (Some(routing), Some(parent)) = (&spec.routing, &spec.parent) {
        let restriction = crate::config::project_worker_pool(cwd).map_err(soft_error)?;
        let (ep, route) = routing.resolve(parent, difficulty, &agent.name, role, agent.model.as_deref(),
            restriction.as_ref(), |k| std::env::var(k).ok()).map_err(soft_error)?;
        return Ok((Some(ep), route));
    }
    // No worker routing: the worker runs on the parent's model (or the
    // inline/agent-file model), judged by the same frontier rule.
    if let Some(model) = agent.model.as_deref().or(spec.parent.as_ref().map(|p| p.model.as_str())) {
        let max = crate::worker_routing::default_max_difficulty(model);
        if max < difficulty {
            return Err(soft_error(if agent.model.is_some() {
                crate::worker_routing::pinned_difficulty_error(model, max, difficulty, steps)
            } else {
                crate::worker_routing::difficulty_error(difficulty, steps, Some(max))
            }));
        }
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
        source: Some(if agent.model.is_some() { "agent_file" } else { "default" }.into()),
        reason: Some(if agent.model.is_some() { "Agent file pins this model" } else { "Inherited parent endpoint" }.into()),
        decision_id: None,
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
    /// Carried onto every failover route so attempts stay attributable.
    decision_id: Option<String>,
    /// 1-based attempt number of the current route.
    attempt: u32,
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

/// `worker_block` without the provider-health cooldown: a hold that only
/// a wait (not a different route) resolves.
fn hard_block(reg: &AgentRegistry, spec: &ChildLaunchSpec, account: &str, model: &str) -> Option<String> {
    crate::config::disabled_model(&spec.disabled_models, account, model)
        .or_else(|| reg.account_down(account).then(|| "account circuit open".into()))
        .or_else(|| (reg.remaining_tokens(&spec.budget, account, model) == Some(0)).then(|| "budget".into()))
}

/// Same-transcript continuations after a transient provider failure.
const MAX_AUTO_CONTINUES: u32 = 3;
/// Longest cooldown a worker waits out in place before relaunching.
const MAX_COOLDOWN_WAIT_SECS: u64 = 120;
/// Backoff per auto-continue attempt when no cooldown hint exists.
const AUTO_CONTINUE_BACKOFF_SECS: u64 = 15;
/// One "second" of cooldown wait; scaled down so tests run fast.
#[cfg(not(test))]
const WAIT_UNIT: Duration = Duration::from_secs(1);
#[cfg(test)]
const WAIT_UNIT: Duration = Duration::from_millis(1);

/// The `(retry in Ns)` hint of a provider-health block.
fn retry_in_secs(block: &str) -> Option<u64> {
    let i = block.find("(retry in ")? + "(retry in ".len();
    block[i..].split_once("s)")?.0.parse().ok()
}

#[cfg(test)]
pub(crate) fn retry_in_secs_for_test(block: &str) -> Option<u64> { retry_in_secs(block) }

/// A health-only block that a short in-place wait resolves.
fn short_cooldown(reg: &AgentRegistry, spec: &ChildLaunchSpec, account: &str, model: &str) -> Option<u64> {
    if hard_block(reg, spec, account, model).is_some() { return None; }
    let block = spec.health_home.as_deref().and_then(|home| crate::provider::health::snapshot(home).block(account, model))?;
    retry_in_secs(&block).filter(|&s| s <= MAX_COOLDOWN_WAIT_SECS)
}

/// HTTP status / network cause of a failed child, read from the adapter-owned
/// prefix of the child's error string. Never carries provider text.
fn failure_diag(out: &ToolOutput) -> crate::provider::Diagnostic {
    out.metadata.as_ref().and_then(|m| m.get("error")).and_then(Value::as_str)
        .map(crate::provider::Diagnostic::from_error).unwrap_or_default()
}

/// Fixed category text for a transient failure kind (no provider text).
fn transient_category(kind: ErrorKind) -> String {
    match kind {
        ErrorKind::RateLimit => "rate limited",
        ErrorKind::Server => "provider service error",
        ErrorKind::Connect => "connection failed",
        ErrorKind::Network => "response interrupted or timed out",
        ErrorKind::ModelUnavailable => "model unavailable",
        _ => "other",
    }.into()
}

fn now_millis() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn transient(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::RateLimit | ErrorKind::Server | ErrorKind::Connect | ErrorKind::Network | ErrorKind::ModelUnavailable)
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
                self.attempt += 1;
                return Some((ep, RouteRecord {
                    account: Some(m.account), model: Some(m.model), source: Some("fallback".into()), reason: Some(reason.into()),
                    decision_id: self.decision_id.clone(),
                }));
            }
        }
        None
    }

    fn command(&self, endpoint: &ResolvedEndpoint, dir: &Path, cwd: &Path, id: &str, remaining: Option<u64>) -> Command {
        let mut limits = self.spec.limits.clone();
        if let Some(remaining) = remaining {
            limits.token_budget = effective_token_budget(limits.token_budget, Some(remaining));
        }
        let mut command = self.program.command();
        command.args(build_child_args(&limits, dir, &self.tools, Some(endpoint))).current_dir(cwd);
        configure_child_env(&mut command, &self.spec, Some(endpoint), id);
        command.env(crate::agent::worker_events::DIR_ENV, dir);
        command
    }

    fn context_warning(&self, endpoint: &ResolvedEndpoint) -> Option<String> {
        self.needs.context_warning(self.spec.routing.as_ref()?.metadata(&endpoint.account_id, &endpoint.model)?)
    }
}

/// Preserve the brief body/amendments verbatim across a retry. A new
/// transcript prevents replaying failed-attempt context to another account.
fn persist_fallback_route(dir: &Path, route: &RouteRecord, previous: &ResolvedEndpoint) -> std::io::Result<()> {
    let from = crate::worker_routing::model_label(&previous.account_id, &previous.model);
    let record = dir.join(TOOLS_RECORD);
    let mut saved: Option<Value> = None;
    // The brief rewrite (and the tools.json update before it) runs inside
    // `update_front_matter_with`, i.e. under `brief_write_lock`, so the
    // attempt counter is read and written without a racing rewrite.
    let result = crate::agent::brief::update_front_matter_with(dir, |text| {
        let attempt = (crate::agent::brief::front_matter_get(text, "route_attempt")
            .and_then(|n| n.parse::<u32>().ok()).unwrap_or(1) + 1).to_string();
        let mut fields = Vec::new();
        for (key, value) in [("account", route.account.as_deref()), ("model", route.model.as_deref()),
            ("route_source", route.source.as_deref()), ("route_reason", route.reason.as_deref()),
            ("route_previous", Some(from.as_str())), ("route_attempt", Some(attempt.as_str())),
            ("decision_id", route.decision_id.as_deref())] {
            if let Some(value) = value {
                fields.push((key.to_string(), value.to_string()));
            }
        }
        // Validate the front matter before touching tools.json.
        let mut check = text.to_string();
        for (key, value) in &fields {
            check = crate::agent::brief::upsert_front_matter_field(&check, key, value)
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid brief front-matter"))?;
        }
        // Update both records. An interruption between writes leaves them
        // inconsistent, which disk adoption must reject, not guess through.
        let mut data: Value = serde_json::from_slice(&std::fs::read(&record)?)?;
        if !data.is_object() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid dispatch record"));
        }
        let before = data.clone();
        data["account"] = json!(route.account);
        data["model"] = json!(route.model);
        write_private(&record, &serde_json::to_string(&data)?)?;
        saved = Some(before);
        Ok(fields)
    });
    // The brief write failed after tools.json moved: put the record back.
    if let (Err(_), Some(saved)) = (&result, &saved) {
        let _ = write_private(&record, &saved.to_string());
    }
    result
}

fn persist_attempt_cache(dir: &Path, usage: &Value) -> std::io::Result<()> {
    let sample = usage.get("cache_sample").and_then(|v| {
        serde_json::from_value::<crate::event::CacheSample>(v.clone()).ok()
    }).and_then(crate::agent::brief::valid_cache_sample);
    if let Some(sample) = sample {
        let path = dir.join(crate::agent::brief::CACHE_SAMPLE_FILE);
        crate::migration::publish(&path, &serde_json::to_string(&sample)?, true)?;
    }
    Ok(())
}

/// Unlike the general session reader, reject a missing or misplaced
/// header and incomplete records without panicking on an empty file.
fn read_attempt(path: &Path) -> Result<(crate::session::SessionHeader, Vec<crate::session::SessionEntry>), ()> {
    use std::io::{BufRead, BufReader};
    use crate::session::SessionEntry;
    let mut lines = BufReader::new(std::fs::File::open(path).map_err(|_| ())?).lines();
    let parse = |line: std::io::Result<String>| serde_json::from_str::<SessionEntry>(&line.map_err(|_| ())?).map_err(|_| ());
    let SessionEntry::Header { version: 2, id, parent_id, cwd, model, base_url, name, .. } = parse(lines.next().ok_or(())?)? else {
        return Err(());
    };
    let entries = lines.map(parse).collect::<Result<Vec<_>, _>>()?;
    if entries.iter().any(|e| matches!(e, SessionEntry::Header { .. })) { return Err(()); }
    Ok((crate::session::SessionHeader { id, parent_id, cwd: cwd.into(), model, base_url, name }, entries))
}

const REPLAY_BLOCK_FILE: &str = "tool-dispatched";

pub(crate) fn replay_read_only(tool: &str) -> bool {
    matches!(
        tool,
        // `job_output`/`job_wait`/`job_list` only read this agent's own
        // jobs, so replaying a worker that used them changes nothing on
        // disk. `job_start` and `job_cancel` run or kill a command and
        // stay out of this list (design §6.6).
        "read"
            | "grep"
            | "find"
            | "ls"
            | "memory_search"
            | "session_recall"
            | "job_output"
            | "job_wait"
            | "job_list"
    )
}

/// Whether a worker with this allowlist may change files (an empty list
/// is the default tool set, which can).
fn tools_can_write(tools: &[String]) -> bool {
    tools.is_empty() || tools.iter().any(|t| !replay_read_only(&crate::tool::normalize_tool_name(t)))
}

/// Release a Fast round lease off the async executor when dropping it
/// runs `git` (a watched unisolated writer).
async fn release_round(round: Option<super::fast_rounds::Lease>) {
    if let Some(r) = round.filter(super::fast_rounds::Lease::watching) {
        let _ = tokio::task::spawn_blocking(move || drop(r)).await;
    }
}

/// Record before dispatch, independently of best-effort session appends.
pub(crate) fn block_replay(session: &Path) -> std::io::Result<()> {
    let dir = session.parent().ok_or_else(|| std::io::Error::other("missing worker session directory"))?;
    std::fs::OpenOptions::new().write(true).create(true).truncate(false)
        .open(dir.join(REPLAY_BLOCK_FILE))?;
    Ok(())
}

fn replay_check(dir: &Path, ep: &ResolvedEndpoint) -> Result<(), &'static str> {
    use crate::session::SessionEntry;
    match std::fs::symlink_metadata(dir.join(REPLAY_BLOCK_FILE)) {
        Ok(_) => return Err("a potentially side-effecting tool was dispatched"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
        Err(_) => return Err("could not verify worker replay evidence"),
    }
    let path = dir.join("transcript.jsonl");
    let ambiguous = "started attempt transcript is missing, invalid, or ambiguous";
    if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) { return Err(ambiguous); }
    let (header, entries) = read_attempt(&path).map_err(|_| ambiguous)?;
    if header.model != ep.model || header.base_url != ep.base_url { return Err(ambiguous); }
    let mut calls = HashSet::new();
    for entry in &entries {
        match entry {
            SessionEntry::ToolCall { id, tool_name, .. } => {
                if !replay_read_only(tool_name) {
                    return Err("a potentially side-effecting tool was dispatched");
                }
                if !calls.insert(id) { return Err(ambiguous); }
            }
            SessionEntry::ToolResult { tool_call_id, .. } if !calls.remove(tool_call_id) => return Err(ambiguous),
            SessionEntry::ModelChange { .. } => return Err(ambiguous),
            _ => {}
        }
    }
    if !calls.is_empty() { return Err(ambiguous); }
    Ok(())
}

fn archive_first_attempt(dir: &Path, route: &RouteRecord, previous: &ResolvedEndpoint) -> std::io::Result<()> {
    let archive = dir.join("first-attempt");
    std::fs::create_dir(&archive)?;
    // Move files only after the child and its process group are gone.
    // If any move fails, restore files already moved and don't retry.
    let files = ["transcript.jsonl", "report.md", crate::agent::brief::CACHE_SAMPLE_FILE];
    let mut moved = Vec::new();
    let result = (|| {
        for file in files {
            match std::fs::rename(dir.join(file), archive.join(file)) {
                Ok(()) => moved.push(file),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
                Err(e) => return Err(e),
            }
        }
        persist_fallback_route(dir, route, previous)
    })();
    if result.is_err() {
        for file in moved { let _ = std::fs::rename(archive.join(file), dir.join(file)); }
        let _ = std::fs::remove_dir(&archive);
    }
    result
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
    prepare_routed_run(l, agent, task, cwd, label, name, isolation, None, None, None)
}

/// Pick the first usable route from the preference order. Auto tries the
/// decision service's pick first, then the eligible roster in random order.
/// Return the remaining roster for failover.
fn select_profile_worker(
    l: &Launcher, routing: &WorkerRouting, parent: &ResolvedEndpoint, needs: BriefNeeds,
    additional: Option<&crate::config::WorkersSection>,
    decided: Option<String>,
    difficulty: Difficulty,
    steps: usize,
    diagnostics: &mut crate::agent::brief::RouteDiagnostics,
) -> Result<(ResolvedEndpoint, RouteRecord, Vec<WorkerModel>, Option<String>), ToolOutput> {
    let (mut candidates, latency) = routing.rank_with_latency(additional, difficulty);
    if candidates.is_empty() {
        // Nothing in the roster takes this task: say how fine to split.
        let best = routing.highest_difficulty(additional, |m| {
            needs.check(m).is_ok() && worker_block(&l.registry, &l.spec, &m.account, &m.model).is_none()
        });
        return Err(soft_error(crate::worker_routing::difficulty_error(difficulty, steps, best)));
    }
    let auto = routing.preference == Some(crate::config::WorkPreference::Auto);
    let mut decision_pick = false;
    let mut note = None;
    if auto {
        routing.shuffle(&mut candidates);
        if let Some(id) = decided {
            if let Some(i) = candidates.iter().position(|m| m.id == id) {
                let pick = candidates.remove(i);
                candidates.insert(0, pick);
                decision_pick = true;
            } else {
                diagnostics.decision = Some("decision service pick no longer eligible; random fallback".into());
                note = Some("decision fallback: pick is no longer eligible".into());
            }
        }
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
                let (source, reason) = if decision_pick {
                    ("decision", "Decision service chose this model")
                } else {
                    (source, why)
                };
                if let Some(stats) = latency.get(&m.id) {
                    diagnostics.completion_us = stats.mean_complete_us().map(|us| us.round() as u64);
                    diagnostics.completion_samples = diagnostics.completion_us.map(|_| stats.complete_count());
                }
                let route = RouteRecord { account: Some(m.account.clone()), model: Some(m.model.clone()),
                    source: Some(source.into()), reason: Some(reason.into()), decision_id: None };
                let fallbacks = remaining.filter(|next| routing.may_fallback(m, next)).cloned().collect();
                return Ok((ep, route, fallbacks, note));
            }
            Err(e) => {
                if decision_pick {
                    decision_pick = false;
                    diagnostics.decision = Some("decision service pick unavailable; random fallback".into());
                    note = Some(format!("decision fallback: {e}"));
                }
                unavailable.get_or_insert(e);
            }
        }
    }
    Err(soft_error(unavailable.unwrap_or_else(|| "No worker models in the active profile/project pool".into())))
}

/// The task difficulty and step count of a dispatch: from its plan, else
/// (internal dispatches without a plan) easy.
fn dispatch_difficulty(plan: Option<&crate::agent::brief::DispatchPlan>) -> (Difficulty, usize) {
    plan.map_or((Difficulty::Easy, 0), |p| (p.difficulty(), p.steps.len()))
}

#[allow(clippy::too_many_arguments)]
fn prepare_routed_run(
    l: &Launcher, agent: &AgentConfig, task: &str, cwd: &Path, label: Option<&str>,
    name: Option<&str>, isolation: Option<&str>, role: Option<&str>,
    decided: Option<DecisionRun>, dispatch_plan: Option<&crate::agent::brief::DispatchPlan>,
) -> Result<PreparedRun, ToolOutput> {
    let reg = &*l.registry;
    let tools = agent.tools.clone().unwrap_or_default();
    let (difficulty, steps) = dispatch_difficulty(dispatch_plan);
    let mut plan = None;
    let mut route_note = None;
    // The SystemOne decision that drove this route, kept for the local record.
    let mut dispatched: Option<(crate::decision::Decision, Option<String>)> = None;
    let mut diagnostics = crate::agent::brief::RouteDiagnostics {
        policy: Some("inherited"), ..Default::default()
    };
    let (endpoint, route) = if let (Some(routing), Some(parent)) = (&l.spec.routing, &l.spec.parent) {
        let additional = crate::config::project_worker_pool(cwd).map_err(soft_error)?;
        let needs = BriefNeeds::new(task, if agent.system_prompt.trim().is_empty() { &agent.description } else { &agent.system_prompt });
        diagnostics.policy = Some(routing.preference.map_or("Fixed", |p| p.label()));
        // This count describes the effective roster after capability and
        // dispatch guards, not a credential probe on every account.
        let health = l.spec.health_home.as_deref().map(crate::provider::health::snapshot);
        diagnostics.eligible = Some(routing.models.iter().filter(|m| {
            routing.allows(m, additional.as_ref()) && needs.check(m).is_ok()
                && crate::config::disabled_model(&l.spec.disabled_models, &m.account, &m.model).is_none()
                && !reg.account_down(&m.account)
                && health.as_ref().is_none_or(|h| h.block(&m.account, &m.model).is_none())
                && reg.remaining_tokens(&l.spec.budget, &m.account, &m.model) != Some(0)
        }).count());
        let pinned = routing.pinned(&agent.name, role, agent.model.as_deref());
        if routing.preference == Some(crate::config::WorkPreference::Auto) {
            diagnostics.decision = Some(match &decided {
                Some(d) => d.status.clone(),
                None if pinned => "skipped: pinned model".into(),
                None => "skipped: direct dispatch; random".into(),
            });
        }
        let (pick, decision) = match decided {
            Some(d) => {
                diagnostics.escalated_from = d.escalated_from().map(str::to_owned);
                (d.pick, d.decision)
            }
            None => (None, None),
        };
        if routing.preference.is_some() && !pinned {
            let (ep, mut route, mut fallbacks, note) = select_profile_worker(l, routing, parent, needs, additional.as_ref(), pick, difficulty, steps, &mut diagnostics)?;
            route_note = note;
            if let Some(d) = &decision {
                dispatched = Some((d.clone(), routing.decision.as_ref().and_then(|c| crate::feedback::service_host(&c.base_url))));
                if route.source.as_deref() == Some("decision") {
                    route.reason = Some(d.route_reason());
                }
                route.decision_id = d.decision_id.clone();
                apply_ladder(&mut fallbacks, &d.fallback_ladder);
            }
            if route.source.as_deref() != Some("decision") { diagnostics.escalated_from = None; }
            plan = Some(WorkerPlan { spec: l.spec.clone(), program: l.program.clone(), cwd: cwd.into(), tools: tools.clone(), needs, fallbacks,
                decision_id: route.decision_id.clone(), attempt: 1 });
            (Some(ep), route)
        } else {
            let (model, mut route) = routing.select(difficulty, &agent.name, role, agent.model.as_deref(), additional.as_ref()).map_err(soft_error)?;
            needs.check(model).map_err(soft_error)?;
            let mut fallbacks = if agent.model.is_some() {
                Vec::new()
            } else {
                routing.fallbacks(model, additional.as_ref())
            };
            if let Some(i) = fallbacks.iter().position(|m| m.id == model.id) {
                fallbacks.drain(..=i);
            }
            let mut seen = HashSet::from([model.id.as_str()]);
            let mut worker = WorkerPlan {
                spec: l.spec.clone(), program: l.program.clone(), cwd: cwd.into(), tools: tools.clone(), needs,
                fallbacks: fallbacks.into_iter()
                    .filter(|m| m.max_difficulty >= difficulty && seen.insert(m.id.as_str()))
                    .cloned().collect(),
                decision_id: None, attempt: 1,
            };
            let selected = if let Some(block) = worker_block(reg, &l.spec, &model.account, &model.model) {
                let note = blocked_route_note(&block);
                let selected = worker.fallback(reg, &note).ok_or_else(|| soft_error(format!("Cannot start {}: {block}; no eligible fallback", model.id)))?;
                route_note = Some(note);
                selected
            } else {
                let ep = routing.endpoint(parent, model, |k| std::env::var(k).ok()).map_err(soft_error)?;
                route.reason = Some(match route.source.as_deref() {
                    Some("override") => "Configured override pins this model",
                    Some("agent_file") => "Agent file pins this model",
                    _ => "Configured or inherited worker default",
                }.into());
                (ep, route)
            };
            plan = Some(worker);
            (Some(selected.0), selected.1)
        }
    } else {
        let resolved = resolve_worker_model(&l.spec, agent, cwd, role, difficulty, steps)?;
        if let Some(ep) = &resolved.0 {
            if let Some(block) = worker_block(reg, &l.spec, &ep.account_id, &ep.model) {
                return Err(soft_error(format!("Cannot start worker: {block}")));
            }
        }
        diagnostics.eligible = Some(usize::from(resolved.0.is_some()));
        resolved
    };
    let isolation_root = if isolation == Some("worktree") {
        Some(crate::worktree::detect(cwd).ok_or_else(|| soft_error(format!(
            "Worktree isolation requested but Git is unavailable or {} is not in a Git working tree; agent not dispatched",
            cwd.display()
        )))?)
    } else {
        None
    };
    // D-07: register .nanopi/agents/ in the project .gitignore before the
    // first archive directory is created, once per cwd per process.
    ensure_gitignore_once(cwd);
    // D-03: agent dir exists before spawn; max_live enforced here.
    let (id, dir) = reg
        .reserve(&crate::paths::project_agents_dir(cwd))
        .map_err(|e| soft_error(format!("Cannot start agent {:?}: {e}", agent.name)))?;
    // Fast: a queued or running worker keeps its repo's round open; an
    // unisolated writer is watched for direct edits to the main tree.
    let round = l.spec.fast_round_check().and_then(|check| {
        let repo = isolation_root.clone().or_else(|| crate::worktree::detect(cwd))?;
        let lease = super::fast_rounds::Lease::begin(&repo, check, Some(&l.registry).cloned());
        Some(if isolation_root.is_none() && tools_can_write(&tools) { lease.watch_tree(&dir) } else { lease })
    });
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

    // The worktree path uses only the registry run id and reserved agent id.
    let worktree = match isolation_root {
        Some(root) => match crate::worktree::create(&root, reg.run_id(), &id) {
            Ok(wt) => Some(wt),
            Err(e) => {
                let reason = format!("Worktree isolation requested but creation failed; agent not dispatched: {e}");
                ensure_report(&dir, &id, AgentState::Failed, &reason);
                reg.set_state(&id, AgentState::Failed);
                return Err(soft_error(reason));
            }
        },
        None => None,
    };
    let child_cwd = worktree.as_ref().map_or(cwd, |wt| wt.path.as_path());

    let started = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let brief = render_brief_with_meta(
        &BriefSpec {
            task: crate::agent::system_prompt::with_worker_verification(
                task, l.spec.routing.as_ref().and_then(|r| r.preference),
            ),
            role,
            tools: tools.clone(),
            model: route.model.clone(),
            plan: dispatch_plan.cloned(),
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
            route: route.clone(),
        },
    );
    let brief = diagnostics.insert(&brief).unwrap_or(brief);
    // The task's difficulty follows from its plan's step count; task
    // feedback reads it from here (`difficulty_prior`).
    let brief = match dispatch_plan {
        Some(_) => crate::agent::brief::upsert_front_matter_field(&brief, "difficulty", difficulty.as_str()).unwrap_or(brief),
        None => brief,
    };
    if let Err(e) = write_private(&dir.join("brief.md"), &brief) {
        ensure_report(&dir, &id, AgentState::Failed, &format!("cannot write brief: {e}"));
        reg.set_state(&id, AgentState::Failed);
        return Err(failed_output(&format!("cannot write brief: {e}"), ""));
    }
    // Machine-readable copy of the orchestrator's plan (steps + estimate),
    // read by the worker (progress steps) and the panel (estimate vs
    // actual). Written only when a plan was supplied; never rewritten by
    // the worker, and kept across continuations (same directory).
    if let Some(dp) = dispatch_plan {
        if let Err(e) = crate::agent::brief::write_plan(&dir, dp) {
            crate::note!("nanopi: debug: cannot write plan.json ({}): {e}", dir.display());
        }
    }
    if let Some((d, service_host)) = dispatched {
        record_decision_attempt(&dir, route.decision_id.as_deref(), plan.as_ref().map_or(1, |p| p.attempt), &route,
            DecisionPhase::Dispatch { decision: d, service_host, session_id: None });
    }
    if let Some(run_dir) = dir.parent() {
        if let Err(e) = archive::regenerate_index(run_dir) {
            crate::note!("nanopi: debug: regenerate_index({}): {e}", run_dir.display());
        }
    }

    let mcp = McpAccess::for_tools(&tools);
    // Record original privileges and isolation for same-process continuation.
    reg.record_agent_tools(&id, tools.clone());
    reg.record_original_worktree(&id, worktree.clone());
    if let Err(e) = persist_tools(&dir, &tools, endpoint.as_ref()) {
        // Not fatal to this run; disk adoption requires a complete record.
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
    command.env(crate::agent::worker_events::DIR_ENV, &dir);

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
        mcp,
        continuation: false,
        round,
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
        mcp,
        continuation,
        round,
    } = prepared;
    // Timeline: this dispatch's journal, its `run_start` and the random
    // identity the child process will adopt (handed over as `PROC_ENV`), so
    // `proc_start` / `proc_exit` and the child's own lines share one key
    // (design §1.2).
    let timeline = crate::agent::worker_timeline::TimelineWriter::for_dir(dir.clone());
    let dispatch = timeline.begin_run();
    // Replaced at the top of every attempt below; this value is only the
    // guard's placeholder until the first attempt starts.
    let mut child = crate::agent::worker_timeline::Id::random();
    let mut clock = WorkerClock::default();
    clock.timeline = Some((timeline.clone(), dispatch));
    let mut sg = StateGuard {
        reg,
        id: id.clone(),
        dir: dir.clone(),
        done: false,
        worktree: if continuation { None } else { worktree.clone() },
        merge: policy.merge.clone(),
        clock,
        round,
        timeline: timeline.clone(),
        dispatch,
        child,
        child_live: false,
    };

    let mut command = Some(command);
    let mut plan = plan;
    let child_cwd = worktree.as_ref().map(|w| w.path.as_path());
    let mut retried = false;
    let mut last_failure = None;
    let mut switched = false;
    // Set after an in-place wait: relaunch the same transcript, ignoring a
    // provider-health hold the wait already covered.
    let mut resuming = false;
    let mut auto_continues = 0u32;
    let mut notes = route_note.into_iter().collect::<Vec<_>>();
    let mut out = loop {
        // Design §1.2: every start gets a fresh random `proc` (an
        // auto-continue / retry "changes `proc`"), so attempt 2 never pairs
        // with attempt 1's `proc_exit`, span ids or clock shift.
        child = crate::agent::worker_timeline::Id::random();
        sg.child = child;
        let account_limit = endpoint.as_ref().and_then(|ep| {
            policy.account_limits.get(&ep.account_id).map(|&n| (ep.account_id.as_str(), n))
        });
        let frontier_limit = endpoint.as_ref().filter(|ep| crate::models::is_frontier(&ep.model))
            .and(policy.budget.max_frontier_parallel);
        sg.clock.start(WorkerPhase::Queue);
        let permits = reg.acquire_worker(account_limit, frontier_limit).await;
        sg.clock.stop();
        if reg.is_closed() { break failed_output("worker registry is shutting down", ""); }
        let mut remaining = None;
        if let Some(ep) = &endpoint {
            remaining = reg.remaining_tokens(&policy.budget, &ep.account_id, &ep.model);
            let block = if resuming { hard_block(reg, &policy, &ep.account_id, &ep.model) }
                else { worker_block(reg, &policy, &ep.account_id, &ep.model) };
            if let Some(block) = block {
                drop(permits);
                if continuation && !resuming {
                    if let Some(secs) = short_cooldown(reg, &policy, &ep.account_id, &ep.model) {
                        notes.push(format!("continuation waited {secs}s: original model cooling down"));
                        // Timeline: a real supervisor-side cool-down is a
                        // `retry_wait` span (design §1.2), so the strip and
                        // the reducer see the wait as planned time.
                        let cooldown = timeline.span(
                            crate::agent::worker_timeline::Phase::RetryWait,
                            crate::agent::worker_timeline::Ids::new().with_dispatch(dispatch),
                            None,
                        );
                        tokio::time::sleep(WAIT_UNIT * u32::try_from(secs).unwrap_or(u32::MAX)).await;
                        cooldown.end(
                            crate::agent::worker_timeline::Outcome::Ok,
                            crate::agent::worker_timeline::Fields::wait(secs.saturating_mul(1000)),
                        );
                        resuming = true;
                        continue;
                    }
                }
                let note = blocked_route_note(&block);
                if !retried {
                    if let Some((next, route)) = plan.as_mut().and_then(|p| p.fallback(reg, &note)) {
                        if persist_fallback_route(&dir, &route, ep).is_ok() {
                            if let Some(p) = &plan {
                                record_decision_attempt(&dir, route.decision_id.as_deref(), p.attempt, &route,
                                    DecisionPhase::Failover { from: crate::worker_routing::model_label(&ep.account_id, &ep.model), failure: block_failure_kind(&block).into(), latency_ms: None });
                            }
                            reg.record_route(&id, route, true);
                            notes.push(note.into());
                            endpoint = Some(next);
                            switched = true;
                            continue;
                        }
                    }
                }
                notes.push(if continuation { format!("continuation not started: original route blocked ({block})") }
                    else { format!("worker not started: {block}; no eligible fallback") });
                break last_failure.unwrap_or_else(|| failed_output(&format!("worker not started: {block}"), ""));
            }
        }
        if let (Some(plan), Some(ep)) = (&plan, &endpoint) {
            if continuation || switched || resuming || effective_token_budget(policy.limits.token_budget, remaining) != policy.limits.token_budget {
                command = Some(plan.command(ep, &dir, child_cwd.unwrap_or(&plan.cwd), &id, remaining));
            }
            if let Some(warning) = plan.context_warning(ep) {
                notes.push(format!("Warning: {warning}"));
            }
        }
        if continuation {
            if !mcp.available() {
                break failed_output("continuation not started: original MCP grants are unavailable", "");
            }
            if let Some(wt) = &worktree {
                match crate::worktree::reopen(wt) {
                    Ok(reopened) => sg.worktree = Some(reopened),
                    Err(_) => break failed_output("continuation not started: original worktree no longer available", ""),
                }
            }
        }
        // A continuation reuses the directory, but its usage belongs only to
        // this process. Never carry a prior sample into an unreported attempt.
        if let Err(e) = std::fs::remove_file(dir.join(crate::agent::brief::CACHE_SAMPLE_FILE)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                crate::note!("nanopi: cannot clear prior worker cache sample: {e}");
            }
        }
        let Some(mut cmd) = command.take() else { unreachable!("each attempt has a command") };
        // The child adopts this identity, so its lines land in this dispatch
        // and its `proc_exit` pairs with the `proc_start` below.
        cmd.env(crate::agent::worker_timeline::PROC_ENV, child.to_hex());
        cmd.env(crate::agent::worker_timeline::DISPATCH_ENV, dispatch.to_hex());
        reg.set_state(&id, AgentState::Running);
        // A fresh route starts a new attempt; a same-route restart after an
        // absorbed failure resumes the streak (readers clear it on success).
        let kind = if resuming { crate::agent::worker_events::Kind::Resume } else { crate::agent::worker_events::Kind::AttemptStart };
        let _ = crate::agent::worker_events::append(&dir, &crate::agent::worker_events::Event { diag: Default::default(),
            at: now_millis(), kind, category: None, count: None, wait_secs: None, attempt: plan.as_ref().map(|p| p.attempt),
        });
        // No grant while queued. Revoke it before any retry or terminal state.
        let grant = McpGrant::acquire(&mcp, &id);
        // Timeline: the child process boundary and the `startup` window
        // (spawn → handshake). `boot` from the child ends the same phase in
        // the child's own stream; the supervisor only knows the handshake.
        let attempt_no = plan.as_ref().map_or(1, |p| p.attempt);
        timeline.proc_start(dispatch, child, attempt_no, auto_continues);
        sg.child_live = true;
        let startup_from = crate::agent::worker_timeline::mono_now();
        sg.clock.start(WorkerPhase::Execution);
        let startup_writer = timeline.clone();
        let mut out = spawn_and_collect_with(cmd, timeout, |pid| {
            reg.set_pid(&id, pid);
            grant.bind(pid);
            startup_writer.complete_span(
                crate::agent::worker_timeline::Phase::Startup,
                crate::agent::worker_timeline::Ids::new().with_dispatch(dispatch),
                startup_from,
                crate::agent::worker_timeline::mono_now(),
                crate::agent::worker_timeline::Outcome::Ok,
                Default::default(),
            );
        }).await;
        super::agent_ctl::clear_pause_control(reg, &id, &dir);
        sg.clock.stop();
        drop(grant);
        // Timeline: the child is gone. A failed child is `error`; a
        // successful one is `ok` (the exit code is only known as a number
        // when the envelope reports one, so it stays unknown otherwise).
        let child_outcome = match out.metadata.as_ref().and_then(|m| m.get("status")).and_then(|v| v.as_str()) {
            Some("completed") => crate::agent::worker_timeline::Outcome::Ok,
            Some("limit_reached") => crate::agent::worker_timeline::Outcome::Ok,
            _ => crate::agent::worker_timeline::Outcome::Error,
        };
        timeline.proc_exit(dispatch, child, child_outcome, None);
        sg.child_live = false;
        let kind = out.metadata.as_ref().filter(|m| m["status"] == "failed")
            .and_then(|m| serde_json::from_value::<ErrorKind>(m["error_kind"].clone()).ok())
            .unwrap_or(ErrorKind::Other);
        if let Some(ep) = &endpoint {
            out.content = redact(&out.content, ep);
            if out.is_error {
                // A failed child's text can echo provider URLs or tokens the
                // two literal replacements above do not know about.
                out.content = out.content.lines().map(crate::provider::scrub_error_text).collect::<Vec<_>>().join("\n");
            }
            if let Some(meta) = &mut out.metadata {
                if meta.get("usage").is_some_and(Value::is_object) {
                    reg.record_worker_usage(&ep.account_id, &ep.model, &meta["usage"]);
                }
                // Attribute usage and policy events to the launched route,
                // not to identifiers echoed by a child process.
                meta["account"] = json!(ep.account_id);
                meta["model"] = json!(ep.model);
                for key in ["stderr_tail", "error"] {
                    if let Some(text) = meta[key].as_str() { meta[key] = json!(crate::provider::scrub_error_text(&redact(text, ep))); }
                }
            }
            if kind == ErrorKind::Auth && policy.health_home.as_deref().is_none_or(|home| {
                crate::provider::health::snapshot(home).block(&ep.account_id, &ep.model).is_none()
            }) {
                reg.trip_account(&ep.account_id);
                notes.push(format!("account {} circuit opened for 10 minutes", ep.account_id));
            }
        }
        if let Some(usage) = out.metadata.as_ref().and_then(|m| m.get("usage")) {
            if let Err(e) = persist_attempt_cache(&dir, usage) {
                crate::note!("nanopi: cannot persist worker cache sample: {e}");
            }
        }
        // Publish usage/circuit state before waking any queued child.
        drop(permits);
        resuming = false;
        if let (Some(plan), Some(ep)) = (plan.as_mut(), endpoint.as_ref()) {
            if transient(kind) && auto_continues < MAX_AUTO_CONTINUES && replay_check(&dir, ep).is_err() {
                // Work already happened, so a replay elsewhere is unsafe:
                // continue the same transcript on the same model instead.
                auto_continues += 1;
                let kind_name = serde_json::to_value(kind).ok().and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_else(|| "other".into());
                let label = crate::worker_routing::model_label(&ep.account_id, &ep.model);
                let brief_path = dir.join("brief.md");
                let text = format!("The previous model request failed ({kind_name}). Continue the task from where you left off; do not redo finished steps.");
                // Numbering and append happen under one brief lock hold.
                if let Err(e) = crate::agent::brief::append_next_amendment(&brief_path, &text) {
                    notes.push(format!("auto-continue skipped: cannot amend brief ({})", e.kind()));
                    break out;
                }
                let hinted = policy.health_home.as_deref()
                    .and_then(|home| crate::provider::health::snapshot(home).block(&ep.account_id, &ep.model))
                    .and_then(|b| retry_in_secs(&b));
                let secs = hinted.unwrap_or(AUTO_CONTINUE_BACKOFF_SECS * u64::from(auto_continues))
                    .min(MAX_COOLDOWN_WAIT_SECS).min(timeout.as_secs());
                let note = format!("auto-continue {auto_continues}/{MAX_AUTO_CONTINUES}: provider {kind_name} on {label} → {label}");
                crate::diagnostics::emit_detail(
                    crate::diagnostics::Metric::AutoContinue,
                    crate::diagnostics::Label::None,
                    crate::diagnostics::Numbers { attempt: Some(u64::from(auto_continues)), items: Some(secs), ..Default::default() },
                    || crate::diagnostics::Detail::default().reason(&note).model(&ep.model).account(&ep.account_id),
                );
                // Best effort: telemetry never fails the worker.
                let attempt_no = plan.attempt;
                let category = crate::agent::worker_events::sanitize_category(&transient_category(kind));
                let _ = crate::agent::worker_events::append(&dir, &crate::agent::worker_events::Event { diag: failure_diag(&out),
                    at: now_millis(), kind: crate::agent::worker_events::Kind::ProviderFailure,
                    category: Some(category), count: Some(auto_continues), wait_secs: None, attempt: Some(attempt_no),
                });
                let _ = crate::agent::worker_events::append(&dir, &crate::agent::worker_events::Event { diag: Default::default(),
                    at: now_millis(), kind: crate::agent::worker_events::Kind::AutoContinue,
                    category: None, count: Some(auto_continues), wait_secs: Some(secs), attempt: Some(attempt_no),
                });
                plan.attempt += 1;
                let route = RouteRecord {
                    account: Some(ep.account_id.clone()), model: Some(ep.model.clone()),
                    source: Some("auto-continue".into()), reason: Some(note.clone()), decision_id: plan.decision_id.clone(),
                };
                record_decision_attempt(&dir, route.decision_id.as_deref(), plan.attempt, &route,
                    DecisionPhase::Failover { from: label.clone(), failure: kind_name, latency_ms: None });
                // The process is gone; stop must not target a reused pid.
                reg.clear_pid(&id);
                notes.push(if secs > 0 { format!("{note} after {secs}s wait") } else { note });
                last_failure = Some(out);
                // The failed child report is no longer this dispatch's final
                // report. Keep it separately so a crash on restart cannot
                // make the supervisor reuse stale state or progress.
                archive_attempt_report(&dir, "auto-continued");
                // Timeline: the continuation cooldown (design §1.2,
                // `retry_wait` in the supervisor's scope). It carries the
                // continuation it leads to, so the strip shows the real count.
                let cooldown = timeline.span(
                    crate::agent::worker_timeline::Phase::RetryWait,
                    crate::agent::worker_timeline::Ids { cont: Some(auto_continues), ..Default::default() }.with_dispatch(dispatch),
                    None,
                );
                tokio::time::sleep(WAIT_UNIT * u32::try_from(secs).unwrap_or(u32::MAX)).await;
                cooldown.end(
                    crate::agent::worker_timeline::Outcome::Ok,
                    crate::agent::worker_timeline::Fields::wait(secs.saturating_mul(1000)),
                );
                if reg.is_closed() { break failed_output("worker registry is shutting down", ""); }
                resuming = true;
                continue;
            }
        }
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
        if let Err(reason) = replay_check(&dir, ep) {
            notes.push(format!("fallback skipped: {reason}"));
            break out;
        }
        if let Err(e) = archive_first_attempt(&dir, &route, ep) {
            notes.push(format!("fallback skipped: unable to preserve first attempt ({})", e.kind()));
            break out;
        }
        record_decision_attempt(&dir, route.decision_id.as_deref(), plan.attempt, &route,
            DecisionPhase::Failover { from: crate::worker_routing::model_label(&ep.account_id, &ep.model), failure: kind.as_str().unwrap_or("other").into(), latency_ms: None });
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

    let mut timings = std::mem::take(&mut sg.clock).timings();
    timings.publish(&dir, WORKER_TIMINGS);
    // A terminal provider failure: the attempt ended without continuation.
    // Only a fixed category is recorded, never the provider's text.
    if out.metadata.as_ref().and_then(|m| m.get("status")).and_then(|v| v.as_str()) == Some("failed") {
        if let Some(kind) = out.metadata.as_ref().and_then(|m| serde_json::from_value::<ErrorKind>(m["error_kind"].clone()).ok()) {
            if transient(kind) {
                let _ = crate::agent::worker_events::append(&dir, &crate::agent::worker_events::Event { diag: failure_diag(&out),
                    at: now_millis(), kind: crate::agent::worker_events::Kind::ProviderFailure,
                    category: Some(crate::agent::worker_events::sanitize_category(&transient_category(kind))),
                    count: Some(auto_continues), wait_secs: None, attempt: plan.as_ref().map(|p| p.attempt),
                });
            }
        }
    }
    if out.metadata.as_ref().and_then(|m| m.get("status")).and_then(|v| v.as_str()) == Some("completed") && auto_continues > 0 {
        let _ = crate::agent::worker_events::append(&dir, &crate::agent::worker_events::Event { diag: Default::default(),
            at: now_millis(), kind: crate::agent::worker_events::Kind::Recovered,
            category: None, count: Some(auto_continues), wait_secs: None, attempt: plan.as_ref().map(|p| p.attempt),
        });
    }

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
    let repo_root = worktree.as_ref().map(|wt| wt.repo_root.clone());
    if let Some(wt) = sg.worktree.take() {
        let dir2 = dir.clone();
        let id2 = id.clone();
        let merge = policy.merge.clone();
        let round = sg.round.take();
        if let Ok(((outcome, worktree_timings), round)) = tokio::task::spawn_blocking(move || {
            (finish_worktree_and_record(&dir2, &id2, &wt, &merge, round.as_ref(), dispatch), round)
        }).await {
            sg.round = round;
            worktree_outcome = Some(outcome);
            timings.merge_ms = worktree_timings.merge_ms;
            timings.premerge_verify_ms = worktree_timings.premerge_verify_ms;
        }
    }

    // Local decision history, after the worktree so the verify outcome is known.
    if let Some(entry) = reg.snapshot().into_iter().find(|e| e.id == id) {
        // The brief holds the attempt that actually ran: a continuation starts
        // a fresh plan at 1, so the in-memory counter can be behind.
        let attempt = attempt_from_brief(&dir).or(plan.as_ref().map(|p| p.attempt)).unwrap_or(1);
        let verify = worktree_outcome.as_ref().map(|o| o.key().to_owned());
        record_decision_attempt(&dir, entry.route.decision_id.as_deref(), attempt, &entry.route,
            DecisionPhase::Finished { state, verify, latency_ms: None });
    }
    // Background review (hidden pipeline); best effort, never fails the run.
    crate::review_pipeline::enqueue_finished(&dir, &id, timings.execution_ms.map(|ms| ms / 1000));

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
        if !timings.is_empty() {
            m["timings"] = json!(timings);
        }
        if let Some(o) = &worktree_outcome {
            m["worktree_outcome"] = json!(o.key());
            if let Some(root) = &repo_root {
                m["worktree_repo"] = json!(root);
            }
        }
    }
    // M5: a worktree that failed verification is not merged; say so up
    // front so the orchestrator cannot mistake the run for a landed change.
    if let Some(o @ crate::worktree::WorktreeOutcome::VerifyFailed { branch, .. }) = &worktree_outcome {
        notes.push(format!("verify_failed: {branch} was NOT merged ({})", o.key()));
    }
    if !notes.is_empty() {
        out.content = format!("{}\n\n{}", notes.join("\n"), out.content);
        if let Some(m) = out.metadata.as_mut() { m["route_notes"] = json!(notes); }
    }

    reg.set_state(&id, state);
    sg.done = true;
    // Timeline: the dispatch reached its terminal state (design §1.2
    // `run_end`), then drain so the post-run Timeline tab reads every line
    // this dispatch wrote.
    timeline.end_run(
        dispatch,
        match state {
            AgentState::Completed => crate::agent::worker_timeline::Outcome::Ok,
            AgentState::LimitReached => crate::agent::worker_timeline::Outcome::Ok,
            _ => crate::agent::worker_timeline::Outcome::Error,
        },
    );
    // The wait runs on the blocking pool, not on this tokio worker (finding 22).
    let _drained = timeline.flush_async().await;
    // Fast: the worker has settled; this may close its repo's round.
    release_round(sg.round.take()).await;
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
                // on drop too). If cancellation won before the first poll,
                // there is no guard to publish a report or state.
                if !dir_task.join("report.md").exists() {
                    ensure_report(&dir_task, &id_task, AgentState::Stopped, "stopped by parent");
                    reg_task.set_state(&id_task, AgentState::Stopped);
                }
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

/// Parent-written dispatch record, separate from the lossy brief.
const TOOLS_RECORD: &str = "tools.json";

fn persist_tools(dir: &Path, tools: &[String], endpoint: Option<&ResolvedEndpoint>) -> std::io::Result<()> {
    write_private(&dir.join(TOOLS_RECORD), &json!({
        "tools": tools,
        "account": endpoint.map(|ep| &ep.account_id),
        "model": endpoint.map(|ep| &ep.model),
    }).to_string())
}

/// An adopted worker's allowlist must agree with the complete original
/// record. Neither file is a source of MCP authority.
fn recover_tools(record: &Value, brief_tools: &str) -> Option<Vec<String>> {
    let tools: Vec<String> = serde_json::from_value(record.get("tools")?.clone()).ok()?;
    let rendered = if tools.is_empty() { "(all)".into() } else { tools.join(", ") };
    (rendered == brief_tools).then_some(tools)
}

/// Continue only the recorded route and privileges. In particular, never
/// call the fresh route selector with an existing transcript.
pub(crate) fn prepare_continue(l: &Launcher, id: &str, dir: &Path, _cwd: &Path) -> Result<PreparedRun, String> {
    prepare_continue_with_channel(l, id, dir, #[cfg(unix)] crate::mcp::ipc::global())
}

fn prepare_continue_with_channel(
    l: &Launcher, id: &str, dir: &Path,
    #[cfg(unix)] server: Option<Arc<crate::mcp::ipc::IpcServer>>,
) -> Result<PreparedRun, String> {
    let error = |why: &str| format!("Cannot continue agent {id}: {why}");
    let original = dir.ancestors().nth(4).filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| error("original project directory unavailable"))?;
    let original = original.canonicalize().map_err(|_| error("original project directory unavailable"))?;
    let original = original.as_path();
    let brief = std::fs::read_to_string(dir.join("brief.md")).map_err(|_| error("original brief unavailable"))?;
    if brief.lines().next() != Some("---") || !brief.lines().skip(1).any(|line| line == "---") {
        return Err(error("invalid original brief"));
    }
    let fields = crate::agent::brief::parse_front_matter(&brief);
    let get = |key: &str| -> Result<Option<&str>, String> {
        let mut values = fields.iter().filter(|(k, _)| k == key).map(|(_, v)| v.as_str());
        let first = values.next();
        if values.next().is_some() { return Err(error("ambiguous original dispatch record")); }
        Ok(first)
    };
    if get("id")? != Some(id) || get("parent")? != Some(l.registry.run_id()) {
        return Err(error("original dispatch record does not match this agent and run"));
    }
    let live_tools = l.registry.recorded_agent_tools(id);
    let entry = l.registry.snapshot().into_iter().find(|e| e.id == id && e.dir == dir);
    let route = entry.as_ref().map(|e| &e.route);
    let (account, model) = if live_tools.is_some() {
        (route.and_then(|r| r.account.as_deref()), route.and_then(|r| r.model.as_deref()))
    } else {
        (get("account")?, get("model")?)
    };
    let (Some(account), Some(model)) = (account.filter(|s| !s.is_empty()), model.filter(|s| !s.is_empty() && *s != "(inherit)")) else {
        return Err(error("original account/model not recorded"));
    };
    let parent = l.spec.parent.as_ref().ok_or_else(|| error("no active worker endpoint"))?;
    let restriction = crate::config::project_worker_pool(original)?;
    let endpoint = if let Some(routing) = &l.spec.routing {
        routing.resume(parent, account, model, restriction.as_ref(), |k| std::env::var(k).ok())
            .map_err(|_| error("original account/model is not available in the active pool"))?
    } else if parent.account_id == account && parent.model == model
        && restriction.as_ref().is_none_or(|r| r.allows_model(account, model, &parent.account_id)) {
        parent.clone()
    } else {
        return Err(error("original account/model is not the active endpoint"));
    };
    if let Some(block) = worker_block(&l.registry, &l.spec, account, model) {
        // A short provider cooldown is waited out by `run_body`.
        if short_cooldown(&l.registry, &l.spec, account, model).is_none() {
            return Err(error(&format!("original route blocked: {block}")));
        }
    }
    let tools = match live_tools {
        Some(ref tools) => tools.clone(),
        None => {
            let record: Value = std::fs::read(dir.join(TOOLS_RECORD)).ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .ok_or_else(|| error("original tool privileges cannot be confirmed"))?;
            let tools = recover_tools(&record, get("tools")?.unwrap_or_default())
                .ok_or_else(|| error("original tool privileges cannot be confirmed"))?;
            if record["account"].as_str() != Some(account) || record["model"].as_str() != Some(model) {
                return Err(error("original account/model cannot be confirmed"));
            }
            if tools.iter().any(|t| crate::mcp::proxy::is_mcp_name(t)) {
                return Err(error("MCP grants do not carry over between processes; dispatch a new agent"));
            }
            validate_tools_with(&tools, &[]).map_err(|_| error("original tools are no longer available"))?
        }
    };
    let mcp = McpAccess::for_tools(&tools);
    #[cfg(unix)]
    let mcp = McpAccess { server, ..mcp };

    let worktree = match l.registry.original_worktree(id) {
        Some(worktree) => worktree,
        None => match (get("worktree")?, get("branch")?) {
            (Some(path), Some(branch)) => Some(crate::worktree::from_front_matter(path, branch)
                .map_err(|_| error("invalid original worktree record"))?),
            (None, None) if get("worktree_outcome")?.is_none() => None,
            _ => return Err(error("incomplete original worktree record")),
        },
    };
    if let Some(wt) = &worktree {
        if get("worktree_outcome")? == Some("pending") {
            return Err(error("original worktree has a pending merge"));
        }
        let expected = format!("{}-{id}", l.registry.run_id());
        if wt.path.file_name().and_then(|n| n.to_str()) != Some(&expected)
            || wt.branch != format!("nanopi/{}/{id}", l.registry.run_id())
            || crate::worktree::detect(original).as_deref() != Some(wt.repo_root.as_path()) {
            return Err(error("worktree does not match the original dispatch"));
        }
    }
    let child_cwd = worktree.as_ref().map_or(original, |wt| wt.path.as_path());
    let transcript = dir.join("transcript.jsonl");
    // The transcript's endpoint and cwd are independent corroboration of
    // the brief. Refuse a moved endpoint even if its account id was reused.
    match std::fs::symlink_metadata(&transcript) {
        Ok(meta) if meta.is_file() && meta.len() > 0 => {
            let (header, entries) = read_attempt(&transcript).map_err(|_| error("invalid original transcript"))?;
            if header.model != model || header.base_url != endpoint.base_url || header.cwd != child_cwd
                || entries.iter().any(|e| matches!(e, crate::session::SessionEntry::ModelChange { .. })) {
                return Err(error("original transcript endpoint or cwd does not match the authorized route"));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && live_tools.is_some() => {},
        _ => return Err(error("original transcript cannot be confirmed")),
    }
    if !mcp.available() {
        return Err(error("original MCP grants are unavailable"));
    }
    let worktree = worktree.as_ref().map(crate::worktree::reopen).transpose()
        .map_err(|_| error("original worktree is unavailable or no longer on its recorded branch"))?;
    let child_cwd = worktree.as_ref().map_or(original, |wt| wt.path.as_path());
    let plan = WorkerPlan {
        spec: l.spec.clone(), program: l.program.clone(), cwd: original.to_path_buf(),
        tools, needs: BriefNeeds::new("", ""), fallbacks: Vec::new(), decision_id: None, attempt: 1,
    };
    let remaining = l.registry.remaining_tokens(&l.spec.budget, account, model);
    let command = plan.command(&endpoint, dir, child_cwd, id, remaining);
    let round = l.spec.fast_round_check().and_then(|check| {
        let repo = worktree.as_ref().map(|wt| wt.repo_root.clone()).or_else(|| crate::worktree::detect(original))?;
        let lease = super::fast_rounds::Lease::begin(&repo, check, Some(&l.registry).cloned());
        Some(if worktree.is_none() && tools_can_write(&plan.tools) { lease.watch_tree(dir) } else { lease })
    });
    Ok(PreparedRun {
        id: id.to_string(), dir: dir.to_path_buf(), command, endpoint: Some(endpoint),
        policy: l.spec.clone(), plan: Some(plan), route_note: None,
        timeout: l.spec.limits.timeout, round,
        worktree, mcp, continuation: true,
    })
}

/// Preserve the last report without leaving its front matter in the current
/// report's path. Links to step files remain relative to the same directory.
fn archive_attempt_report(dir: &Path, reason: &str) {
    let path = dir.join("report.md");
    let previous = dir.join(format!("report-{reason}-{}.md", crate::util::uuid::v7()));
    if let Err(e) = std::fs::rename(&path, previous) {
        if e.kind() != std::io::ErrorKind::NotFound {
            crate::note!("nanopi: cannot archive previous report: {e}");
        }
    }
}

/// Continue a finished agent under the same id (CTL-06/D-05), keeping the
/// previous report separately and publishing the current result at report.md.
pub(crate) fn spawn_continue_background(reg: &Arc<AgentRegistry>, prepared: PreparedRun) {
    let id = prepared.id.clone();
    let dir = prepared.dir.clone();
    let endpoint = prepared.endpoint.clone();
    // A continuation reuses the directory but is a new dispatch. Do not
    // present a previous dispatch's phases as if they ran again.
    for file in [WORKER_TIMINGS, WORKTREE_TIMINGS, POSTBATCH_TIMING] {
        if let Err(e) = std::fs::remove_file(dir.join(file)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                crate::note!("nanopi: cannot clear lifecycle timing ({file}): {e}");
            }
        }
    }
    archive_attempt_report(&dir, "continued");

    let token = CancellationToken::new();
    let reg_task = Arc::clone(reg);
    let token_task = token.clone();
    let id_task = id.clone();
    let dir_task = dir.clone();

    let handle = tokio::spawn(async move {
        let reg_ref = &*reg_task;
        let (final_state, failure) = tokio::select! {
            biased;
            _ = token_task.cancelled() => (AgentState::Stopped, None),
            out = run_body(reg_ref, prepared) => {
                let state = reg_ref.snapshot().into_iter().find(|e| e.id == id_task)
                    .map_or(AgentState::Failed, |e| e.state);
                (state, out.is_error.then_some(out.content))
            }
        };
        let report_path = dir_task.join("report.md");
        if final_state == AgentState::Stopped && !report_path.exists() {
            // Cancellation can win before run_body is polled at all.
            ensure_report(&dir_task, &id_task, final_state, "stopped by parent");
            reg_task.set_state(&id_task, final_state);
        }
        let text = std::fs::read_to_string(&report_path).unwrap_or_default();
        let text = if let Some(ep) = &endpoint { redact(&text, ep) } else { text };
        let capped = cap_report(failure.unwrap_or(text), &report_path);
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

    /// A valid dispatch contract (1 goal, 1 step) for fixtures.
    fn test_plan() -> crate::agent::brief::DispatchPlan {
        crate::agent::brief::plan_from_value(&with_contract(json!({"task": "t"})), "").unwrap()
    }

    /// Fill in a valid `goals` + `plan` wherever a dispatch item (top level
    /// with `task`, or each `tasks`/`chain` entry) lacks one.
    fn with_contract(mut v: Value) -> Value {
        fn fill(it: &mut Value) {
            if let Some(o) = it.as_object_mut() {
                o.entry("goals").or_insert_with(|| json!([{"goal": "do the task", "acceptance": "it is done"}]));
                o.entry("plan").or_insert_with(|| json!({"steps": [{"text": "do it", "goal": 1}]}));
            }
        }
        if v.get("task").is_some() {
            fill(&mut v);
        }
        if let Some(arr) = v.as_array_mut() {
            arr.iter_mut().for_each(fill);
        }
        for list in ["tasks", "chain"] {
            if let Some(arr) = v.get_mut(list).and_then(Value::as_array_mut) {
                arr.iter_mut().for_each(fill);
            }
        }
        v
    }

    fn brief_fixture(dir: &Path) {
        use crate::agent::brief::{render_brief_with_meta, BriefMeta, BriefSpec};
        std::fs::create_dir_all(dir).unwrap();
        let spec = BriefSpec { task: "t".into(), role: None, tools: vec![], model: None, plan: None };
        let meta = BriefMeta {
            route: Default::default(), id: "a1".into(), state: "running".into(),
            started: "2026-10-04T10:00:00+08:00".into(), parent: "run".into(),
            label: None, worktree: None, branch: None, name: None,
        };
        std::fs::write(dir.join("brief.md"), render_brief_with_meta(&spec, &meta)).unwrap();
    }

    #[test]
    fn concurrent_worktree_outcome_and_state_both_survive() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = crate::worktree::Worktree {
            path: tmp.path().join("wt"), branch: "b".into(), base: "base".into(), repo_root: tmp.path().into(),
        };
        for round in 0..20 {
            let dir = tmp.path().join("run").join(format!("a{round}"));
            brief_fixture(&dir);
            let barrier = std::sync::Barrier::new(3);
            std::thread::scope(|s| {
                s.spawn(|| {
                    barrier.wait();
                    record_worktree_outcome(&dir, &wt, &crate::worktree::WorktreeOutcome::Removed, None);
                });
                s.spawn(|| {
                    barrier.wait();
                    crate::archive::set_agent_state(&dir, "completed").unwrap();
                });
                s.spawn(|| {
                    barrier.wait();
                    crate::agent::brief::update_front_matter(&dir, &[("difficulty", "hard")]).unwrap();
                });
            });
            let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap();
            let get = |k| crate::agent::brief::front_matter_get(&brief, k);
            assert_eq!(get("state").as_deref(), Some("completed"), "{brief}");
            assert_eq!(get("worktree_outcome").as_deref(), Some(crate::worktree::WorktreeOutcome::Removed.key()), "{brief}");
            assert_eq!(get("difficulty").as_deref(), Some("hard"), "{brief}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(dir.join("brief.md")).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_private_creates_and_replaces_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("tools.json");
        std::fs::write(&p, "old").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&p, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        let fresh = tmp.path().join("fresh.md");
        write_private(&fresh, "x").unwrap();
        assert_eq!(std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777, 0o600);
        let names: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 2, "{names:?}");
    }

    #[test]
    fn prepare_run_and_prepare_continue_strip_nanopi_run_id_from_child_env() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = AgentRegistry::new(&crate::config::AgentConfig::default());
        let l = Launcher {
            registry: reg,
            spec: ChildLaunchSpec { parent: Some(endpoint_fixture("M")), ..Default::default() },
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

        let continued = prepare_continue(&l, &prepared.id, &prepared.dir, tmp.path()).unwrap();
        let envs2: Vec<_> = continued.command.as_std().get_envs().collect();
        assert!(
            envs2.iter().any(|(k, v)| *k == "NANOPI_RUN_ID" && v.is_none()),
            "{envs2:?}"
        );
    }

    #[test]
    fn o6_legacy_continuation_refuses_a_different_model_or_account() {
        let tmp = tempfile::tempdir().unwrap();
        let mut l = Launcher {
            registry: AgentRegistry::new(&crate::config::AgentConfig::default()),
            spec: ChildLaunchSpec { parent: Some(endpoint_fixture("original")), ..Default::default() },
            program: ChildProgram { program: PathBuf::from("true"), leading_args: Vec::new() },
        };
        let p = prepare_run(&l, &agent_fixture(), "task", tmp.path(), None, None, None).unwrap();
        let check = |l: &Launcher| prepare_continue(l, &p.id, &p.dir, tmp.path());
        assert!(check(&l).is_ok());
        l.spec.parent.as_mut().unwrap().model = "other".into();
        assert!(check(&l).is_err());
        l.spec.parent = Some(endpoint_fixture("original"));
        l.spec.parent.as_mut().unwrap().account_id = "other".into();
        assert!(check(&l).is_err());
    }

    /// A dispatch contract lands in the brief (`## Goals`/`## Steps` and
    /// front-matter `difficulty`) and in `plan.json`, survives a
    /// continuation in the same directory, and a dispatch without one
    /// writes neither.
    #[test]
    fn dispatch_plan_is_written_and_survives_continuation() {
        let tmp = tempfile::tempdir().unwrap();
        let l = Launcher {
            registry: AgentRegistry::new(&crate::config::AgentConfig::default()),
            spec: ChildLaunchSpec { parent: Some(endpoint_fixture("original")), ..Default::default() },
            program: ChildProgram { program: PathBuf::from("true"), leading_args: Vec::new() },
        };
        let plan = crate::agent::brief::plan_from_value(&json!({
            "goals": [{"goal": "fix the bug", "acceptance": "tests pass"}],
            "plan": {"steps": (["inspect", "fix", "test", "lint", "report"].map(|t| json!({"text": t, "goal": 1}))),
                     "estimated_calls": {"min": 3, "max": 6}}
        }), "").unwrap();
        let p = prepare_routed_run(&l, &agent_fixture(), "task", tmp.path(), None, None, None, None, None, Some(&plan))
            .unwrap();
        let brief = std::fs::read_to_string(p.dir.join("brief.md")).unwrap();
        assert!(brief.contains("## Goals\n\n1. fix the bug\n   Acceptance: tests pass"), "{brief}");
        assert!(brief.contains("## Steps") && brief.contains("3. test (goal 1)"), "{brief}");
        assert!(brief.contains("Estimated model calls: 3–6 — an estimate"), "{brief}");
        assert_eq!(crate::agent::brief::front_matter_get(&brief, "difficulty").as_deref(), Some("medium"));
        assert_eq!(crate::agent::brief::load_plan(&p.dir).as_ref(), Some(&plan));
        assert_eq!(crate::agent::brief::load_plan(&p.dir).unwrap().step_texts(), ["inspect", "fix", "test", "lint", "report"]);
        prepare_continue(&l, &p.id, &p.dir, tmp.path()).unwrap();
        assert_eq!(crate::agent::brief::load_plan(&p.dir), Some(plan));

        let q = prepare_routed_run(&l, &agent_fixture(), "task", tmp.path(), None, None, None, None, None, None)
            .unwrap();
        assert!(!q.dir.join(crate::agent::brief::PLAN_FILE).exists());
        let brief = std::fs::read_to_string(q.dir.join("brief.md")).unwrap();
        assert!(!brief.contains("## Steps") && !brief.contains("difficulty:"), "{brief}");
        assert!(crate::agent::brief::load_plan(&q.dir).is_none());
    }

    fn contract(steps: usize) -> crate::agent::brief::DispatchPlan {
        crate::agent::brief::plan_from_value(&json!({
            "goals": [{"goal": "g", "acceptance": "a"}],
            "plan": {"steps": (0..steps).map(|i| json!({"text": format!("s{i}"), "goal": 1})).collect::<Vec<_>>()}
        }), "").unwrap()
    }

    /// Without worker routing the worker runs on the parent's model (or an
    /// inline/agent-file model), judged by the same frontier rule.
    #[test]
    fn unrouted_dispatch_checks_the_parent_or_pinned_model() {
        let tmp = tempfile::tempdir().unwrap();
        let launcher = |model: &str| Launcher {
            registry: AgentRegistry::new(&crate::config::AgentConfig::default()),
            spec: ChildLaunchSpec { parent: Some(endpoint_fixture(model)), ..Default::default() },
            program: ChildProgram { program: PathBuf::from("true"), leading_args: Vec::new() },
        };
        let run = |l: &Launcher, agent: &AgentConfig, n: usize| {
            prepare_routed_run(l, agent, "task", tmp.path(), None, None, None, None, None, Some(&contract(n)))
        };
        let plain = launcher("plain-model");
        assert!(run(&plain, &agent_fixture(), 8).is_ok());
        let err = run(&plain, &agent_fixture(), 9).err().unwrap().content;
        assert!(err.contains("highest difficulty available now is medium (at most 8 steps"), "{err}");
        assert!(err.contains("chain") && err.contains("parallel"), "{err}");
        assert!(run(&launcher("claude-opus-5-5"), &agent_fixture(), 12).is_ok());
        // An inline model below the task is refused even on a frontier parent.
        let mut pinned = agent_fixture();
        pinned.model = Some("plain-model".into());
        let err = run(&launcher("claude-opus-5-5"), &pinned, 9).err().unwrap().content;
        assert!(err.contains("plain-model takes at most medium"), "{err}");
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

    /// A stopped or failed worker with no report of its own still gets the
    /// submitted steps, its state and k/N; the parent's cap still applies.
    #[test]
    fn ensure_report_stitches_partial_steps_and_cap_still_applies() {
        for (state, why) in [(AgentState::Stopped, "stopped by parent"), (AgentState::Failed, "provider down")] {
            let dir = tempfile::tempdir().unwrap();
            let plan = crate::agent::brief::plan_from_value(&json!({
                "goals": [{"goal": "g", "acceptance": "a"}],
                "plan": {"steps": [{"text": "one", "goal": 1}, {"text": "two", "goal": 1}]}
            }), "").unwrap();
            crate::agent::brief::write_plan(dir.path(), &plan).unwrap();
            std::fs::create_dir(dir.path().join("steps")).unwrap();
            std::fs::write(dir.path().join("steps/01.md"),
                "# Step 1: one\n\nCompleted: 2026-12-10T06:00:00.000Z\n\n## Summary\n\nfirst done\n").unwrap();
            let reason = format!("{} {why}", "x".repeat(PARENT_REPORT_CAP));
            ensure_report(dir.path(), "a1", state, &reason);
            let path = dir.path().join("report.md");
            let report = std::fs::read_to_string(&path).unwrap();
            assert_eq!(crate::agent::brief::front_matter_get(&report, "state").as_deref(), Some(state.as_str()));
            assert!(report.contains(&format!("State: {} · Completed 1/2.", state.as_str())), "{report}");
            assert!(report.contains("- Step 1: one — [submitted](steps/01.md)") && report.contains("- Step 2: two — incomplete"), "{report}");
            assert!(report.contains("first done") && report.trim_end().ends_with(why), "{report}");
            let capped = cap_report(report, &path);
            assert!(capped.len() < PARENT_REPORT_CAP + 200 && capped.contains("report truncated"), "{}", capped.len());
        }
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
        // Profile routing picks worker models in code: no model field at all.
        for p in [p, &p["tasks"]["items"]["properties"], &p["chain"]["items"]["properties"]] {
            assert!(p.get("model").is_none() && p.get("model_reason").is_none(), "{p}");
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
        assert_eq!(new.preference, old.preference);
        assert!(old.ids().contains(&"beta/org/custom"));
        assert!(!new.ids().contains(&"beta/org/custom"));
        assert!(!crate::agent::system_prompt::worker_roster(new).contains("beta/org/custom"));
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
        assert!(tool.spec().parameters["properties"].get("model").is_none());
        let roster = crate::agent::system_prompt::worker_roster(&r);
        assert!(roster.contains("`alpha/gpt-5.4`, your own model") && !roster.contains(" | "), "{roster}");
        // With a pool: the roster is listed, but the orchestrator never picks.
        cfg.workers.as_mut().unwrap().pool = Some(vec!["beta/claude-sonnet-4-5".parse().unwrap()]);
        let mut spec = ChildLaunchSpec::default();
        spec.configure(home.path(), store, &cfg, ep);
        let r = spec.routing.clone().unwrap();
        let roster = crate::agent::system_prompt::worker_roster(&r);
        assert!(roster.contains("`beta/claude-sonnet-4-5` |") && roster.contains("Fixed routing") && roster.contains("You do not choose worker models"), "{roster}");
    }

    #[test]
    fn child_injects_only_selected_credential_and_strips_account_env_names() {
        let (home, store, cfg, ep) = crate::worker_routing::tests::fixture();
        let mut spec = ChildLaunchSpec::default();
        spec.configure(home.path(), store, &cfg, ep.clone());
        let (routed, _) = spec.routing.as_ref().unwrap().resolve(&ep, Difficulty::Easy, "worker", None,
            Some("beta/org/custom"), None, crate::worker_routing::tests::key).unwrap();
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
        for model in ["beta/not-allowed", "beta/org/custom"] {
            let out = tool.execute(with_contract(json!({"task":"test", "model":model})), &ToolContext { cwd: home.path().into() }).await.unwrap();
            assert!(out.is_error && out.content.contains("`model` is not accepted") && out.content.contains("[workers.overrides]"), "{}", out.content);
        }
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
            "plan",
        ] {
            assert!(props[key].is_object(), "missing top-level property {key}");
        }
        assert_eq!(props["tools"]["type"], json!("array"));
        assert_eq!(props["tools"]["items"]["type"], json!("string"));

        for list in ["tasks", "chain"] {
            let item_props = &props[list]["items"]["properties"];
            for key in ["agent", "task", "cwd", "role", "tools", "model", "description", "plan"] {
                assert!(
                    item_props[key].is_object(),
                    "missing {list} item property {key}"
                );
            }
            assert_eq!(props[list]["items"]["required"], json!(["task", "goals", "plan"]));
            assert!(item_props["goals"].is_object() && item_props.get("difficulty").is_none());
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
            &with_contract(json!([{"agent": "a", "task": "t"}, {"agent": "b", "task": "u", "cwd": "sub"}])),
            "tasks",
        )
        .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].cwd.as_deref(), Some("sub"));
        assert!(parse_items(&json!({}), "tasks").is_err());
        // `agent` is optional (DYN-01): a bare `{task}` item is valid and
        // resolves to the built-in general-purpose agent downstream.
        let items = parse_items(&with_contract(json!([{"task": "t"}])), "tasks").unwrap();
        assert_eq!(items[0].agent, None);
        // `task` is still required.
        assert!(parse_items(&with_contract(json!([{"agent": "a"}])), "tasks").is_err());
    }

    /// The dispatch contract is required in every mode's item, `difficulty`
    /// is no longer a parameter, and errors name the array position.
    #[test]
    fn parse_item_requires_goals_and_plan_in_every_mode() {
        let item = parse_item(&json!({
            "task": "t",
            "goals": [{"goal": "fix", "acceptance": "tests pass"}],
            "plan": {"steps": [{"text": "read", "goal": 1}, {"text": "test", "goal": 1}], "estimated_calls": {"min": 2, "max": 4}}
        }), "").unwrap();
        assert_eq!(item.plan.step_texts(), ["read", "test"]);
        assert_eq!(item.plan.estimated_calls.and_then(|e| e.range()), Some((2, 4)));
        assert_eq!(item.difficulty(), Difficulty::Easy);

        // Missing in any of the three modes is refused.
        for (args, key) in [
            (json!({"task": "t"}), "`goals`"),
            (json!({"tasks": [{"task": "t"}]}), "`tasks[0].goals`"),
            (json!({"chain": [{"task": "t", "goals": [{"goal": "g", "acceptance": "a"}]}]}), "`chain[0].plan`"),
        ] {
            let err = match args.get("tasks").or(args.get("chain")) {
                Some(list) => parse_items(list, if args.get("tasks").is_some() { "tasks" } else { "chain" }).unwrap_err(),
                None => parse_item(&args, "").unwrap_err(),
            };
            assert!(err.starts_with(key), "{err}");
        }
        let err = parse_item(&with_contract(json!({"task": "t", "difficulty": "hard"})), "tasks[1]").unwrap_err();
        assert!(err.contains("tasks[1].difficulty") && err.contains("plan steps"), "{err}");
        let err = parse_item(&with_contract(json!({"task": "t", "plan": {"steps": []}})), "tasks[1]").unwrap_err();
        assert!(err.starts_with("`tasks[1].plan.steps`"), "{err}");
        let err = parse_item(
            &with_contract(json!({"task": "t", "plan": {"steps": [{"text": "a", "goal": 1}], "estimated_calls": {"min": 0}}})),
            "",
        )
        .unwrap_err();
        assert!(err.contains("`plan.estimated_calls.min` must be a positive integer"), "{err}");
    }

    /// Over-limit contracts are refused by the tool before anything spawns,
    /// with the split hint.
    #[tokio::test]
    async fn the_tool_refuses_over_limit_contracts() {
        let tool = AgentTool::with_parts(
            AgentRegistry::new(&crate::config::AgentConfig::default()),
            ChildLaunchSpec::default(),
            ChildProgram { program: PathBuf::from("true"), leading_args: Vec::new() },
        );
        let ctx = ToolContext { cwd: std::env::temp_dir() };
        let goals = |n: usize| json!((0..n).map(|i| json!({"goal": format!("g{i}"), "acceptance": "a"})).collect::<Vec<_>>());
        let steps = |n: usize, g: usize| json!({"steps": (0..n).map(|i| json!({"text": format!("s{i}"), "goal": g})).collect::<Vec<_>>()});
        for (args, want) in [
            (json!({"task": "t", "goals": goals(0), "plan": steps(1, 1)}), "goals"),
            (json!({"task": "t", "goals": goals(3), "plan": steps(1, 1)}), "goals"),
            (json!({"task": "t", "goals": goals(1), "plan": steps(13, 1)}), "plan.steps"),
            (json!({"tasks": [{"task": "t", "goals": goals(1), "plan": steps(2, 2)}]}), "tasks[0].plan.steps[0].goal"),
            (json!({"chain": [{"task": "t", "goals": goals(2), "plan": steps(13, 1)}]}), "chain[0].plan.steps"),
        ] {
            match tool.execute(args.clone(), &ctx).await {
                Err(ToolError::InvalidArgs(e)) => assert!(e.contains(want), "{args}: {e}"),
                other => panic!("{args}: expected refusal, got {other:?}"),
            }
        }
        match tool.execute(json!({"task": "t", "goals": goals(1), "plan": steps(13, 1)}), &ctx).await {
            Err(ToolError::InvalidArgs(e)) => assert!(e.contains("chain") && e.contains("parallel"), "{e}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parse_item_rejects_non_string_optional_fields() {
        let err = parse_item(&with_contract(json!({"task": "t", "agent": 1})), "tasks[0]").unwrap_err();
        assert_eq!(err, "`tasks[0].agent` must be a string");
        let err = parse_item(&with_contract(json!({"task": "t", "role": 1})), "tasks[0]").unwrap_err();
        assert_eq!(err, "`tasks[0].role` must be a string");
        let err = parse_item(&with_contract(json!({"task": "t", "model": 1})), "tasks[0]").unwrap_err();
        assert_eq!(err, "`tasks[0].model` must be a string");
        let err = parse_item(&with_contract(json!({"task": "t", "description": 1})), "tasks[0]").unwrap_err();
        assert_eq!(err, "`tasks[0].description` must be a string");
        let err = parse_item(&with_contract(json!({"task": "t", "tools": "read"})), "tasks[0]").unwrap_err();
        assert_eq!(err, "`tasks[0].tools` must be an array of strings");
        let err = parse_item(&with_contract(json!({"task": "t", "tools": [1]})), "tasks[0]").unwrap_err();
        assert_eq!(err, "`tasks[0].tools` must be an array of strings");
        let err = parse_item(&with_contract(json!({"task": "t", "tools": []})), "tasks[0]").unwrap_err();
        assert_eq!(
            err,
            "`tasks[0].tools` must list at least one tool; omit it to allow all tools"
        );
        // single-mode: no prefix.
        let err = parse_item(&with_contract(json!({"task": "t", "agent": 1})), "").unwrap_err();
        assert_eq!(err, "`agent` must be a string");
    }

    #[test]
    fn single_mode_call_with_only_task_has_no_agent() {
        let item = parse_item(&with_contract(json!({"task": "do it"})), "").unwrap();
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
    fn dispatch_tools_refuse_explicit_step_done() {
        for name in ["step_done", " STEP_DONE "] {
            let args = with_contract(json!({"task": "t", "tools": ["read", name]}));
            let item = parse_item(&args, "").unwrap();
            let err = validate_tools_with(item.tools.as_deref().unwrap(), &[]).unwrap_err();
            assert!(err.contains("added automatically; omit it"), "{err}");
        }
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
            .execute(with_contract(json!({"tasks": tasks})), &ctx)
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
                description: None,
                isolation: None,
                name: None,
                scope: Vec::new(), plan: test_plan(),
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
                description: None,
                isolation: None,
                name: None,
                scope: Vec::new(), plan: test_plan(),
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
                with_contract(json!({"agent": "__definitely_not_an_agent__", "task": "x", "agent_scope": "project"})),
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
    fn effective_token_budget_none_is_unlimited() {
        assert_eq!(effective_token_budget(None, None), None);
        assert_eq!(effective_token_budget(None, Some(500)), Some(500));
        assert_eq!(effective_token_budget(Some(1000), None), Some(1000));
        assert_eq!(effective_token_budget(Some(1000), Some(500)), Some(500));
        assert_eq!(effective_token_budget(Some(300), Some(500)), Some(300));
    }

    #[test]
    fn build_child_args_contract() {
        let dir = Path::new("/tmp/agents/run/a1");
        let a = build_child_args(&ChildLimits::default(), dir, &["a".into(), "b".into()], Some(&endpoint_fixture("M")));
        let j = a.join(" ");
        assert!(j.starts_with("-p --output json --brief /tmp/agents/run/a1/brief.md --session-file /tmp/agents/run/a1/transcript.jsonl --max-turns 200"), "{j}");
        assert!(!j.contains("--token-budget"), "unlimited by default: {j}");
        let capped = ChildLimits { token_budget: Some(1234), ..ChildLimits::default() };
        let j2 = build_child_args(&capped, dir, &[], None).join(" ");
        assert!(j2.contains("--max-turns 200 --token-budget 1234"), "{j2}");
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

    /// The worker reads the HTTP status / cause from the adapter-owned prefix
    /// of the child's error, never from its body, and a failed child's text
    /// is scrubbed of URLs and tokens before the parent shows it.
    #[test]
    fn failure_diag_comes_from_the_error_prefix_only() {
        let out = |msg: &str| failed_output(msg, "");
        assert_eq!(failure_diag(&out("provider error: HTTP 503: x")).status, Some(503));
        assert_eq!(failure_diag(&out("provider error: provider transport failed: tls handshake")).cause,
            Some(crate::provider::Cause::Tls));
        assert!(failure_diag(&out("exit code 1: connection refused")).is_empty());
        assert!(failure_diag(&ToolOutput { content: String::new(), is_error: true, metadata: None, images: vec![] }).is_empty());
        let scrubbed = crate::provider::scrub_error_text("Agent failed: see https://u:p@h.example/x?k=1 now");
        assert!(!scrubbed.contains("h.example") && !scrubbed.contains("u:p"), "{scrubbed}");
    }

    /// Integration regression: the real health block, with a `last:`
    /// diagnostic, must still yield the cooldown the worker waits out.
    #[test]
    fn health_block_with_a_last_diagnostic_still_yields_the_retry_hint() {
        let home = tempfile::tempdir().unwrap();
        crate::provider::health::observe_detail(home.path(), "alpha", "gpt-5.4",
            crate::provider::health::now(), Some(crate::provider::ErrorKind::Network),
            crate::provider::Diagnostic::from_error("provider transport failed: send timeout: no response headers after 60s")).unwrap();
        let block = crate::provider::health::snapshot(home.path()).block("alpha", "gpt-5.4").unwrap();
        assert!(block.contains("recorded failure: no response headers before the timeout (raw error text omitted)"), "{block}");
        let secs = retry_in_secs(&block).expect("retry hint must still parse");
        assert!((1..=30).contains(&secs), "{secs}");
    }

    /// B3: every `describe()` shape the health cache emits (account and model
    /// scope, with and without a recorded failure) must still yield the
    /// `(retry in Ns)` hint the worker waits on. Real cache output, not a
    /// hand-written string, and no sleeping.
    #[test]
    fn b3_every_health_describe_shape_round_trips_through_retry_in_secs() {
        use crate::provider::{health, Diagnostic, ErrorKind};
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let at = health::now();
        health::observe(h, "alpha", "gpt-5.4", at, Some(ErrorKind::RateLimit)).unwrap();
        health::observe_detail(h, "alpha", "org/m2", at, Some(ErrorKind::Server),
            Diagnostic::from_error("HTTP 503: upstream (edge) down")).unwrap();
        health::observe_detail(h, "beta", "x/y", at, Some(ErrorKind::Billing),
            Diagnostic::from_error("HTTP 402 payment")).unwrap();
        let snap = health::snapshot(h);
        for (acct, model) in [("alpha", "gpt-5.4"), ("alpha", "org/m2"), ("beta", "x/y")] {
            let block = snap.block(acct, model).unwrap_or_else(|| panic!("no block for {acct}/{model}"));
            assert!(block.ends_with("s)") && block.contains("(retry in "), "{block}");
            let secs = retry_in_secs(&block).unwrap_or_else(|| panic!("unparseable: {block}"));
            assert!((1..=3600).contains(&secs), "{block}");
            let bare = health::without_recorded_failure(&block);
            assert_eq!(retry_in_secs(&bare), Some(secs), "{block}");
        }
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
        // The fixture scripts read argv by position (`${10}` budget,
        // `${12}` model, `${14}` base url), which assumes
        // `--token-budget` is present; the default is unlimited (no flag).
        l.spec.limits.token_budget = Some(10_000_000);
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
        record("beta/org/fallback", 50);
        record("alpha/gpt-5.4", 7);
        record("alpha/gpt-5.4", 13);
        assert_eq!(routing.ranked(None).iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["alpha/gpt-5.4", "beta/org/fallback", "alpha/gpt-5.4-mini"]);
        let prepared = prepare_routed_run(&l, &agent_fixture(), "fixed brief body", home.path(), None, None, None,
            None, None, None).unwrap();
        let id = prepared.id.clone();
        let brief = std::fs::read_to_string(prepared.dir.join("brief.md")).unwrap();
        let fm = |key| crate::agent::brief::front_matter_get(&brief, key);
        assert_eq!(fm("route_policy").as_deref(), Some("Fast"));
        assert_eq!(fm("route_eligible").as_deref(), Some("3"));
        assert_eq!(fm("route_completion_us").as_deref(), Some("10000"));
        assert_eq!(fm("route_completion_samples").as_deref(), Some("2"));
        let out = run_body(&l.registry, prepared).await.metadata.unwrap();
        let entry = l.registry.snapshot().into_iter().find(|e| e.id == id).unwrap();
        let card = crate::mode::agent_detail::load_card(&entry, std::time::Instant::now());
        let lines = crate::mode::agent_detail::render_card(&card, 80);
        assert!(lines.iter().any(|l| l.text.contains("initial Fast pick: 10.000 ms mean completion · 2 samples")));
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
        let needs = BriefNeeds::new("", "");
        let (ep, route, _, _) = select_profile_worker(&l, r, &parent, needs, None, Some("beta/org/fallback".into()), Difficulty::Easy, 0, &mut Default::default()).unwrap();
        assert_eq!((ep.model.as_str(), route.source.as_deref()), ("org/fallback", Some("decision")));
        // A pick the project no longer allows falls back to a random eligible worker.
        let mut diagnostics = Default::default();
        let (ep, route, _, note) = select_profile_worker(&l, r, &parent, needs, Some(&project), Some("beta/org/fallback".into()), Difficulty::Easy, 0, &mut diagnostics).unwrap();
        assert_eq!((ep.model.as_str(), route.source.as_deref()), ("gpt-5.4-mini", Some("auto")));
        assert!(note.unwrap().contains("no longer eligible"));
        assert!(diagnostics.decision.unwrap().contains("random fallback"));
    }

    #[cfg(unix)]
    fn fake_provider(kind: &str, extra: &str) -> String {
        let failure = json!({"session_id":"s","model":"untrusted","account":"untrusted",
            "finish_reason":"error","duration_ms":1,"usage":{"input_tokens":3,"cache_sample":{"hits":0,"input":3}},"messages":[],
            "status":"failed","error_kind":kind,"error":"fixture failure"});
        let header = json!({"type":"session", "version":2, "id":"s", "timestamp":"now",
            "cwd":"unused", "model":"gpt-5.4", "base_url":"http://127.0.0.1:11/v1"});
        format!(r#"
            case "${{12}}" in
                gpt-5.4)
                    printf '{header}\n' > "$6"
                    {extra}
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

    /// An Auto profile over three workers on two accounts plus `gamma`,
    /// whose key variable is never set (its endpoint cannot resolve).
    #[cfg(unix)]
    fn auto_launcher(decision: Option<crate::config::DecisionService>, pick: fn(usize) -> usize) -> (tempfile::TempDir, Launcher) {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("accounts.toml"), r#"
[accounts.alpha]
base_url = 'http://127.0.0.1:11/v1'
key = 'm4-fake-key-alpha'
[accounts.beta]
base_url = 'http://127.0.0.1:12/v1'
key = 'm4-fake-key-beta'
[accounts.gamma]
base_url = 'http://127.0.0.1:13/v1'
key_env = 'NANOPI_TEST_NEVER_SET_GAMMA_KEY'
"#).unwrap();
        let cfg: crate::config::Config = toml::from_str(r#"
[orchestrator]
model = 'alpha/gpt-5.4'
preference = 'auto'
[workers]
pool = ['alpha/gpt-5.4', 'alpha/gpt-5.4-mini', 'beta/org/third', 'gamma/locked']
"#).unwrap();
        let store = crate::account::AccountStore::load_in(home.path()).unwrap();
        let parent = store.resolve_profile("default", &cfg, |_| None, Default::default()).unwrap();
        let mut l = launcher(&format!("echo '{OK_ENV}'"), 8, 4);
        l.spec.configure(home.path(), store, &cfg, parent);
        let mut r = (**l.spec.routing.as_ref().unwrap()).clone();
        r.decision = decision;
        r.pick = pick;
        l.spec.routing = Some(Arc::new(r));
        (home, l)
    }

    fn auto_item() -> AgentItem {
        AgentItem {
            agent: None, task: "rename a variable".into(), cwd: None, role: None, tools: None, model: None,
            description: Some("tiny edit".into()), isolation: None, name: None, scope: Vec::new(), plan: test_plan(),
        }
    }

    /// Auto + decision service: one Jev-style choice request carrying only
    /// the summary/description/role and eligible candidate metadata; the
    /// eligible pick wins. The service never joins the worker pool.
    #[cfg(unix)]
    #[tokio::test]
    async fn auto_dispatch_asks_the_decision_service_once_and_routes_its_pick() {
        use crate::decision::tests::{answer, fake_service, service};
        let (base, mut seen) = fake_service(200, answer("beta/org/third", r#","confidence":0.02"#), Duration::ZERO).await;
        let mut svc = service(&base);
        svc.key_env = Some("NANOPI_TEST_DECISION_KEY_SET".into());
        std::env::set_var("NANOPI_TEST_DECISION_KEY_SET", "decision-secret-1");
        let (cwd, mut l) = auto_launcher(Some(svc), crate::worker_routing::random_index);
        l.spec.disabled_models = vec!["alpha/gpt-5.4".parse().unwrap()];
        let item = auto_item();
        let out = run_item(&l, &item, &item.task, AgentScope::User, cwd.path()).await;
        assert!(!out.is_error, "{}", out.content);
        let raw = seen.recv().await.unwrap();
        assert!(seen.try_recv().is_err(), "exactly one decision request");
        assert!(raw.starts_with("POST /v1/systemone "), "{raw}");
        assert!(raw.to_ascii_lowercase().contains("authorization: bearer decision-secret-1"));
        let body: Value = serde_json::from_str(&raw[raw.find("\r\n\r\n").unwrap() + 4..]).unwrap();
        assert_eq!(body["model"], "jev-1.13.0");
        assert!(body["state"]["body"].as_str().unwrap().starts_with("[tiny edit] rename a variable\n(role: "), "{body}");
        let mut options: Vec<_> = body["questions"]["model"]["criteria"].as_object().unwrap().keys().cloned().collect();
        options.sort();
        // Disabled and unresolvable-key models still count as roster members,
        // but the disabled one is not eligible.
        assert_eq!(options, ["alpha/gpt-5.4-mini", "beta/org/third", "gamma/locked"]);
        for secret in ["m4-fake-key", "127.0.0.1:1", "NANOPI_TEST_NEVER_SET"] {
            assert!(!body.to_string().contains(secret), "{secret} leaked: {body}");
        }
        let e = &l.registry.snapshot()[0];
        assert_eq!((e.route.model.as_deref(), e.route.source.as_deref()), (Some("org/third"), Some("decision")));
        let brief = std::fs::read_to_string(e.dir.join("brief.md")).unwrap();
        assert_eq!(crate::agent::brief::front_matter_get(&brief, "route_decision").as_deref(), Some("decision service chose"));
        let card = crate::mode::agent_detail::load_card(e, std::time::Instant::now());
        let lines = crate::mode::agent_detail::render_card(&card, 100);
        assert!(lines.iter().any(|l| l.text.contains("decision: decision service chose")));
        assert!(lines.iter().any(|l| l.text.contains("policy: Auto · 3 eligible")));
        // Not a worker: not in the roster, never budgeted or latency-sampled.
        let r = l.spec.routing.as_ref().unwrap();
        assert!(!r.ids().iter().any(|id| id.contains("jev") || id.contains("127.0.0.1")));
        assert!(!r.latency().keys().any(|k| k.contains("jev")));
        let usage = l.registry.worker_usage(&l.spec.budget);
        assert!(usage.accounts.iter().all(|a| a.models.iter().all(|(m, _)| !m.contains("jev"))));
        std::env::remove_var("NANOPI_TEST_DECISION_KEY_SET");
    }

    /// Every decision failure falls back to a uniformly random eligible
    /// worker without blocking, and only a fixed label is recorded.
    #[cfg(unix)]
    #[tokio::test]
    async fn auto_decision_failures_fall_back_to_random_with_fixed_labels() {
        use crate::decision::tests::{answer, fake_service, service};
        let leak = "provider-said sk-very-secret";
        for (status, reply, delay, label) in [
            (200, answer("alpha/gpt-5.4", ""), Duration::from_secs(30), "decision service timed out; random fallback"),
            (500, format!(r#"{{"error":"{leak}"}}"#), Duration::ZERO, "decision service server error (5xx); random fallback"),
            (200, format!("not json {leak}"), Duration::ZERO, "decision service invalid reply; random fallback"),
            (200, answer("beta/outside", ""), Duration::ZERO, "decision service picked an ineligible model; random fallback"),
            (200, answer("beta/org/third", r#","abstain":true,"prediction_set":["beta/org/third"]"#), Duration::ZERO, "decision service abstained; random fallback"),
            (200, answer("beta/org/third", r#","route":"review""#), Duration::ZERO, "decision service routed to review; random fallback"),
        ] {
            let (base, _) = fake_service(status, reply.clone(), delay).await;
            let mut svc = service(&base);
            svc.timeout_ms = Some(150);
            // pick 0 always: the shuffled order is deterministic, the source tells us it was random.
            let (cwd, l) = auto_launcher(Some(svc), |_| 0);
            let item = auto_item();
            let started = std::time::Instant::now();
            let out = run_item(&l, &item, &item.task, AgentScope::User, cwd.path()).await;
            // The whole dispatch includes the worker process, so allow scheduler noise;
            // this still proves it did not wait for the 30s service reply.
            assert!(started.elapsed() < Duration::from_secs(15), "{label}: {:?}", started.elapsed());
            assert!(!out.is_error, "{label}: {}", out.content);
            let e = &l.registry.snapshot()[0];
            assert_eq!(e.route.source.as_deref(), Some("auto"), "{label}");
            let brief = std::fs::read_to_string(e.dir.join("brief.md")).unwrap();
            assert_eq!(crate::agent::brief::front_matter_get(&brief, "route_decision").as_deref(), Some(label));
            assert!(!brief.contains(leak) && !out.content.contains(leak), "{label}");
        }
        // A configured key variable that is unset: no request, random pick.
        let (base, mut seen) = fake_service(200, answer("beta/org/third", ""), Duration::ZERO).await;
        let mut svc = service(&base);
        svc.key_env = Some("NANOPI_TEST_DECISION_KEY_UNSET".into());
        let (cwd, l) = auto_launcher(Some(svc), |_| 0);
        let item = auto_item();
        assert!(!run_item(&l, &item, &item.task, AgentScope::User, cwd.path()).await.is_error);
        assert!(seen.try_recv().is_err());
        let brief = std::fs::read_to_string(l.registry.snapshot()[0].dir.join("brief.md")).unwrap();
        assert!(brief.contains("route_decision: decision service key unavailable; random fallback"), "{brief}");
    }

    /// No decision service: no request of any kind, a uniformly random
    /// eligible worker; an unresolvable pick moves on to the rest at random.
    #[cfg(unix)]
    #[tokio::test]
    async fn auto_without_decision_service_is_random_and_skips_unavailable_endpoints() {
        let (cwd, l) = auto_launcher(None, crate::worker_routing::random_index);
        let item = auto_item();
        let out = run_item(&l, &item, &item.task, AgentScope::User, cwd.path()).await;
        assert!(!out.is_error, "{}", out.content);
        let e = &l.registry.snapshot()[0];
        assert_eq!(e.route.source.as_deref(), Some("auto"));
        let brief = std::fs::read_to_string(e.dir.join("brief.md")).unwrap();
        assert!(brief.contains("route_decision: random: no decision service"), "{brief}");
        assert!(brief.contains("route_reason: Auto: random pick among eligible workers"), "{brief}");

        let r = l.spec.routing.as_ref().unwrap();
        let parent = l.spec.parent.clone().unwrap();
        let mut seen = std::collections::BTreeMap::<String, usize>::new();
        for _ in 0..400 {
            let (ep, route, _, _) = select_profile_worker(&l, r, &parent, BriefNeeds::new("", ""), None, None, Difficulty::Easy, 0, &mut Default::default()).unwrap();
            assert_eq!(route.source.as_deref(), Some("auto"));
            *seen.entry(format!("{}/{}", ep.account_id, ep.model)).or_default() += 1;
        }
        // gamma/locked never resolves (its key is unset), so it is skipped.
        assert_eq!(seen.keys().map(String::as_str).collect::<Vec<_>>(), ["alpha/gpt-5.4", "alpha/gpt-5.4-mini", "beta/org/third"]);
        assert!(seen.values().all(|n| *n > 70), "not uniform: {seen:?}");
        // The decision service picked gamma: its endpoint fails, so a random
        // remaining worker runs instead and the brief says why.
        let mut diagnostics = Default::default();
        let (ep, route, fallbacks, note) = select_profile_worker(&l, r, &parent, BriefNeeds::new("", ""), None, Some("gamma/locked".into()), Difficulty::Easy, 0, &mut diagnostics).unwrap();
        assert_ne!(ep.account_id, "gamma");
        assert_eq!(route.source.as_deref(), Some("auto"));
        assert_eq!(note.as_deref(), Some("decision fallback: gamma/locked: endpoint unavailable"));
        assert_eq!(diagnostics.decision.as_deref(), Some("decision service pick unavailable; random fallback"));
        assert!(fallbacks.iter().all(|m| m.id != "gamma/locked" && m.account != ep.account_id || m.model != ep.model));
    }

    /// Pins keep the decision service out entirely, and a single eligible
    /// candidate needs no decision.
    #[cfg(unix)]
    #[tokio::test]
    async fn auto_decision_is_skipped_for_pins_and_single_candidates() {
        use crate::decision::tests::{answer, fake_service, service};
        let (base, mut seen) = fake_service(200, answer("alpha/gpt-5.4-mini", ""), Duration::ZERO).await;
        let (cwd, mut l) = auto_launcher(Some(service(&base)), crate::worker_routing::random_index);
        let mut r = (**l.spec.routing.as_ref().unwrap()).clone();
        r.policy_overrides_for_test("verifier", "beta/org/third");
        l.spec.routing = Some(Arc::new(r.clone()));
        let mut item = auto_item();
        item.role = Some("verifier".into());
        assert!(!run_item(&l, &item, &item.task, AgentScope::User, cwd.path()).await.is_error);
        let e = &l.registry.snapshot()[0];
        assert_eq!(e.route.source.as_deref(), Some("override"));
        assert!(std::fs::read_to_string(e.dir.join("brief.md")).unwrap().contains("route_decision: skipped: pinned model"));

        r.models.retain(|m| m.id == "alpha/gpt-5.4");
        l.spec.routing = Some(Arc::new(r));
        let item = auto_item();
        assert!(!run_item(&l, &item, &item.task, AgentScope::User, cwd.path()).await.is_error);
        let entry = l.registry.snapshot().into_iter().find(|e| e.route.source.as_deref() == Some("auto")).unwrap();
        let card = crate::mode::agent_detail::load_card(&entry, std::time::Instant::now());
        let lines = crate::mode::agent_detail::render_card(&card, 80);
        assert!(lines.iter().any(|l| l.text.contains("policy: Auto · 1 eligible")));
        assert!(lines.iter().any(|l| l.text.contains("decision: skipped: only one eligible candidate")));
        assert!(seen.try_recv().is_err(), "no decision request for pins or a single candidate");
    }

    /// SystemOne's answer drives the route: its reason (clipped, one line,
    /// with marks) is the route reason, `decision_id` lands in the brief and
    /// registry, and on a provider failure the ladder is followed before the
    /// generic order, keeping `decision_id` on the fallback attempt.
    #[cfg(unix)]
    #[tokio::test]
    async fn auto_decision_ladder_drives_failover_and_decision_id_survives() {
        use crate::decision::tests::{answer, fake_service, service};
        let x = r#","x_systemone":{"decision_id":"dec-42","fallback_ladder":["gamma/locked","beta/org/third","alpha/gpt-5.4-mini"],
            "reasons":["cheap\n\u001b and fast"],"explore":true,"future":1}"#;
        let (base, _) = fake_service(200, answer("alpha/gpt-5.4", x), Duration::ZERO).await;
        // pick 0: deterministic shuffle; the ladder alone decides the order.
        let (cwd, mut l) = auto_launcher(Some(service(&base)), |_| 0);
        let failure = json!({"session_id":"s","model":"untrusted","account":"untrusted","finish_reason":"error","duration_ms":1,
            "usage":{},"messages":[],"status":"failed","error_kind":"server","error":"fixture failure"});
        let header = json!({"type":"session","version":2,"id":"s","timestamp":"now","cwd":"unused","model":"gpt-5.4","base_url":"http://127.0.0.1:11/v1"});
        // Only org/third succeeds: the mini model (generic order) and gamma
        // (unresolvable) would both fail the run.
        let script = format!(r#"case "${{12}}" in
            gpt-5.4) printf '{header}\n' > "$6"; echo '{failure}'; exit 1 ;;
            org/third) echo '{OK_ENV}' ;;
            *) exit 9 ;;
        esac"#);
        l.program.leading_args = vec!["-c".into(), script];
        l.spec.limits.token_budget = Some(10_000_000);
        let item = auto_item();
        let cfg = build_item_config(&l, &item, AgentScope::User, cwd.path()).ok().unwrap();
        let decided = decide_item(&l, &cfg, &item, &item.task, cwd.path()).await.unwrap();
        assert_eq!(decided.status, "decision service chose");
        let prepared = prepare_routed_run(&l, &cfg, &item.task, cwd.path(), item.description.as_deref(), None, None, None, Some(decided), None).unwrap();
        let brief = std::fs::read_to_string(prepared.dir.join("brief.md")).unwrap();
        let fm = |b: &str, k| crate::agent::brief::front_matter_get(b, k);
        assert_eq!(fm(&brief, "route_source").as_deref(), Some("decision"));
        assert_eq!(fm(&brief, "route_reason").as_deref(), Some("SystemOne: cheap and fast [explore]"));
        assert_eq!(fm(&brief, "decision_id").as_deref(), Some("dec-42"));
        let order: Vec<_> = prepared.plan.as_ref().unwrap().fallbacks.iter().map(|m| m.id.clone()).collect();
        assert_eq!(&order[..3], ["gamma/locked", "beta/org/third", "alpha/gpt-5.4-mini"]);
        let id = prepared.id.clone();
        let out = run_body(&l.registry, prepared).await;
        assert!(!out.is_error, "{}", out.content);
        let e = l.registry.snapshot().into_iter().find(|e| e.id == id).unwrap();
        assert_eq!(e.route.model.as_deref(), Some("org/third"));
        assert_eq!(e.route.decision_id.as_deref(), Some("dec-42"));
        let brief = std::fs::read_to_string(e.dir.join("brief.md")).unwrap();
        assert_eq!(fm(&brief, "route_source").as_deref(), Some("fallback"));
        assert_eq!(fm(&brief, "route_previous").as_deref(), Some("alpha/gpt-5.4"));
        assert_eq!(fm(&brief, "route_attempt").as_deref(), Some("2"));
        assert_eq!(fm(&brief, "decision_id").as_deref(), Some("dec-42"));
        let card = crate::mode::agent_detail::load_card(&e, std::time::Instant::now());
        let lines = crate::mode::agent_detail::render_card(&card, 100);
        assert!(lines.iter().any(|l| l.text.contains("decision id: dec-42")));
        assert!(lines.iter().any(|l| l.text.contains("route: fallback")));
    }

    /// A dispatch and a provider failover write the local decision history:
    /// one decision, attempt 1 failed with its kind, attempt 2 escalated from
    /// it and finished; a second failover run does not duplicate rows.
    #[cfg(unix)]
    #[tokio::test]
    async fn decision_history_is_recorded_locally_without_duplicates() {
        use crate::decision::tests::{answer, fake_service, service};
        let _home = crate::TempNanopiHome::new();
        let x = r#","x_systemone":{"decision_id":"dec-hist","fallback_ladder":["beta/org/third"],"reasons":["r"]}"#;
        let (base, _) = fake_service(200, answer("alpha/gpt-5.4", x), Duration::ZERO).await;
        let (cwd, mut l) = auto_launcher(Some(service(&base)), |_| 0);
        let failure = json!({"session_id":"s","model":"untrusted","account":"untrusted","finish_reason":"error","duration_ms":1,
            "usage":{},"messages":[],"status":"failed","error_kind":"server","error":"fixture failure"});
        let header = json!({"type":"session","version":2,"id":"s","timestamp":"now","cwd":"unused","model":"gpt-5.4","base_url":"http://127.0.0.1:11/v1"});
        let script = format!(r#"case "${{12}}" in
            gpt-5.4) printf '{header}\n' > "$6"; echo '{failure}'; exit 1 ;;
            org/third) echo '{OK_ENV}' ;;
            *) exit 9 ;;
        esac"#);
        l.program.leading_args = vec!["-c".into(), script];
        l.spec.limits.token_budget = Some(10_000_000);
        let item = auto_item();
        assert!(!run_item(&l, &item, &item.task, AgentScope::User, cwd.path()).await.is_error);

        let s = crate::feedback::Store::open_default().unwrap();
        let conn = s.conn_for_test();
        let n = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(n("SELECT COUNT(*) FROM decisions WHERE decision_id = 'dec-hist'"), 1);
        let (failed_kind, failed_end): (String, String) = conn.query_row(
            "SELECT failure_kind, end_state FROM decision_attempts WHERE decision_id = 'dec-hist' AND attempt_index = 1",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!((failed_kind.as_str(), failed_end.as_str()), ("server", "failed"));
        let (esc, end): (String, String) = conn.query_row(
            "SELECT escalated_from, end_state FROM decision_attempts WHERE decision_id = 'dec-hist' AND attempt_index = 2",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert!(esc.contains("gpt-5.4"), "{esc}");
        assert_eq!(end, "done");
        // The archive dir links the decision to its agent.
        let linked: i64 = n("SELECT COUNT(*) FROM decisions d WHERE d.archive_dir IS NOT NULL AND d.agent_id IS NOT NULL");
        assert_eq!(linked, 1);
        // Attempt rows are unique per (decision, index).
        assert_eq!(n("SELECT COUNT(*) FROM decision_attempts WHERE decision_id = 'dec-hist'"), 2);
        // The service host is recorded without any path or credentials.
        let host: String = conn.query_row("SELECT service_host FROM decisions WHERE decision_id = 'dec-hist'", [], |r| r.get(0)).unwrap();
        assert!(!host.contains('/') && !host.contains('@'), "{host}");
    }

    /// A locked ratings DB (another process holds an exclusive lock) must not
    /// fail a dispatch, and must not stall it beyond the short busy timeout
    /// per write.
    #[cfg(unix)]
    #[tokio::test]
    async fn locked_ratings_db_does_not_fail_or_stall_dispatch() {
        use crate::decision::tests::{answer, fake_service, service};
        let _home = crate::TempNanopiHome::new();
        let db = crate::feedback::db_path().unwrap();
        drop(crate::feedback::Store::open_default().unwrap());
        let blocker = rusqlite::Connection::open(&db).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE;").unwrap();
        let x = r#","x_systemone":{"decision_id":"dec-lock-d","fallback_ladder":[],"reasons":["r"]}"#;
        let (base, _) = fake_service(200, answer("beta/org/third", x), Duration::ZERO).await;
        let (cwd, mut l) = auto_launcher(Some(service(&base)), |_| 0);
        l.program.leading_args = vec!["-c".into(), format!("echo '{OK_ENV}'")];
        l.spec.limits.token_budget = Some(10_000_000);
        let item = auto_item();
        let started = std::time::Instant::now();
        let out = run_item(&l, &item, &item.task, AgentScope::User, cwd.path()).await;
        let took = started.elapsed();
        blocker.execute_batch("COMMIT;").unwrap();
        assert!(!out.is_error, "dispatch must survive a locked ratings DB: {}", out.content);
        assert!(took < Duration::from_secs(20), "dispatch stalled on the ratings DB: {took:?}");
        let e = l.registry.snapshot().into_iter().last().unwrap();
        assert_eq!(e.route.decision_id.as_deref(), Some("dec-lock-d"));
    }

    /// A run that failed over to attempt 2 and then finishes must mark
    /// attempt 2 finished, even when the finishing pass starts from a fresh
    /// plan at attempt 1 (as a continuation does).
    #[test]
    fn finished_marks_the_attempt_the_brief_says_ran() {
        let _home = crate::TempNanopiHome::new();
        let archive = tempfile::tempdir().unwrap();
        std::fs::write(archive.path().join("brief.md"), "---\nroute_attempt: 2\n---\nbody\n").unwrap();
        let route = RouteRecord { account: Some("beta".into()), model: Some("org/third".into()), ..Default::default() };
        record_decision_attempt(archive.path(), Some("dec-fin"), 1, &RouteRecord { account: Some("alpha".into()), model: Some("gpt".into()), ..Default::default() },
            DecisionPhase::Dispatch { decision: crate::decision::Decision { choice: "alpha/gpt".into(), ..Default::default() }, service_host: None, session_id: None });
        record_decision_attempt(archive.path(), Some("dec-fin"), 2, &route,
            DecisionPhase::Failover { from: "alpha/gpt".into(), failure: "server".into(), latency_ms: None });
        // A continuation finishing with an in-memory attempt of 1:
        let attempt = attempt_from_brief(archive.path()).or(Some(1)).unwrap();
        record_decision_attempt(archive.path(), Some("dec-fin"), attempt, &route,
            DecisionPhase::Finished { state: AgentState::Completed, verify: Some("merged".into()), latency_ms: None });
        let s = crate::feedback::Store::open_default().unwrap();
        let (end, verify): (String, Option<String>) = s.conn_for_test().query_row(
            "SELECT end_state, verify_outcome FROM decision_attempts WHERE decision_id = 'dec-fin' AND attempt_index = 2",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((end.as_str(), verify.as_deref()), ("done", Some("merged")));
        let first_end: Option<String> = s.conn_for_test().query_row(
            "SELECT end_state FROM decision_attempts WHERE decision_id = 'dec-fin' AND attempt_index = 1",
            [], |r| r.get(0)).unwrap();
        assert_eq!(first_end.as_deref(), Some("failed"), "the finish must not rewrite attempt 1");
    }

    /// An unwritable ratings DB must not fail or stall a dispatch: the
    /// decision still routes the worker, and the write is simply skipped.
    #[cfg(unix)]
    #[tokio::test]
    async fn unwritable_ratings_db_does_not_fail_dispatch() {
        use crate::decision::tests::{answer, fake_service, service};
        let _home = crate::TempNanopiHome::new();
        let feedback = crate::paths::nanopi_home().unwrap().join("feedback");
        std::fs::create_dir_all(&feedback).unwrap();
        let db = feedback.join("ratings.db");
        // A directory where the database should be: every open fails.
        std::fs::create_dir_all(&db).unwrap();
        let x = r#","x_systemone":{"decision_id":"dec-ro","fallback_ladder":[],"reasons":["r"]}"#;
        let (base, _) = fake_service(200, answer("beta/org/third", x), Duration::ZERO).await;
        let (cwd, mut l) = auto_launcher(Some(service(&base)), |_| 0);
        l.program.leading_args = vec!["-c".into(), format!("echo '{OK_ENV}'")];
        l.spec.limits.token_budget = Some(10_000_000);
        let item = auto_item();
        let out = run_item(&l, &item, &item.task, AgentScope::User, cwd.path()).await;
        assert!(!out.is_error, "dispatch must not fail on a broken ratings DB: {}", out.content);
        let e = l.registry.snapshot().into_iter().last().unwrap();
        assert_eq!(e.route.decision_id.as_deref(), Some("dec-ro"));
        // The broken path was left alone: the write failed, it did not replace the store.
        assert!(db.is_dir(), "the unwritable ratings path must be left as it was");
    }

    #[test]
    fn ladder_moves_known_ids_to_the_front_in_ladder_order() {
        use crate::decision::tests::model as m;
        let mut v = vec![m("x/a"), m("x/b"), m("x/c"), m("x/d")];
        apply_ladder(&mut v, &["x/c".into(), "x/zz".into(), "x/a".into(), "x/c".into()]);
        assert_eq!(v.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["x/c", "x/a", "x/b", "x/d"]);
    }

    /// A dead service: the first dispatch records the transport failure, the
    /// next one is skipped by the breaker; both run a random worker.
    #[cfg(unix)]
    #[tokio::test]
    async fn dead_decision_service_falls_back_to_random_then_cools_down() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let svc = crate::decision::tests::service(&format!("http://127.0.0.1:{port}"));
        let (cwd, l) = auto_launcher(Some(svc), |_| 0);
        for label in ["decision service request failed; random fallback", "decision service unavailable (cooling down); random fallback"] {
            let item = auto_item();
            let out = run_item(&l, &item, &item.task, AgentScope::User, cwd.path()).await;
            assert!(!out.is_error, "{label}: {}", out.content);
            let e = l.registry.snapshot().into_iter().last().unwrap();
            assert_eq!(e.route.source.as_deref(), Some("auto"));
            assert_eq!(e.route.decision_id, None);
            let brief = std::fs::read_to_string(e.dir.join("brief.md")).unwrap();
            assert_eq!(crate::agent::brief::front_matter_get(&brief, "route_decision").as_deref(), Some(label));
            assert!(crate::agent::brief::front_matter_get(&brief, "decision_id").is_none());
        }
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
        let card = crate::mode::agent_detail::load_card(&entries[0], std::time::Instant::now());
        let lines = crate::mode::agent_detail::render_card(&card, 80);
        assert!(lines.iter().any(|l| l.text.contains("cache: not reported")));
        assert!(lines.iter().any(|l| l.text.contains("cache (first attempt): 0% input hit · 0 tokens read")));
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
        // The primary was skipped before spawn; allow only one started retry.
        let failed = r#"{"session_id":"s","model":"m","finish_reason":"error","duration_ms":0,"usage":{},"messages":[],"status":"failed","error_kind":"server"}"#;
        l.program.leading_args[1] = format!(r#"
            echo "${{12}}" >> attempts
            printf '{{"type":"session","version":2,"id":"s","timestamp":"now","cwd":"%s","model":"%s","base_url":"%s"}}\n' "$PWD" "${{12}}" "${{14}}" > "$6"
            echo '{failed}'; exit 1"#);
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

    #[cfg(unix)]
    #[tokio::test]
    async fn o6_retry_retains_side_effect_or_ambiguous_attempt_evidence() {
        for (extra, reason) in [
            (r#"printf '%s\n' '{"type":"tool_call","id":"x","timestamp":"now","tool_name":"bash","arguments":{}}' >> "$6""#,
                "potentially side-effecting tool"),
            (r#"touch "$(dirname "$6")/tool-dispatched""#, "potentially side-effecting tool"),
            (r#"echo corrupt >> "$6""#, "invalid, or ambiguous"),
            (r#"rm "$6""#, "missing, invalid"),
        ] {
            let (cwd, l) = guarded_launcher(&fake_provider("rate_limit", extra));
            let out = run_single(&l, &agent_fixture(), "fixed brief body", cwd.path(), None, None, None).await;
            // A transient failure after work continues in place first; the
            // replay refusal applies once the auto-continues are exhausted.
            assert!(out.is_error && out.content.contains(reason), "{}", out.content);
            assert!(out.content.contains("auto-continue 3/3"), "{}", out.content);
            let entry = &l.registry.snapshot()[0];
            assert_eq!(entry.route.account.as_deref(), Some("alpha"));
            assert!(entry.dir.join("report.md").exists());
            assert!(!entry.dir.join("first-attempt").exists());
        }
    }

    /// Fails with `kind` after a side-effecting tool until `fail_runs`
    /// launches have happened, then succeeds. Every launch appends its
    /// model to `attempts`.
    #[cfg(unix)]
    fn flaky_worker(kind: &str, fail_runs: usize) -> String {
        let failure = json!({"session_id":"s","model":"m","finish_reason":"error","duration_ms":1,"usage":{},"messages":[],
            "status":"failed","error_kind":kind,"error":"provider transport failed: send timeout"});
        format!(r#"
            echo "${{12}}" >> attempts
            test -e "$6" || printf '{{"type":"session","version":2,"id":"s","timestamp":"now","cwd":"%s","model":"%s","base_url":"%s"}}\n' "$PWD" "${{12}}" "${{14}}" > "$6"
            touch "$(dirname "$6")/tool-dispatched"
            if [ "$(wc -l < attempts)" -le {fail_runs} ]; then echo '{failure}'; exit 1; fi
            echo '{OK_ENV}'"#)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn transient_failure_after_work_auto_continues_same_transcript() {
        let (cwd, l) = guarded_launcher(&flaky_worker("server", 1));
        let out = run_single(&l, &agent_fixture(), "fixed brief body", cwd.path(), None, None, None).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("auto-continue 1/3: provider server on alpha/gpt-5.4 → alpha/gpt-5.4"), "{}", out.content);
        assert_eq!(std::fs::read_to_string(cwd.path().join("attempts")).unwrap(), "gpt-5.4\ngpt-5.4\n");
        let snap = l.registry.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].state, AgentState::Completed);
        let brief = std::fs::read_to_string(snap[0].dir.join("brief.md")).unwrap();
        let amendments = crate::agent::brief::parse_amendments(&brief);
        assert_eq!(amendments.len(), 1);
        assert!(amendments[0].1.contains("previous model request failed (server)"), "{brief}");
        assert!(!snap[0].dir.join("first-attempt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn auto_continue_gives_up_after_limit_and_skips_non_transient() {
        let (cwd, l) = guarded_launcher(&flaky_worker("server", 99));
        let out = run_single(&l, &agent_fixture(), "fixed brief body", cwd.path(), None, None, None).await;
        assert!(out.is_error);
        for n in 1..=3 { assert!(out.content.contains(&format!("auto-continue {n}/3")), "{}", out.content); }
        assert!(!out.content.contains("auto-continue 4/"), "{}", out.content);
        assert!(out.content.contains("fallback skipped: a potentially side-effecting tool"), "{}", out.content);
        assert_eq!(std::fs::read_to_string(cwd.path().join("attempts")).unwrap().lines().count(), 4);
        assert_eq!(l.registry.snapshot()[0].state, AgentState::Failed);

        for kind in ["auth", "billing", "other"] {
            let (cwd, l) = guarded_launcher(&flaky_worker(kind, 1));
            let out = run_single(&l, &agent_fixture(), "fixed brief body", cwd.path(), None, None, None).await;
            assert!(out.is_error && !out.content.contains("auto-continue"), "{kind}: {}", out.content);
            assert_eq!(std::fs::read_to_string(cwd.path().join("attempts")).unwrap().lines().count(), 1, "{kind}");
        }
    }

    /// Design §1.2 / §5: a real dispatch through `run_body` writes the
    /// supervisor's lifecycle into the child's archive directory, hands the
    /// child its identity, and the result reconciles.
    #[cfg(unix)]
    #[tokio::test]
    async fn supervisor_lifecycle_is_written_to_the_child_timeline() {
        use crate::agent::worker_timeline as tl;
        // The child prints the identity it was handed, so the hand-off is
        // observable without the real binary.
        let script = format!(r#"
            printf '%s\n%s\n' "$NANOPI_TIMELINE_PROC" "$NANOPI_TIMELINE_DISPATCH" > "$(dirname "$6")/identity"
            echo '{OK_ENV}'"#);
        let (cwd, l) = guarded_launcher(&script);
        let out = run_single(&l, &agent_fixture(), "fixed brief body", cwd.path(), None, None, None).await;
        assert!(!out.is_error, "{}", out.content);
        let dir = PathBuf::from(out.metadata.as_ref().unwrap()["agent_dir"].as_str().unwrap());

        // The child received the identity the supervisor recorded.
        let identity = std::fs::read_to_string(dir.join("identity")).expect("child wrote identity");
        let mut lines = identity.lines();
        let proc_id = tl::Id::from_hex(lines.next().unwrap_or_default()).expect("proc id passed");
        let dispatch = tl::Id::from_hex(lines.next().unwrap_or_default()).expect("dispatch passed");

        let journal = tl::read_lines(&dir);
        let has = |k: tl::Kind| journal.iter().any(|l| l.k == k);
        assert!(has(tl::Kind::RunStart), "run_start written");
        assert!(has(tl::Kind::ProcStart), "proc_start written");
        assert!(has(tl::Kind::ProcExit), "proc_exit written");
        assert!(has(tl::Kind::RunEnd), "run_end written");
        assert!(
            journal.iter().any(|l| l.k == tl::Kind::ProcStart && l.target_proc == Some(proc_id) && l.dispatch == Some(dispatch)),
            "proc_start names the child the supervisor handed over"
        );
        assert!(
            journal.iter().any(|l| l.k == tl::Kind::RunEnd && l.dispatch == Some(dispatch)),
            "run_end closes the same dispatch"
        );
        // Supervisor phases are recorded, and the whole dispatch reconciles.
        assert!(journal.iter().any(|l| l.ph == Some(tl::Phase::Queue)), "queue wait recorded");
        let summary = tl::summary(&dir).expect("summary");
        assert_eq!(summary.data_quality, tl::DataQuality::Complete, "{summary:?}");
        assert!(summary.reconciled(), "{summary:?}");
        assert!(summary.wall.queue_ms > 0 || summary.wall.local_ms > 0, "{summary:?}");
    }

    /// Finding 1 / design §1.2: every spawn of one dispatch (auto-continue)
    /// gets its own random `proc`, so attempt 2 is never "dead" because of
    /// attempt 1's `proc_exit`, never pairs with attempt 1's span ids, and
    /// both processes are counted.
    #[cfg(unix)]
    #[tokio::test]
    async fn auto_continue_gives_every_spawn_a_fresh_proc_id() {
        use crate::agent::worker_timeline as tl;
        let script = format!(r#"
            printf '%s\n' "$NANOPI_TIMELINE_PROC" >> "$(dirname "$6")/identities"
            {}"#, flaky_worker("server", 1));
        let (cwd, l) = guarded_launcher(&script);
        let out = run_single(&l, &agent_fixture(), "fixed brief body", cwd.path(), None, None, None).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("auto-continue 1/3"), "{}", out.content);
        let dir = PathBuf::from(out.metadata.as_ref().unwrap()["agent_dir"].as_str().unwrap());

        let handed: Vec<tl::Id> = std::fs::read_to_string(dir.join("identities")).unwrap()
            .lines().map(|l| tl::Id::from_hex(l).expect("proc id")).collect();
        assert_eq!(handed.len(), 2, "two spawns");
        assert_ne!(handed[0], handed[1], "each spawn gets its own proc id");

        let journal = tl::read_lines(&dir);
        let starts: Vec<tl::Id> = journal.iter().filter(|l| l.k == tl::Kind::ProcStart).filter_map(|l| l.target_proc).collect();
        let exits: Vec<tl::Id> = journal.iter().filter(|l| l.k == tl::Kind::ProcExit).filter_map(|l| l.target_proc).collect();
        assert_eq!(starts, handed, "proc_start names each handed-over id");
        assert_eq!(exits, handed, "proc_exit pairs with its own proc_start");

        // Replay the two children on top of the supervisor's real lines:
        // both number their spans from 0, attempt 1 dies with its tool open.
        let supervisor: Vec<tl::TimelineLine> = journal.iter().filter(|l| l.k != tl::Kind::RunEnd).cloned().collect();
        let start2 = supervisor.iter().filter(|l| l.k == tl::Kind::ProcStart).nth(1).unwrap().clone();
        let exit2_pos = supervisor.iter().rposition(|l| l.k == tl::Kind::ProcExit).unwrap();
        let mut mid: Vec<tl::TimelineLine> = supervisor[..exit2_pos].to_vec();
        let first_start = supervisor.iter().find(|l| l.k == tl::Kind::ProcStart).unwrap();
        mid.push(tl::TimelineLine::new(tl::Kind::Boot, handed[0], 0, 0).at(first_start.at));
        mid.push(tl::TimelineLine::new(tl::Kind::Begin, handed[0], 1, 1).at(first_start.at + 1).span(0, tl::Phase::Tool).tool(tl::ToolKind::Bash));
        mid.push(tl::TimelineLine::new(tl::Kind::Boot, handed[1], 0, 0).at(start2.at));
        mid.push(tl::TimelineLine::new(tl::Kind::Begin, handed[1], 1, 1).at(start2.at + 1).span(0, tl::Phase::Tool).tool(tl::ToolKind::Bash));
        let view = tl::live_view(&mid, start2.mono + 5);
        assert_eq!(view.proc, Some(handed[1]), "{view:?}");
        assert_ne!(view.liveness, tl::Liveness::Dead, "attempt 2 is alive: {view:?}");
        assert_eq!(view.state, tl::LiveState::Tool, "{view:?}");

        mid.push(tl::TimelineLine::new(tl::Kind::End, handed[1], 2, 3).at(start2.at + 3).span(0, tl::Phase::Tool).tool(tl::ToolKind::Bash).outcome(tl::Outcome::Ok));
        let mut all = mid.clone();
        all.extend(journal[exit2_pos..].iter().cloned());
        let summary = tl::aggregate(&all);
        assert_eq!(summary.counts.procs, 2, "{summary:?}");
        let tool_tops: Vec<_> = summary.top.iter().filter(|t| t.ph == tl::Phase::Tool).collect();
        assert!(tool_tops.iter().any(|t| t.closed && t.ms == 2), "attempt 2's end closes its own begin: {tool_tops:?}");
        assert!(tool_tops.iter().filter(|t| t.closed).all(|t| t.ms == 2 && t.proc == handed[1]), "no cross-attempt pairing: {tool_tops:?}");
        assert!(summary.reconciled(), "{summary:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn auto_continue_waits_out_health_cooldown() {
        // No hold recorded: the per-attempt backoff applies.
        let (cwd, l) = guarded_launcher(&flaky_worker("rate_limit", 1));
        let out = run_single(&l, &agent_fixture(), "fixed brief body", cwd.path(), None, None, None).await;
        assert!(!out.is_error && out.content.contains("auto-continue 1/3") && out.content.contains("after 15s wait"), "{}", out.content);

        // The child records a 40s model hold (as the real provider layer
        // does); its hint wins and the relaunch stays on the held model.
        let home = tempfile::tempdir().unwrap();
        let hold = format!(r#"printf '{{"accounts":{{}},"models":{{"alpha":{{"gpt-5.4":{{"reason":"rate_limit","since":%s,"until":%s}}}}}}}}' "$(($(date +%s)*1000))" "$(($(date +%s)*1000+40000))" > '{}/model-health.json'"#,
            home.path().display());
        let (cwd, mut l) = guarded_launcher(&format!("{hold}\n{}", flaky_worker("rate_limit", 1)));
        l.spec.health_home = Some(home.path().into());
        let out = run_single(&l, &agent_fixture(), "fixed brief body", cwd.path(), None, None, None).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("auto-continue 1/3")
            && (out.content.contains("after 40s wait") || out.content.contains("after 39s wait")), "{}", out.content);
        assert_eq!(std::fs::read_to_string(cwd.path().join("attempts")).unwrap(), "gpt-5.4\ngpt-5.4\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn continuation_waits_out_short_cooldown_of_original_route() {
        let script = format!(r#"
            printf '{{"type":"session","version":2,"id":"s","timestamp":"now","cwd":"%s","model":"%s","base_url":"%s"}}\n' "$PWD" "${{12}}" "${{14}}" > "$6"
            echo '{OK_ENV}'"#);
        let (cwd, mut first) = guarded_launcher(&script);
        let home = tempfile::tempdir().unwrap();
        first.spec.health_home = Some(home.path().into());
        assert!(!run_single(&first, &agent_fixture(), "task", cwd.path(), None, None, None).await.is_error);
        let mut later = first.clone();
        later.registry = AgentRegistry::with_run_id(&crate::config::AgentConfig::default(), first.registry.run_id().into());
        let entry = later.registry.adopt_from_disk(&crate::paths::project_agents_dir(cwd.path()), "a1").unwrap();
        crate::provider::health::observe(home.path(), "alpha", "gpt-5.4", crate::provider::health::now(),
            Some(crate::provider::ErrorKind::RateLimit)).unwrap();
        let p = prepare_continue(&later, "a1", &entry.dir, cwd.path()).unwrap();
        later.registry.reactivate("a1").unwrap();
        let out = run_body(&later.registry, p).await;
        assert!(!out.is_error && out.content.contains("continuation waited"), "{}", out.content);
        assert_eq!(out.metadata.unwrap()["account"], "alpha");
        // A long (auth, 600s) hold still refuses up front.
        crate::provider::health::observe(home.path(), "alpha", "gpt-5.4", crate::provider::health::now(),
            Some(crate::provider::ErrorKind::Auth)).unwrap();
        assert!(prepare_continue(&later, "a1", &entry.dir, cwd.path()).err().unwrap().contains("original route blocked"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn o6_adopted_worker_resumes_exact_route_with_current_budget() {
        let script = format!(r#"
            printf '{{"type":"session","version":2,"id":"s","timestamp":"now","cwd":"%s","model":"%s","base_url":"%s"}}\n' "$PWD" "${{12}}" "${{14}}" > "$6"
            echo "${{10}}" > "$(dirname "$6")/budget"
            echo '{OK_ENV}'"#);
        let (cwd, first) = guarded_launcher(&script);
        assert!(!run_single(&first, &agent_fixture(), "task", cwd.path(), None, None, None).await.is_error);
        let mut later = first.clone();
        later.registry = AgentRegistry::with_run_id(&crate::config::AgentConfig::default(), first.registry.run_id().into());
        let entry = later.registry.adopt_from_disk(&crate::paths::project_agents_dir(cwd.path()), "a1").unwrap();
        later.spec.budget.max_tokens_per_run = Some(30);
        let record = entry.dir.join(TOOLS_RECORD);
        let saved = std::fs::read_to_string(&record).unwrap();
        std::fs::write(&record, saved.replace(r#""account":"alpha""#, r#""account":"beta""#)).unwrap();
        assert!(prepare_continue(&later, "a1", &entry.dir, cwd.path()).err().unwrap()
            .contains("original account/model cannot be confirmed"));
        std::fs::write(&record, saved).unwrap();
        let p = prepare_continue(&later, "a1", &entry.dir, cwd.path()).unwrap();
        assert_eq!(p.endpoint.as_ref().unwrap().account_id, "alpha");
        later.registry.record_worker_usage("alpha", "gpt-5.4", &json!({"input_tokens":11}));
        later.registry.reactivate("a1").unwrap();
        assert!(!run_body(&later.registry, p).await.is_error);
        assert_eq!(std::fs::read_to_string(entry.dir.join("budget")).unwrap().trim(), "19");
        later.spec.disabled_models = vec!["alpha/*".parse().unwrap()];
        assert!(prepare_continue(&later, "a1", &entry.dir, cwd.path()).err().unwrap().contains("original route blocked"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn o6_explicit_agent_model_never_fails_over() {
        let (cwd, l) = guarded_launcher(&fake_provider("server", ""));
        let agent = AgentConfig { model: Some("alpha/gpt-5.4".into()), ..agent_fixture() };
        let out = run_single(&l, &agent, "fixed brief body", cwd.path(), None, None, None).await;
        assert!(out.is_error);
        assert_eq!(l.registry.snapshot()[0].route.account.as_deref(), Some("alpha"));
    }

    #[test]
    fn m4_capability_checks_and_context_warning() {
        let (_, _, _, ep) = crate::worker_routing::tests::fixture();
        let mut model = WorkerModel { id: "tiny".into(), account: ep.account_id, model: ep.model, tags: crate::models::Tags::EMPTY, context: Some(100), max_difficulty: Difficulty::Medium };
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
        assert!(l.registry.snapshot()[0].pid.is_none(), "the reaped child must not be controllable");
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
            with_contract(json!({"task": "slow task", "background": true})),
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
            .execute(with_contract(json!({"task": "slow task"})), &ToolContext { cwd: cwd.clone() })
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
    async fn background_parallel_is_accepted_outside_single_mode() {
        let cwd = tmp("bg-par-ok");
        let l = launcher(&format!("echo '{OK_ENV}'"), 8, 4);
        let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
        let out = tool
            .execute(with_contract(json!({"tasks": [{"task": "t1"}], "background": true})), &ToolContext { cwd: cwd.clone() })
            .await
            .expect("background is valid in parallel mode");
        assert!(!out.is_error, "{}", out.content);
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v["agents"][0]["id"].as_str(), Some("a1"), "{v}");
        l.registry.wait_background().await;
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
            description: None,
            isolation: None,
            name: None,
            scope: Vec::new(), plan: test_plan(),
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
            description: None,
            isolation: None,
            name: None,
            scope: Vec::new(), plan: test_plan(),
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

    #[cfg(unix)]
    #[test]
    fn o6_continuation_uses_the_original_worktree_or_refuses() {
        let cwd = tmp_repo("o6-cont-worktree");
        let l = launcher("exit 0", 8, 4);
        let first = prepare_run(&l, &agent_fixture(), "task", &cwd, None, None, Some("worktree")).unwrap();
        let wt = first.worktree.as_ref().unwrap();
        let again = prepare_continue(&l, &first.id, &first.dir, &cwd).unwrap();
        assert_eq!(again.command.as_std().get_current_dir(), Some(wt.path.as_path()));
        let status = std::process::Command::new("git").arg("-C").arg(&wt.path)
            .args(["checkout", "-q", "--detach"]).status().unwrap();
        assert!(status.success());
        assert!(prepare_continue(&l, &first.id, &first.dir, &cwd).is_err());
        std::fs::remove_dir_all(&cwd).unwrap();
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
        let mut it = parse_item(&with_contract(json!({"task": "t", "name": name})), "tasks[0]").unwrap();
        it.scope = scope.iter().map(|s| s.to_string()).collect();
        it
    }

    #[test]
    fn m5_scope_parses_and_rejects_bad_shapes() {
        let it = parse_item(&with_contract(json!({"task": "t", "scope": ["src/a/**", "README.md"]})), "tasks[0]").unwrap();
        assert_eq!(it.scope, vec!["src/a/**", "README.md"]);
        assert!(parse_item(&with_contract(json!({"task": "t", "scope": "src/**"})), "tasks[0]").unwrap_err().contains("tasks[0].scope"));
        assert!(parse_item(&with_contract(json!({"task": "t", "scope": [""]})), "tasks[0]").is_err());
        assert!(parse_item(&with_contract(json!({"task": "t", "scope": [1]})), "tasks[0]").is_err());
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
    fn o5_auto_worktree_requires_isolation_only_for_parallel_writers() {
        let on = MergePolicy { auto_worktree: true, ..Default::default() };
        let mut items = vec![scoped("A", &[]), scoped("B", &[]), scoped("R", &[])];
        items[1].tools = Some(vec!["Bash_tool".into()]);
        items[2].tools = Some(vec!["read".into(), "grep".into()]);
        assert!(apply_auto_worktree(&MergePolicy::default(), &mut items).is_none());
        assert!(items.iter().all(|i| i.isolation.is_none()));
        let note = apply_auto_worktree(&on, &mut items).expect("note");
        assert!(note.contains("2 parallel write task"), "{note}");
        assert_eq!(items.iter().map(|i| i.isolation.is_some()).collect::<Vec<_>>(), [true, true, false]);
        let mut single = vec![scoped("A", &[]), items[2].clone()];
        assert!(apply_auto_worktree(&on, &mut single).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn o5_requested_worktrees_refuse_dispatch_without_isolation() {
        let plain = tempfile::tempdir().unwrap();
        let unborn = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git").args(["init", "-q"])
            .current_dir(unborn.path()).status().unwrap().success());
        let marker = plain.path().join("child-started");
        let script = format!("touch '{}'; echo '{OK_ENV}'", marker.display());
        let mut l = launcher(&script, 1, 1);
        l.spec.merge.auto_worktree = true;
        for cwd in [plain.path(), unborn.path()] {
            let out = run_single(&l, &agent_fixture(), "t", cwd, None, None, Some("worktree")).await;
            assert!(out.is_error && out.content.contains("not dispatched"), "{}", out.content);
            assert!(!marker.exists());
        }
        let items = vec![scoped("A", &[]), scoped("B", &[])];
        let out = run_parallel(&l, items, AgentScope::User, plain.path()).await;
        assert!(out.is_error && out.content.matches("not dispatched").count() == 2, "{}", out.content);
        assert!(!marker.exists());

        // A failed reservation/creation must not consume the only live slot.
        let out = run_single(&l, &agent_fixture(), "t", plain.path(), None, None, None).await;
        assert!(!out.is_error && marker.exists(), "{}", out.content);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn o5_worktree_requirement_with_git_missing() {
        // Isolate PATH changes from other tests by rerunning just this test.
        const CHILD: &str = "NANOPI_TEST_O5_NO_GIT_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let repo = tmp_repo("o5-no-git");
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tool::agent::tests::o5_worktree_requirement_with_git_missing"])
                .env(CHILD, "1").env("PATH", "").current_dir(&repo).output().unwrap();
            let _ = std::fs::remove_dir_all(&repo);
            assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stdout));
            return;
        }
        let cwd = std::env::current_dir().unwrap();
        assert!(cwd.join(".git").is_dir());
        let l = launcher("exit 99", 1, 1);
        let out = run_single(&l, &agent_fixture(), "t", &cwd, None, None, Some("worktree")).await;
        assert!(out.is_error && out.content.contains("Git is unavailable")
            && out.content.contains("not dispatched"), "{}", out.content);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn o7_queue_execution_and_cancellation_are_distinct() {
        let cwd = tempfile::tempdir().unwrap();
        let l = launcher(&format!("sleep 0.05; echo '{OK_ENV}'"), 2, 1);
        let permit = l.registry.acquire_run().await;
        let prepared = prepare_run(&l, &agent_fixture(), "task", cwd.path(), None, None, None).unwrap();
        let dir = prepared.dir.clone();
        let run = run_body(&l.registry, prepared);
        tokio::pin!(run);
        assert!(tokio::time::timeout(Duration::from_millis(40), &mut run).await.is_err());
        assert_eq!(l.registry.snapshot()[0].state, AgentState::Queued);
        drop(permit);
        let out = run.await;
        assert!(!out.is_error, "{}", out.content);
        let meta = out.metadata.unwrap();
        let timings = LifecycleTimings::load(&dir);
        assert!(timings.queue_ms.unwrap() >= 40);
        assert!(timings.execution_ms.unwrap() >= 50);
        assert_eq!(meta["timings"], json!(timings));
        assert!(meta["timings"].get("merge_ms").is_none());

        let _permit = l.registry.acquire_run().await;
        let prepared = prepare_run(&l, &agent_fixture(), "task", cwd.path(), None, None, None).unwrap();
        let dir = prepared.dir.clone();
        assert!(tokio::time::timeout(Duration::from_millis(40), run_body(&l.registry, prepared)).await.is_err());
        let timings = LifecycleTimings::load(&dir);
        assert!(timings.queue_ms.unwrap() >= 40);
        assert_eq!(timings.execution_ms, None);
        assert_eq!(l.registry.snapshot()[1].state, AgentState::Stopped);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn o7_batch_times_premerge_and_shared_verification_separately() {
        let repo = tmp_repo("o7-timing");
        let script = "echo x > \"file-$NANOPI_AGENT_ID.txt\"; echo '{OK_ENV}'".replace("{OK_ENV}", OK_ENV);
        let mut l = launcher(&script, 8, 4);
        l.spec.merge = MergePolicy {
            premerge_command: Some("sleep 0.08; test ! -f file-a2.txt".into()),
            postbatch_command: Some("sleep 0.08; exit 3".into()),
            auto_worktree: true,
            ..Default::default()
        };
        let items = vec![scoped("A", &[]), scoped("B", &[])];
        let out = run_parallel(&l, items, AgentScope::User, &repo).await;
        assert!(out.is_error && out.content.contains("verify_failed"), "{}", out.content);
        let meta = out.metadata.unwrap();
        let shared = meta["postbatch_verify_ms"].as_u64().unwrap();
        assert!(shared >= 80);
        assert!(meta["batch_elapsed_ms"].as_u64().unwrap() >= shared + 80);
        for (entry, item) in l.registry.snapshot().iter().zip(meta["tasks"].as_array().unwrap()) {
            let timings = LifecycleTimings::load(&entry.dir);
            assert!(timings.premerge_verify_ms.unwrap() >= 80);
            assert!(timings.merge_ms.is_some());
            assert_eq!(timings.postbatch_verify_ms, (entry.id == "a1").then_some(shared));
            assert_eq!(item["timings"]["premerge_verify_ms"], json!(timings.premerge_verify_ms));
            assert!(item["timings"].get("postbatch_verify_ms").is_none());
        }
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn o4_split_checks_gate_individual_merges_and_report_integration_failure() {
        let repo = tmp_repo("o4checks");
        let checks = tempfile::tempdir().unwrap();
        let log = checks.path().join("checks.log");
        let script = "echo x > \"file-$NANOPI_AGENT_ID.txt\"; echo '{OK_ENV}'".replace("{OK_ENV}", OK_ENV);
        let mut l = launcher(&script, 8, 4);
        let cfg: crate::config::Config = toml::from_str(&format!(r#"
[orchestrator]
preference = "fast"
[workers]
auto_worktree = true
[verify]
command = "exit 99"
premerge_command = "echo premerge >> '{}'; test ! -f file-a2.txt"
postbatch_command = "echo postbatch >> '{}'; test -f file-a1.txt && echo integrated >&2; exit 3"
"#, log.display(), log.display())).unwrap();
        let (_, store, _, ep) = crate::worker_routing::tests::fixture();
        l.spec.configure(checks.path(), store, &cfg, ep);
        let out = run_parallel(&l, vec![scoped("A", &[]), scoped("B", &[])], AgentScope::User, &repo).await;
        assert!(out.content.contains("verify_failed") && out.content.contains("was NOT merged"), "{}", out.content);
        // Fast: the batch defers to the repo's integration round.
        assert!(out.content.contains("integration verify after 1 merge(s): deferred (Fast)"), "{}", out.content);
        assert_eq!(out.metadata.unwrap()["integration_verify"], "deferred");
        let line = fast_report(&l.registry, &mut String::new(), 20).await;
        assert!(line.contains("after 1 merge(s) (a1): FAILED"), "{line}");
        assert!(line.contains("already merged; no rollback was performed") && line.contains("integrated"), "{line}");
        assert!(repo.join("file-a1.txt").exists());
        assert!(!repo.join("file-a2.txt").exists());
        assert_eq!(std::fs::read_to_string(log).unwrap(), "premerge\npremerge\npostbatch\n");
        let brief = repo.join(".nanopi/agents").join(l.registry.run_id()).join("a1/brief.md");
        assert!(std::fs::read_to_string(brief).unwrap().contains("run only targeted checks relevant to this brief"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A launcher whose profile prefers Fast, configured from `extra` TOML.
    #[cfg(unix)]
    fn fast_launcher(script: &str, home: &Path, extra: &str) -> Launcher {
        let mut l = launcher(script, 8, 4);
        let cfg: crate::config::Config =
            toml::from_str(&format!("[orchestrator]\npreference = \"fast\"\n{extra}")).unwrap();
        let (_, store, _, ep) = crate::worker_routing::tests::fixture();
        l.spec.configure(home, store, &cfg, ep);
        l
    }

    /// Drain the outbox into `seen` until a Fast round report shows up.
    #[cfg(unix)]
    async fn fast_report(reg: &AgentRegistry, seen: &mut String, secs: u64) -> String {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(r) = reg.take_reports() {
                seen.push_str(&r);
                seen.push('\n');
            }
            if let Some(line) = seen.lines().find(|l| l.contains("Fast round]")) {
                return line.to_string();
            }
            assert!(Instant::now() < deadline, "no Fast round report; outbox so far:\n{seen}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[cfg(unix)]
    async fn wait_file(path: &Path, secs: u64) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while !path.exists() {
            assert!(Instant::now() < deadline, "{} never appeared", path.display());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    fn git_restore(repo: &Path, file: &str) {
        let ok = std::process::Command::new("git").arg("-C").arg(repo)
            .args(["checkout", "-q", file]).status().unwrap().success();
        assert!(ok);
    }

    /// Fast: the post-batch check waits for every Fast worker on the repo,
    /// including an independent background dispatch still running after a
    /// parallel batch merged, then runs exactly once on the final tree.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fast_round_spans_background_and_parallel_dispatches_and_checks_once() {
        let repo = tmp_repo("fast-round");
        let checks = tempfile::tempdir().unwrap();
        let (log, gate) = (checks.path().join("checks.log"), checks.path().join("gate"));
        let script = format!(
            "echo x > \"file-$NANOPI_AGENT_ID.txt\"; if [ \"$NANOPI_AGENT_ID\" = a1 ]; then \
             while [ ! -f '{}' ]; do sleep 0.05; done; fi; echo '{OK_ENV}'", gate.display());
        let l = fast_launcher(&script, checks.path(), &format!(
            "[verify]\npostbatch_command = '''ls file-*.txt | wc -l | tr -d ' ' >> '{}' '''\n", log.display()));
        let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
        let ctx = ToolContext { cwd: repo.clone() };

        let bg = tool.execute(with_contract(json!({"task": "slow", "background": true, "isolation": "worktree"})), &ctx).await.unwrap();
        assert!(!bg.is_error, "{}", bg.content);
        let out = tool.execute(with_contract(json!({"tasks": [
            {"task": "a", "isolation": "worktree"}, {"task": "b", "isolation": "worktree"}]})), &ctx).await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("integration verify after 2 merge(s): deferred (Fast)"), "{}", out.content);
        assert_eq!(out.metadata.as_ref().unwrap()["integration_verify"], "deferred");
        assert!(repo.join("file-a2.txt").exists() && repo.join("file-a3.txt").exists());

        // a1 is still running: the round is open, nothing has been checked.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let mut seen = l.registry.take_reports().unwrap_or_default();
        assert!(!log.exists() && !seen.contains("Fast round"), "{seen}");

        std::fs::write(&gate, "").unwrap();
        l.registry.wait_background().await;
        let line = fast_report(&l.registry, &mut seen, 20).await;
        assert!(line.contains("after 3 merge(s)") && line.contains(": passed"), "{line}");
        for id in ["a1", "a2", "a3"] {
            assert!(line.contains(id), "{line}");
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "3\n", "one check, on the final tree");
        let shared = LifecycleTimings::load(&repo.join(".nanopi/agents").join(l.registry.run_id()).join("a1"));
        assert!(shared.postbatch_verify_ms.is_some());
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Fast: a chain defers like a parallel batch (no second check of its own).
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fast_chain_defers_to_one_round_check() {
        let repo = tmp_repo("fast-chain");
        let checks = tempfile::tempdir().unwrap();
        let log = checks.path().join("checks.log");
        let script = format!("echo x > \"file-$NANOPI_AGENT_ID.txt\"; echo '{OK_ENV}'");
        let l = fast_launcher(&script, checks.path(), &format!(
            "[verify]\npostbatch_command = '''echo check >> '{}' '''\n", log.display()));
        let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
        let out = tool.execute(with_contract(json!({"chain": [
            {"task": "a", "isolation": "worktree"}, {"task": "b {previous}", "isolation": "worktree"}]})),
            &ToolContext { cwd: repo.clone() }).await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("deferred (Fast)") && !out.content.contains("integration verify on"), "{}", out.content);
        let line = fast_report(&l.registry, &mut String::new(), 20).await;
        assert!(line.contains("after 2 merge(s) (a1, a2): passed"), "{line}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "check\n");
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Fast: the round check holds no merge lock. A manual merge that lands
    /// while it runs supersedes that result; the check reruns on the final
    /// tree, and only that result is reported. A failure leaves the merges.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fast_round_rechecks_when_a_merge_lands_during_the_check() {
        let repo = tmp_repo("fast-recheck");
        let checks = tempfile::tempdir().unwrap();
        let (log, started, release) = (checks.path().join("checks.log"), checks.path().join("started"), checks.path().join("release"));
        let script = format!("echo x > \"file-$NANOPI_AGENT_ID.txt\"; echo '{OK_ENV}'");
        let l = fast_launcher(&script, checks.path(), &format!(
            "[workers]\nmerge_wait_minutes = 0\n[verify]\npostbatch_command = '''n=$(ls file-*.txt | wc -l | tr -d ' '); \
             echo $n >> '{}'; touch '{}'; while [ ! -f '{}' ]; do sleep 0.05; done; test $n -lt 2 '''\n",
            log.display(), started.display(), release.display()));
        let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
        let ctx = ToolContext { cwd: repo.clone() };
        let single = with_contract(json!({"task": "t", "isolation": "worktree"}));

        // a1 cannot merge into a dirty main tree and no waiter retries it.
        std::fs::write(repo.join("README.md"), "user is editing\n").unwrap();
        let out = tool.execute(single.clone(), &ctx).await.unwrap();
        assert_eq!(out.metadata.as_ref().unwrap()["worktree_outcome"], "pending");
        git_restore(&repo, "README.md");

        // a2 merges; the round settles and the check starts.
        let out = tool.execute(single.clone(), &ctx).await.unwrap();
        assert_eq!(out.metadata.as_ref().unwrap()["worktree_outcome"], "merged");
        wait_file(&started, 20).await;

        // `/agents merge a1` while the check runs: not blocked by it.
        let (reg, spec) = (l.registry.clone(), l.spec.clone());
        let merged = tokio::task::spawn_blocking(move || merge_agent_with(&reg, &spec, "a1")).await.unwrap().unwrap();
        assert!(merged.contains("merged"), "{merged}");
        assert!(!release.exists());
        std::fs::write(&release, "").unwrap();

        let mut seen = String::new();
        let line = fast_report(&l.registry, &mut seen, 20).await;
        assert!(line.contains("after 2 merge(s) (a2, a1): FAILED — changes were already merged; no rollback was performed"), "{line}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        if let Some(r) = l.registry.take_reports() {
            seen.push_str(&r);
        }
        // The first run (1 file, would pass) is reported as interim only.
        let interim = seen.lines().find(|l| l.contains("Fast round superseded]")).expect(&seen);
        assert!(interim.contains("interim result after 1 merge(s) (a2): passed") && interim.contains("NOT final")
            && interim.contains("1 merge(s) (a1) landed during the check"), "{interim}");
        assert_eq!(seen.matches("Fast round]").count(), 1, "{seen}");
        assert_eq!(seen.matches("Fast round superseded]").count(), 1, "{seen}");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "1\n2\n");
        assert!(repo.join("file-a1.txt").exists() && repo.join("file-a2.txt").exists());

        // A later manual merge after the round settled starts a new round.
        std::fs::remove_file(&started).unwrap();
        std::fs::write(repo.join("README.md"), "editing again\n").unwrap();
        let out = tool.execute(single, &ctx).await.unwrap();
        assert_eq!(out.metadata.as_ref().unwrap()["worktree_outcome"], "pending");
        git_restore(&repo, "README.md");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!started.exists(), "nothing landed, so no check");
        let (reg, spec) = (l.registry.clone(), l.spec.clone());
        tokio::task::spawn_blocking(move || merge_agent_with(&reg, &spec, "a3")).await.unwrap().unwrap();
        let line = fast_report(&l.registry, &mut String::new(), 20).await;
        assert!(line.contains("after 1 merge(s) (a3): FAILED"), "{line}");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "1\n2\n3\n");
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Fast: an unisolated write-capable worker joins the round; a change it
    /// makes in the main tree (tracked edit, further edit to an already
    /// modified file, new or rewritten untracked file) is detected from the
    /// Git state before and after it, and triggers the check. No change,
    /// or a read-only worker, does not.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fast_round_checks_direct_edits_by_unisolated_writers() {
        let repo = tmp_repo("fast-direct");
        let checks = tempfile::tempdir().unwrap();
        let log = checks.path().join("checks.log");
        let script = format!("case \"$NANOPI_AGENT_ID\" in a1|a3|a4) echo edit >> README.md;; \
             a5) echo new > notes.txt;; a6) echo rewritten > notes.txt;; esac; echo '{OK_ENV}'");
        let l = fast_launcher(&script, checks.path(), &format!(
            "[verify]\npostbatch_command = '''echo check >> '{}' '''\n", log.display()));
        let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
        let ctx = ToolContext { cwd: repo.clone() };
        let quiet = |what: &str| {
            std::thread::sleep(Duration::from_millis(300));
            let reports = l.registry.take_reports().unwrap_or_default();
            assert!(!reports.contains("Fast round"), "{what}: {reports}");
        };

        // a1 is read-only by its allowlist: not watched, even though it wrote.
        let out = tool.execute(with_contract(json!({"task": "t", "tools": ["read"]})), &ctx).await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        quiet("read-only worker");
        // a2 may write but changes nothing.
        tool.execute(with_contract(json!({"task": "t"})), &ctx).await.unwrap();
        quiet("unchanged tree");
        let mut checks_run = 0;
        for (id, what) in [("a3", "tracked edit"), ("a4", "further edit to a modified file"),
                           ("a5", "new untracked file"), ("a6", "rewritten untracked file")] {
            tool.execute(with_contract(json!({"task": "t"})), &ctx).await.unwrap();
            let line = fast_report(&l.registry, &mut String::new(), 20).await;
            assert!(line.contains(&format!("after 0 merge(s) and 1 direct change(s) ({id}): passed")), "{what}: {line}");
            checks_run += 1;
        }
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "check\n".repeat(checks_run));
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Fast: an automatic pending merge keeps the round open; the check
    /// runs only after the waiter lands it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fast_round_waits_for_pending_merge_waiter() {
        let repo = tmp_repo("fast-pending");
        let checks = tempfile::tempdir().unwrap();
        let log = checks.path().join("checks.log");
        let script = format!("echo x > \"file-$NANOPI_AGENT_ID.txt\"; echo '{OK_ENV}'");
        let l = fast_launcher(&script, checks.path(), &format!(
            "[workers]\nmerge_wait_minutes = 1\n[verify]\npostbatch_command = '''ls file-*.txt >> '{}' '''\n", log.display()));
        let tool = AgentTool::with_parts(l.registry.clone(), l.spec.clone(), l.program.clone());
        std::fs::write(repo.join("README.md"), "user is editing\n").unwrap();
        let out = tool.execute(with_contract(json!({"task": "t", "isolation": "worktree"})), &ToolContext { cwd: repo.clone() }).await.unwrap();
        assert_eq!(out.metadata.as_ref().unwrap()["worktree_outcome"], "pending");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!log.exists());
        git_restore(&repo, "README.md");
        let line = fast_report(&l.registry, &mut String::new(), 45).await;
        assert!(line.contains("after 1 merge(s) (a1): passed"), "{line}");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "file-a1.txt\n");
        let _ = std::fs::remove_dir_all(&repo);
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
        assert!(out.content.contains("auto_worktree: required isolation for 2"), "{}", out.content);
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
            record_worktree_outcome(&dir, &wt, &out, None);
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
            format!(r#"d="$(dirname "$4")"; echo "$*" >> "$d/argv.log";
                printf '{{"type":"session","version":2,"id":"s","timestamp":"now","cwd":"%s","model":"M","base_url":"U"}}\n' "$PWD" > "$6";
                echo '{OK_ENV}'"#)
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
            let _ = std::fs::remove_dir_all(&cwd);
        }

        #[tokio::test]
        async fn o6_adopted_tools_fail_closed() {
            let cwd = tmp("cont-o6-tools");
            let first = launcher(&logging_script(), 8, 4);
            let agent = with_tools(Some(vec!["read", "mcp__fake__echo"]));
            run_single(&first, &agent, "t", &cwd, None, None, None).await;
            let d = dir(&first, &cwd, "a1");
            let later = later_process(&first);
            let blocked = || prepare_continue(&later, "a1", &d, &cwd).err().unwrap();
            assert!(blocked().contains("MCP grants do not carry over"));
            std::fs::write(d.join(TOOLS_RECORD), r#"{"tools":[]}"#).unwrap();
            assert!(blocked().contains("tool privileges cannot be confirmed"));
            std::fs::remove_file(d.join(TOOLS_RECORD)).unwrap();
            assert!(blocked().contains("tool privileges cannot be confirmed"));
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
            assert!(prepare_continue(&w.l, "a1", &w.dir("a1"), &w.cwd)
                .err().unwrap().contains("MCP grants are unavailable"));
            let again = prepare_continue_with_channel(&w.l, "a1", &w.dir("a1"), Some(w.server.clone())).unwrap();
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
                "d=\"$(dirname \"$4\")\"; sleep 300 & echo $! > \"$d/gc.pid\"; echo $$ > \"$d/child.pid\"; touch \"$d/started\"; \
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
                    let c = std::fs::read_to_string(self.dir(id).join("child.pid")).unwrap().trim().parse().unwrap();
                    let g = self.grandchild(id);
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
            let call = rig.call(with_contract(json!({"task": "long", "background": false})));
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
            let call = rig.call(with_contract(json!({"tasks": [{"task": "one"}, {"task": "two"}], "background": false})));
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
            let call = rig.call(with_contract(json!({"chain": [{"task": "first"}, {"task": "second after {previous}"}], "background": false})));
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

        /// Collect outbox text until `cond` holds on everything seen so far.
        async fn reports_until(rig: &Rig, what: &str, cond: impl Fn(&str) -> bool) -> String {
            let mut text = String::new();
            until(what, || {
                if let Some(more) = rig.l.registry.take_reports() {
                    text.push_str(&more);
                    text.push_str("\n\n");
                }
                cond(&text)
            })
            .await;
            text
        }

        async fn returns_fast(call: tokio::task::JoinHandle<Result<ToolOutput, ToolError>>) -> Value {
            let out = tokio::time::timeout(Duration::from_secs(5), call)
                .await
                .expect("a background dispatch must return at once")
                .unwrap()
                .unwrap();
            assert!(!out.is_error, "{}", out.content);
            serde_json::from_str(&out.content).unwrap()
        }

        /// TUI default: a parallel call returns at once with one id per
        /// task; each agent reports on its own when it finishes.
        #[tokio::test]
        async fn background_parallel_returns_at_once_and_reports_individually() {
            let rig = Rig::new("bg-par");
            let call = rig.call(with_contract(json!({"tasks": [
                {"task": "one", "name": "Curie"}, {"task": "two"}, {"task": "three", "description": "third job"}
            ]})));
            let v = returns_fast(call).await;
            let agents = v["agents"].as_array().unwrap();
            assert_eq!(agents.len(), 3, "{v}");
            let ids: Vec<&str> = agents.iter().map(|a| a["id"].as_str().unwrap()).collect();
            assert_eq!(ids, ["a1", "a2", "a3"]);
            assert!(agents.iter().all(|a| a["name"].as_str().is_some_and(|n| !n.is_empty())), "{v}");
            for a in agents {
                assert!(matches!(a["state"].as_str(), Some("queued" | "running")), "{a}");
                assert!(a["archive_path"].as_str().is_some(), "{a}");
            }
            for id in ids.iter() {
                rig.started(id).await;
            }
            assert!(!rig.l.registry.has_pending_reports());
            rig.release("a2");
            let text = reports_until(&rig, "a2's report", |t| t.contains("[agent a2 finished: done]")).await;
            assert!(!text.contains("a1 finished") && !text.contains("a3 finished"), "{text}");
            assert_alive(&rig, &["a1", "a3"]);
            rig.release("a1");
            rig.release("a3");
            reports_until(&rig, "the rest", |t| t.contains("a1 finished: done") && t.contains("a3 finished: done")).await;
            rig.drain().await;
        }

        /// A background chain returns at once with a chain id; steps run in
        /// order, `{previous}` carries step k's report into step k+1, each
        /// step reports, then one final chain notice.
        #[tokio::test]
        async fn background_chain_returns_at_once_and_runs_steps_in_order() {
            let rig = Rig::new("bg-chain");
            let call = rig.call(with_contract(json!({"chain": [
                {"task": "first", "description": "gather facts"},
                {"task": "second sees: {previous}", "description": "use facts"}
            ]})));
            let v = returns_fast(call).await;
            assert_eq!(v["chain"].as_str(), Some("c1"), "{v}");
            assert_eq!(v["steps"].as_array().unwrap().len(), 2, "{v}");
            rig.started("a1").await;
            assert_eq!(rig.l.registry.snapshot().len(), 1, "step 2 waits for step 1");
            // list_agents shows the step not yet started.
            let list = crate::tool::agent_ctl::ListAgentsTool::with_registry(rig.l.registry.clone())
                .execute(json!({}), &ToolContext { cwd: rig.cwd.clone() }).await.unwrap();
            let lv: Value = serde_json::from_str(&list.content).unwrap();
            let queued: Vec<&Value> = lv["agents"].as_array().unwrap().iter().filter(|a| a["state"] == "queued").collect();
            assert_eq!(queued.len(), 1, "{lv}");
            assert_eq!(queued[0]["description"].as_str(), Some("use facts"), "{lv}");
            assert_eq!(queued[0]["chain_step"].as_str(), Some("chain step 2/2"), "{lv}");
            let a1 = lv["agents"].as_array().unwrap().iter().find(|a| a["id"] == "a1").unwrap();
            assert_eq!(a1["chain_step"].as_str(), Some("chain step 1/2"), "{lv}");

            rig.release("a1");
            rig.started("a2").await;
            let brief = std::fs::read_to_string(rig.dir("a2").join("brief.md")).unwrap();
            let report1 = std::fs::read_to_string(rig.dir("a1").join("report.md")).unwrap();
            let body1 = report1.lines().rev().find(|l| !l.trim().is_empty()).unwrap().trim().to_string();
            assert!(brief.contains("second sees:") && brief.contains(&body1), "{{previous}} = step 1's report: {brief}");
            rig.release("a2");
            let text = reports_until(&rig, "the chain notice", |t| t.contains("[chain c1 finished")).await;
            let (p1, p2, pc) = (text.find("[agent a1 finished: done]"), text.find("[agent a2 finished: done]"), text.find("[chain c1 finished: done]"));
            assert!(p1.is_some() && p2.is_some() && pc.is_some(), "{text}");
            assert!(p1 < p2 && p2 < pc, "in order: {text}");
            rig.drain().await;
        }

        /// The first step that does not end done ends the chain; later steps
        /// never start.
        #[tokio::test]
        async fn background_chain_stops_at_first_failure() {
            let rig = Rig::new("bg-chain-fail");
            let call = rig.call(with_contract(json!({"chain": [
                {"task": "first"}, {"task": "second", "agent": "no-such-agent-here"}, {"task": "third"}
            ]})));
            returns_fast(call).await;
            rig.started("a1").await;
            rig.release("a1");
            let text = reports_until(&rig, "the chain notice", |t| t.contains("[chain c1 finished")).await;
            assert!(text.contains("[chain c1 finished: failed at step 2/3"), "{text}");
            assert_eq!(rig.l.registry.snapshot().len(), 1, "step 3 never starts");
            let views = rig.l.registry.chain_views();
            assert_eq!(views[2].state, "skipped", "{views:?}");
            rig.drain().await;
        }

        /// stop_agent on the running step stops the chain: the remaining
        /// steps never start and are marked skipped.
        #[tokio::test]
        async fn stop_agent_on_a_background_chain_step_cancels_the_rest() {
            let rig = Rig::new("bg-chain-stop");
            let call = rig.call(with_contract(json!({"chain": [{"task": "first"}, {"task": "second"}, {"task": "third"}]})));
            returns_fast(call).await;
            rig.started("a1").await;
            let tool = crate::tool::agent_ctl::StopAgentTool::with_registry(rig.l.registry.clone());
            let out = tool.execute(json!({"id": "a1"}), &ToolContext { cwd: rig.cwd.clone() }).await.unwrap();
            assert!(!out.is_error, "{}", out.content);
            let text = reports_until(&rig, "the chain notice", |t| t.contains("[chain c1 finished")).await;
            assert!(text.contains("[agent a1 finished: stopped]"), "{text}");
            assert!(text.contains("[chain c1 finished: stopped at step 1/3"), "{text}");
            assert_eq!(rig.l.registry.snapshot().len(), 1, "later steps never start");
            let states: Vec<&str> = rig.l.registry.chain_views().iter().map(|v| v.state).collect();
            assert_eq!(states, ["started", "skipped", "skipped"]);
            rig.reaped(&["a1"]).await;
            rig.drain().await;
        }

        /// The chain id itself can be stopped too.
        #[tokio::test]
        async fn stopping_the_chain_id_stops_the_chain() {
            let rig = Rig::new("bg-chain-stop-id");
            returns_fast(rig.call(with_contract(json!({"chain": [{"task": "first"}, {"task": "second"}]})))).await;
            rig.started("a1").await;
            rig.l.registry.stop("c1").unwrap();
            let text = reports_until(&rig, "the chain notice", |t| t.contains("[chain c1 finished")).await;
            assert!(text.contains("stopped at step 1/2"), "{text}");
            assert_eq!(rig.l.registry.snapshot().len(), 1);
            assert!(rig.l.registry.stop("c1").is_err(), "already finished");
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
            let call = rig.call(with_contract(json!({"task": "long", "background": true})));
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
            let call = rig.call(with_contract(json!({"task": "long", "background": false})));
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
            let call = rig.call(with_contract(json!({"task": "long", "background": false})));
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
            let call = rig.call(with_contract(json!({"task": "long", "background": false})));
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
            let call = rig.call(with_contract(json!({"tasks": [{"task": "one"}, {"task": "two"}], "background": false})));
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
            let call = rig.call(with_contract(json!({"tasks": [{"task": "one"}, {"task": "two"}], "background": false})));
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
            let call = rig.call(with_contract(json!({"chain": [{"task": "first"}, {"task": "second"}], "background": false})));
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
            let call = rig.call(with_contract(json!({"task": "long", "background": false})));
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
            let call = rig.call(with_contract(json!({"chain": [{"task": "first"}, {"task": "second"}], "background": false})));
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
