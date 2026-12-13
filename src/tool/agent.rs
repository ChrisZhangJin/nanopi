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
use crate::agent::difficulty::Difficulty;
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

    /// The post-batch check Economy integration rounds run, when the profile
    /// prefers Economy and a post-batch check is configured.
    pub(crate) fn fast_round_check(&self) -> Option<super::fast_rounds::Check> {
        if self.routing.as_ref()?.preference != Some(crate::config::WorkPreference::Economy) {
            return None;
        }
        let command = self.merge.stage_command(self.merge.postbatch_command.as_deref())?;
        Some(super::fast_rounds::Check {
            command: command.to_owned(),
            timeout: self.merge.verify_timeout.unwrap_or(crate::worktree::DEFAULT_VERIFY_TIMEOUT),
        })
    }

    /// Hold an Economy round open on `repo` while some activity may merge there.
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
    /// v0.19: id of an earlier agent in this run that this dispatch redoes.
    supersedes: Option<String>,
    /// The dispatch contract: 1–2 goals and 1–12 steps (each naming its
    /// goal), carried into the brief's `## Goals`/`## Steps` and
    /// `plan.json`. Its step count decides the task's difficulty.
    plan: crate::agent::brief::DispatchPlan,
}

#[cfg(test)]
impl AgentItem {
    /// Decided by the plan's step count: 1–4 easy, 5–8 medium, 9–12 hard.
    fn difficulty(&self) -> crate::agent::difficulty::Difficulty {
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
    let supersedes = opt_str_field(it, prefix, "supersedes")?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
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
        supersedes,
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
                "available; split it into smaller tasks (chain or parallel) to fit. ",
                "Put repeated verification (builds, tests, lint, diff --check, packaging) ",
                "only in the last step; earlier steps only read and edit locally. Keep a ",
                "small task's brief short: give the facts already confirmed, merge ",
                "independent reads, one edit then one check. State the report shape in the ",
                "brief: steps are the ledger, the report is the conclusion — exactly four ",
                "sections (per-goal verdict: met or unmet with evidence, including the ",
                "final verification's real exit code; files changed; deviations from the ",
                "brief; open issues), never repeating details a step summary already ",
                "records, at most 40 lines, no checklist. Small exemption: a 1-2 step task ",
                "that ran without deviations may end its last `step_done` summary with a ",
                "lone line `final`; that counts as the final report. More than one goal, ",
                "any deviation, or an interruption still requires the full report. Size ",
                "each step to finish within 30 minutes; on a `step_overdue` warning stop ",
                "the agent, review its work, split the rest into smaller steps and ",
                "redispatch.\n\n",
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
                    "supersedes": {
                        "type": "string",
                        "description": "id of an earlier agent in this run that this dispatch redoes (its outcome counts against its model)"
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
                                "scope": {"type": "array", "items": {"type": "string"}, "description": "optional: path globs this task will write (e.g. [\"src/net/**\"]). Advisory: told to the agent, and overlapping scopes across the batch produce a warning."},
                                "supersedes": {"type": "string", "description": "id of an earlier agent in this run that this dispatch redoes (its outcome counts against its model)"}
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
                                "name": {"type": "string", "description": "optional: the agent's name, shown to the user in place of its id: pick the one that suits the task from this session's agent names in your instructions; never reuse one."},
                                "supersedes": {"type": "string", "description": "id of an earlier agent in this run that this dispatch redoes (its outcome counts against its model)"}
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
    let prepared = prepare_routed_run(l, &cfg, task, run_cwd, item.description.as_deref(), item.name.as_deref(), item.isolation.as_deref(), item.role.as_deref(), Some(&item.plan));
    if let Ok(p) = &prepared {
        note_supersedes(&l.registry, item, p);
    }
    match prepared {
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

/// Resolve/override/validate one item and reserve + brief its agent
/// without starting it.
async fn prepare_item(
    l: &Launcher,
    item: &AgentItem,
    task: &str,
    scope: AgentScope,
    run_cwd: &Path,
) -> Result<PreparedRun, ToolOutput> {
    let cfg = build_item_config(l, item, scope, run_cwd)?;
    let prepared = prepare_routed_run(l, &cfg, task, run_cwd, item.description.as_deref(), item.name.as_deref(), item.isolation.as_deref(), item.role.as_deref(), Some(&item.plan))?;
    note_supersedes(&l.registry, item, &prepared);
    Ok(prepared)
}

/// v0.19: a redispatch that names the agent it redoes marks that agent's
/// outcome superseded (background, best-effort). The run is the new
/// agent's run directory name. An unknown id is only a note.
fn note_supersedes(reg: &AgentRegistry, item: &AgentItem, prepared: &PreparedRun) {
    let Some(old) = item.supersedes.as_deref() else { return };
    if old == prepared.id {
        crate::note!("nanopi: debug: supersedes: {old} cannot supersede itself");
        return;
    }
    if !reg.snapshot().iter().any(|e| e.id == old) {
        crate::note!("nanopi: debug: supersedes: unknown agent {old} in this run");
    }
    let Some(run) = prepared.dir.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) else {
        crate::note!("nanopi: debug: supersedes: no run directory for {}", prepared.id);
        return;
    };
    crate::stats::outcome::mark_superseded_in_background(run, old, &prepared.id);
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

/// `background: true` parallel: prepare every task, start each as a
/// tracked background agent, and return at once with one
/// entry per task. Each report reaches the conversation on its own as
/// that agent finishes; a batch supervisor holds the batch's Economy rounds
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
                let route_meta = prepared.route_meta.clone();
                let (tx, rx) = tokio::sync::oneshot::channel();
                spawn_tracked(&l.registry, prepared, Some(tx));
                waits.push(rx);
                let mut line = json!({"id": id, "name": name, "state": AgentState::Queued.as_str(), "archive_path": archive_path});
                if let Some(n) = route_note { line["route_note"] = json!(n); }
                if let Some(r) = route_meta { line["route"] = r; }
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

/// Economy: keep the round of every repo a batch works in open for the whole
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
/// Under Economy the check belongs to the repo's integration round instead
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
            "integration verify after {merged} merge(s): deferred (Economy) — runs once on the main tree when all Economy \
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
    // Economy: one round across all steps, not one per step.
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

/// Default `CARGO_TARGET_DIR` for a worker: one directory per run and
/// agent under the temp dir, so code-writing workers never wait on each
/// other's (or the user's) cargo build-directory lock. `None` when the
/// user set `CARGO_TARGET_DIR` explicitly (`inherited`): theirs wins.
/// The run is the agent directory's parent name (`agents/<run>/<id>`).
pub(crate) fn worker_cargo_target_dir(inherited: Option<&std::ffi::OsStr>, dir: &Path, id: &str) -> Option<PathBuf> {
    if inherited.is_some_and(|v| !v.is_empty()) {
        return None;
    }
    let clean = |s: &str| s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect::<String>();
    let run = dir.parent().and_then(Path::file_name).map(|s| clean(&s.to_string_lossy())).unwrap_or_else(|| "run".into());
    Some(std::env::temp_dir().join(format!("{}{}", worker_target_dir_prefix(&run), clean(id))))
}

/// Temp-dir name prefix shared by every per-worker cargo target dir of one
/// run (see [`worker_cargo_target_dir`]): `nanopi-target-<run>-`. The
/// archive prune deletes `<prefix>*` together with the run
/// (`crate::archive`), so the rule lives here in one place.
pub(crate) fn worker_target_dir_prefix(run: &str) -> String {
    format!("nanopi-target-{run}-")
}

/// Set the worker's [`worker_cargo_target_dir`] unless the user set one.
fn set_worker_cargo_target_dir(command: &mut Command, dir: &Path, id: &str) {
    if let Some(target) = worker_cargo_target_dir(std::env::var_os("CARGO_TARGET_DIR").as_deref(), dir, id) {
        command.env("CARGO_TARGET_DIR", target);
    }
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
    /// Economy: keeps the repo's integration round open until the worktree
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
            // Economy: a watched (unisolated) lease runs `git` when dropped.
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
/// A landed merge joins the Economy integration round `round`, if any.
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
    // Economy: a manual merge is integration activity too; after settling it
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
    let mut prepared = prepare_routed_run(&l, &cfg, &task, &wt.repo_root, Some(&format!("resolve {id} conflict")), None, None, Some("conflict resolver"), None)
        .map_err(|o| o.content)?;
    prepared.command.current_dir(&wt.path);
    if let Some(plan) = prepared.plan.as_mut() { plan.cwd = wt.path.clone(); }
    let fixer = prepared.id.clone();
    let fixer_task = fixer.clone();
    let reg2 = Arc::clone(reg);
    let (id2, policy) = (id.to_string(), l.spec.merge.clone());
    // Economy: the round stays open from the resolver's start to the re-merge.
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
    /// Scored routing explanation for the dispatch result's metadata
    /// (`route: {chosen, reason, candidates}`); `None` when not scored.
    route_meta: Option<Value>,
    timeout: Duration,
    /// ISO-01: the worktree the child runs in, when isolation was
    /// requested. `run_body` finishes it after the child exits.
    worktree: Option<crate::worktree::Worktree>,
    /// The MCP tools this run's agent may call through the parent. Granted
    /// in `run_body`, which both dispatch paths and `send_message`
    /// continuation reach, so there is one place that has to be right.
    mcp: McpAccess,
    continuation: bool,
    /// Economy: this worker's activity in its repo's integration round, from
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
        .or_else(|| spec.health_home.as_deref().and_then(|home| crate::account_gate::model_gate_in(home, account, model)))
        .or_else(|| reg.account_down(account).then(|| "account circuit open".into()))
        .or_else(|| spec.health_home.as_deref().and_then(|home| crate::provider::health::snapshot(home).block(account, model)))
        .or_else(|| (reg.remaining_tokens(&spec.budget, account, model) == Some(0)).then(|| "budget".into()))
        .or_else(|| spec.health_home.as_deref()
            .is_some_and(|home| crate::provider::balance::exhausted_for_routing(home, account))
            .then(|| "balance exhausted".into()))
}

/// `worker_block` without the provider-health cooldown: a hold that only
/// a wait (not a different route) resolves.
fn hard_block(reg: &AgentRegistry, spec: &ChildLaunchSpec, account: &str, model: &str) -> Option<String> {
    crate::config::disabled_model(&spec.disabled_models, account, model)
        .or_else(|| spec.health_home.as_deref().and_then(|home| crate::account_gate::disabled_in(home, account, model)))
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
        set_worker_cargo_target_dir(&mut command, dir, id);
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
            ("route_previous", Some(from.as_str())), ("route_attempt", Some(attempt.as_str()))] {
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

/// Release an Economy round lease off the async executor when dropping it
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
    let files = [
        "transcript.jsonl",
        "report.md",
        crate::agent::brief::CACHE_SAMPLE_FILE,
        crate::agent::brief::CACHE_LIVE_FILE,
    ];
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
    prepare_routed_run(l, agent, task, cwd, label, name, isolation, None, None)
}

/// Pick the first usable route from the preference order: the effective
/// roster in preference order, uniformly shuffled first under Auto.
/// Return the remaining roster for failover.
fn select_profile_worker(
    l: &Launcher, routing: &WorkerRouting, parent: &ResolvedEndpoint, needs: BriefNeeds,
    additional: Option<&crate::config::WorkersSection>,
    difficulty: Difficulty,
    steps: usize,
    diagnostics: &mut crate::agent::brief::RouteDiagnostics,
) -> Result<(ResolvedEndpoint, RouteRecord, Vec<WorkerModel>), ToolOutput> {
    let (mut candidates, latency) = routing.rank_with_latency(additional, difficulty);
    if candidates.is_empty() {
        // Nothing in the roster takes this task: say how fine to split.
        let best = routing.highest_difficulty(additional, |m| {
            needs.check(m).is_ok() && worker_block(&l.registry, &l.spec, &m.account, &m.model).is_none()
        });
        return Err(soft_error(crate::worker_routing::difficulty_error(difficulty, steps, best)));
    }
    // Scored order (best first); the next phase turns it into the route reason.
    let mut scored: Vec<crate::worker_routing::Scored> = Vec::new();
    if routing.preference == Some(crate::config::WorkPreference::Auto) && routing.auto_random {
        routing.shuffle(&mut candidates);
    } else {
        let outcomes = crate::worker_routing::load_outcomes(chrono::Utc::now().timestamp_millis());
        scored = routing.score(&candidates, difficulty, &latency, &outcomes, |m| {
            let cap = l.spec.account_limits.get(&m.account).copied().filter(|&n| n > 0).unwrap_or(4);
            (l.registry.running_on(&m.account, &m.model) as f64 / cap as f64).min(1.0)
        });
        let rank: BTreeMap<&str, usize> = scored.iter().enumerate().map(|(i, s)| (s.id.as_str(), i)).collect();
        candidates.sort_by_key(|m| rank.get(m.id.as_str()).copied().unwrap_or(usize::MAX));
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
                if let Some(stats) = latency.get(&m.id) {
                    diagnostics.completion_ms = stats.mean_complete_ms().map(|ms| ms.round() as u64);
                    diagnostics.completion_samples = diagnostics.completion_ms.map(|_| stats.complete_count());
                }
                // The scored paths explain the actual pick against the rest;
                // Auto's random strategy keeps its fixed text.
                let reason = if scored.is_empty() {
                    why.to_string()
                } else {
                    let pref = routing.preference.unwrap_or(crate::config::WorkPreference::Auto);
                    let reason = crate::worker_routing::route_reason(pref, &scored, &m.id);
                    if let Some(c) = scored.iter().find(|s| s.id == m.id) {
                        diagnostics.success = Some(c.mean);
                        diagnostics.samples = Some(c.n);
                        diagnostics.explore = Some(c.explored);
                    }
                    diagnostics.runner_up = scored.iter().find(|s| s.id != m.id).map(|s| s.id.clone());
                    diagnostics.route_meta = Some(json!({
                        "chosen": m.id, "reason": reason,
                        "candidates": crate::worker_routing::route_candidates_json(&scored, 4),
                    }));
                    reason
                };
                let route = RouteRecord { account: Some(m.account.clone()), model: Some(m.model.clone()),
                    source: Some(source.into()), reason: Some(reason) };
                let fallbacks = remaining.filter(|next| routing.may_fallback(m, next)).cloned().collect();
                return Ok((ep, route, fallbacks));
            }
            Err(e) => { unavailable.get_or_insert(e); }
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
    dispatch_plan: Option<&crate::agent::brief::DispatchPlan>,
) -> Result<PreparedRun, ToolOutput> {
    let reg = &*l.registry;
    let tools = agent.tools.clone().unwrap_or_default();
    let (difficulty, steps) = dispatch_difficulty(dispatch_plan);
    let mut plan = None;
    let mut route_note = None;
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
                && routing.gate(m).is_none()
                && !reg.account_down(&m.account)
                && health.as_ref().is_none_or(|h| h.block(&m.account, &m.model).is_none())
                && reg.remaining_tokens(&l.spec.budget, &m.account, &m.model) != Some(0)
        }).count());
        let pinned = routing.pinned(&agent.name, role, agent.model.as_deref());
        if routing.preference.is_some() && !pinned {
            let (ep, route, fallbacks) = select_profile_worker(l, routing, parent, needs, additional.as_ref(), difficulty, steps, &mut diagnostics)?;
            plan = Some(WorkerPlan { spec: l.spec.clone(), program: l.program.clone(), cwd: cwd.into(), tools: tools.clone(), needs, fallbacks,
                attempt: 1 });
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
                attempt: 1,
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
    // Economy: a queued or running worker keeps its repo's round open; an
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
    // The task's difficulty follows from its plan's step count; the brief
    // records it for the panel and the archive.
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
    if let Some(run_dir) = dir.parent() {
        if let Err(e) = archive::regenerate_index(run_dir) {
            crate::note!("nanopi: debug: regenerate_index({}): {e}", run_dir.display());
        }
    }

    let mcp = McpAccess::for_tools(&tools);
    // Record original privileges and isolation for same-process continuation.
    reg.record_agent_tools(&id, tools.clone());
    reg.record_original_worktree(&id, worktree.clone());
    if let Err(e) = persist_tools(&dir, &tools, endpoint.as_ref(), &l.program) {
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
    set_worker_cargo_target_dir(&mut command, &dir, &id);
    command.env(crate::agent::worker_events::DIR_ENV, &dir);

    Ok(PreparedRun {
        id,
        dir,
        command,
        endpoint,
        policy: l.spec.clone(),
        plan,
        route_note,
        route_meta: diagnostics.route_meta.take(),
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
        route_meta,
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
    let child = crate::agent::worker_timeline::Id::random();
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

    let mut plan = plan;
    let mut notes = route_note.into_iter().collect::<Vec<_>>();
    let (out, auto_continues) = attempt_loop(
        reg,
        &mut sg,
        &id,
        &dir,
        &timeline,
        dispatch,
        &mut endpoint,
        &mut plan,
        Some(command),
        &policy,
        &worktree,
        &mcp,
        timeout,
        continuation,
        &mut notes,
    )
    .await;

    let mut out = finalize_run(
        reg,
        &mut sg,
        &id,
        &dir,
        &timeline,
        dispatch,
        &endpoint,
        &plan,
        &policy,
        &worktree,
        auto_continues,
        &mut notes,
        out,
    )
    .await;
    if let (Some(r), Some(m)) = (route_meta, out.metadata.as_mut()) {
        m["route"] = r;
    }
    out
}

/// Run one dispatch's attempts: queue, spawn, collect, and either finish or
/// fall back to the next route. Returns the outcome plus the auto-continue
/// count the caller reports alongside it.
#[allow(clippy::too_many_arguments)]
async fn attempt_loop(
    reg: &AgentRegistry,
    sg: &mut StateGuard<'_>,
    id: &String,
    dir: &PathBuf,
    timeline: &crate::agent::worker_timeline::TimelineWriter,
    dispatch: crate::agent::worker_timeline::Id,
    endpoint: &mut Option<ResolvedEndpoint>,
    plan: &mut Option<WorkerPlan>,
    mut command: Option<Command>,
    policy: &ChildLaunchSpec,
    worktree: &Option<crate::worktree::Worktree>,
    mcp: &McpAccess,
    timeout: Duration,
    continuation: bool,
    notes: &mut Vec<String>,
) -> (ToolOutput, u32) {
    let child_cwd = worktree.as_ref().map(|w| w.path.as_path());
    let mut auto_continues = 0u32;
    let mut retried = false;
    let mut last_failure = None;
    let mut switched = false;
    // Set after an in-place wait: relaunch the same transcript, ignoring a
    // provider-health hold the wait already covered.
    let mut resuming = false;
    loop {
        // Design §1.2: every start gets a fresh random `proc` (an
        // auto-continue / retry "changes `proc`"), so attempt 2 never pairs
        // with attempt 1's `proc_exit`, span ids or clock shift.
        let child = crate::agent::worker_timeline::Id::random();
        sg.child = child;
        let account_limit = endpoint.as_ref().and_then(|ep| {
            policy.account_limits.get(&ep.account_id).map(|&n| (ep.account_id.as_str(), n))
        });
        let frontier_limit = endpoint.as_ref().filter(|ep| crate::models::is_frontier(&ep.model))
            .and(policy.budget.max_frontier_parallel);
        sg.clock.start(WorkerPhase::Queue);
        let permits = reg.acquire_worker(account_limit, frontier_limit).await;
        sg.clock.stop();
        if reg.is_closed() { return (failed_output("worker registry is shutting down", ""), auto_continues); }
        let mut remaining = None;
        if let Some(ep) = endpoint.as_ref() {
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
                            reg.record_route(&id, route, true);
                            notes.push(note.into());
                            *endpoint = Some(next);
                            switched = true;
                            continue;
                        }
                    }
                }
                notes.push(if continuation { format!("continuation not started: original route blocked ({block})") }
                    else { format!("worker not started: {block}; no eligible fallback") });
                return (last_failure.unwrap_or_else(|| failed_output(&format!("worker not started: {block}"), "")), auto_continues);
            }
        }
        if let (Some(plan), Some(ep)) = (plan.as_ref(), endpoint.as_ref()) {
            if continuation || switched || resuming || effective_token_budget(policy.limits.token_budget, remaining) != policy.limits.token_budget {
                command = Some(plan.command(ep, &dir, child_cwd.unwrap_or(&plan.cwd), &id, remaining));
            }
            if let Some(warning) = plan.context_warning(ep) {
                notes.push(format!("Warning: {warning}"));
            }
        }
        if continuation {
            if !mcp.available() {
                return (failed_output("continuation not started: original MCP grants are unavailable", ""), auto_continues);
            }
            if let Some(wt) = &worktree {
                match crate::worktree::reopen(wt) {
                    Ok(reopened) => sg.worktree = Some(reopened),
                    Err(_) => return (failed_output("continuation not started: original worktree no longer available", ""), auto_continues),
                }
            }
        }
        // A continuation reuses the directory, but its usage belongs only to
        // this process. Never carry a prior sample into an unreported attempt.
        for file in [crate::agent::brief::CACHE_SAMPLE_FILE, crate::agent::brief::CACHE_LIVE_FILE] {
            if let Err(e) = std::fs::remove_file(dir.join(file)) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    crate::note!("nanopi: cannot clear prior worker cache sample: {e}");
                }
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
        if let Some(ep) = endpoint.as_ref() {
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
                    return (out, auto_continues);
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
                if reg.is_closed() { return (failed_output("worker registry is shutting down", ""), auto_continues); }
                resuming = true;
                continue;
            }
        }
        if retried || kind == ErrorKind::Other { return (out, auto_continues); }
        let (Some(plan), Some(ep)) = (plan.as_mut(), endpoint.as_ref()) else { return (out , auto_continues)};
        let kind = serde_json::to_value(kind).unwrap();
        let note = format!("fallback: provider {} on {}", kind.as_str().unwrap_or("other"),
            crate::worker_routing::model_label(&ep.account_id, &ep.model));
        let Some((next, route)) = plan.fallback(reg, &note) else { return (out , auto_continues)};
        if let Some(wt) = worktree.clone() {
            let unchanged = tokio::task::spawn_blocking(move || crate::worktree::unchanged(&wt)).await.unwrap_or(false);
            if !unchanged {
                notes.push("fallback skipped: worktree changed or could not be verified clean".into());
                return (out, auto_continues);
            }
        }
        if let Err(reason) = replay_check(&dir, ep) {
            notes.push(format!("fallback skipped: {reason}"));
            return (out, auto_continues);
        }
        if let Err(e) = archive_first_attempt(&dir, &route, ep) {
            notes.push(format!("fallback skipped: unable to preserve first attempt ({})", e.kind()));
            return (out, auto_continues);
        }
        reg.record_route(&id, route, true);
        // The first process is gone. Stop must not target a reused pid while queued.
        reg.clear_pid(&id);
        reg.set_state(&id, AgentState::Queued);
        notes.push(note);
        last_failure = Some(out);
        *endpoint = Some(next);
        retried = true;
        switched = true;
    }
}

/// After the attempts are over: publish the lifecycle timings, record the
/// terminal state, finish the worktree, fold the report and any route notes
/// into the output, and close the dispatch.
#[allow(clippy::too_many_arguments)]
async fn finalize_run(
    reg: &AgentRegistry,
    sg: &mut StateGuard<'_>,
    id: &String,
    dir: &PathBuf,
    timeline: &crate::agent::worker_timeline::TimelineWriter,
    dispatch: crate::agent::worker_timeline::Id,
    endpoint: &Option<ResolvedEndpoint>,
    plan: &Option<WorkerPlan>,
    policy: &ChildLaunchSpec,
    worktree: &Option<crate::worktree::Worktree>,
    auto_continues: u32,
    notes: &mut Vec<String>,
    mut out: ToolOutput,
) -> ToolOutput {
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
    // Economy: the worker has settled; this may close its repo's round.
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
    let mut metadata = json!({"agent_id": id, "agent_dir": archive_path});
    if let Some(r) = &prepared.route_meta { metadata["route"] = r.clone(); }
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
        metadata: Some(metadata),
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

fn persist_tools(dir: &Path, tools: &[String], endpoint: Option<&ResolvedEndpoint>, program: &ChildProgram) -> std::io::Result<()> {
    write_private(&dir.join(TOOLS_RECORD), &json!({
        "tools": tools,
        "account": endpoint.map(|ep| &ep.account_id),
        "model": endpoint.map(|ep| &ep.model),
        // The exact executable (plus leading args) this dispatch ran.
        // A continuation re-invokes exactly this, never `current_exe()`:
        // an embedding or test harness supplies its own program, and
        // there `current_exe()` is not `nanopi` at all.
        "program": program.program.to_string_lossy(),
        "leading_args": program.leading_args,
    }).to_string())
}

/// The child program recorded by the original dispatch, when the record
/// carries a complete one. `None` for records written before the program
/// was recorded (or a damaged one): the caller falls back to the
/// launcher's own program, i.e. the pre-existing behaviour.
fn recorded_program(record: &Value) -> Option<ChildProgram> {
    let program = record.get("program")?.as_str()?;
    if program.is_empty() {
        return None;
    }
    let leading_args = record
        .get("leading_args")?
        .as_array()?
        .iter()
        .map(|a| a.as_str().map(str::to_string))
        .collect::<Option<Vec<String>>>()?;
    Some(ChildProgram { program: program.into(), leading_args })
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
    // The parent-written dispatch record (tools.json), read once: the
    // privileges check below and the program the original dispatch ran
    // both come from it. Missing or malformed is not fatal here — the
    // `live_tools` path only needs it for the program.
    let record: Option<Value> = std::fs::read(dir.join(TOOLS_RECORD)).ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    // A continuation re-invokes exactly the program the first attempt
    // ran. `l.program` is only a fallback for records written before the
    // program was recorded: defaulting to `current_exe()` would run
    // whatever binary happens to be executing — a test harness or an
    // embedding, where that is not `nanopi` at all.
    let program = record.as_ref().and_then(recorded_program).unwrap_or_else(|| l.program.clone());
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
            let record = record.as_ref().ok_or_else(|| error("original tool privileges cannot be confirmed"))?;
            let tools = recover_tools(record, get("tools")?.unwrap_or_default())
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
        spec: l.spec.clone(), program, cwd: original.to_path_buf(),
        tools, needs: BriefNeeds::new("", ""), fallbacks: Vec::new(), attempt: 1,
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
        policy: l.spec.clone(), plan: Some(plan), route_note: None, route_meta: None,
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
mod tests;
