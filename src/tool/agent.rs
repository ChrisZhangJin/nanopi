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

use crate::account::ResolvedEndpoint;
use crate::agent::agents::{
    discover_agents, AgentConfig, AgentScope, AgentSource, GENERAL_PURPOSE_NAME,
};
use crate::agent::brief::{
    duration_ms, render_brief_with_meta, render_report, BriefMeta, BriefSpec, LifecycleTimings,
    ReportMeta, POSTBATCH_TIMING, WORKER_TIMINGS, WORKTREE_TIMINGS,
};
use crate::agent::context::ToolSpec;
use crate::agent::difficulty::{active_rubric, Difficulty, TaskRating};
use crate::agent_registry::{self, AgentRegistry, AgentState, ChildGuard};
use crate::archive;
use crate::mode::print::JsonEnvelope;
use crate::provider::ErrorKind;
use crate::tool::{ExecutionMode, Tool, ToolContext, ToolError, ToolOutput};
use crate::worker_routing::{RouteRecord, WorkerModel, WorkerRouting};

mod child_env;
mod continue_;
mod dispatch;
mod parse;
mod process;
mod rotate;
mod routing;
mod run;
mod transfer;
mod worktree;

use self::{
    child_env::*, continue_::*, dispatch::*, parse::*, process::*, routing::*, run::*, transfer::*,
    worktree::*,
};

pub use self::child_env::{build_child_args, build_child_env, child_env_removals};
pub(crate) use self::child_env::{cap_report, configure_child_env, worker_target_dir_prefix};
pub(crate) use self::continue_::{prepare_continue, spawn_continue_background};
pub(crate) use self::parse::CONTROL_TOOLS;
pub use self::process::ChildProgram;
pub(crate) use self::rotate::RotationPool;
#[cfg(test)]
pub(crate) use self::routing::retry_in_secs_for_test;
pub(crate) use self::routing::{block_replay, replay_read_only, PreparedRun};
pub use self::run::run_single;
pub(crate) use self::transfer::Switch;
pub(crate) use self::transfer::{
    transfer_agent, transfer_records, undo_switch, PendingTransfer, TransferReason, TransferStage,
    MAX_TRANSFERS,
};
pub(crate) const BACKGROUND_NOTE_TRANSFER: &str =
    "Its report arrives when it finishes. Do not wait or poll.";
pub(crate) use self::run::{cancelled_call_note, run_body, spawn_background};
pub(crate) use self::worktree::{check_mergeable, merge_agent_now, resolve_agent_conflict};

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
    /// Session work personality at dispatch time (todo-0.19.1 #7).
    /// Read ONCE in `prepare_routed_run` and written into that agent's
    /// brief (strategy paragraph + front matter), so the dispatch is
    /// pinned: a later `/personality` switch affects only agents
    /// dispatched afterwards. `None` = unset — briefs stay byte-
    /// identical to before.
    pub personality: Option<crate::personality::Personality>,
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
            verify: self
                .stage_command(self.premerge_command.as_deref())
                .map(str::to_owned),
            verify_timeout: self.verify_timeout,
        }
    }

    fn stage_command<'a>(&'a self, stage: Option<&'a str>) -> Option<&'a str> {
        stage
            .or(self.verify.as_deref())
            .filter(|cmd| !cmd.trim().is_empty())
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
pub(crate) fn effective_token_budget(
    configured: Option<u64>,
    remaining: Option<u64>,
) -> Option<u64> {
    match (configured, remaining) {
        (Some(c), Some(r)) => Some(c.min(r)),
        (c, r) => c.or(r),
    }
}

impl Default for ChildLimits {
    fn default() -> Self {
        let c = crate::config::AgentConfig::default();
        Self {
            trust: None,
            max_turns: c.max_turns,
            token_budget: c.token_budget,
            timeout: Duration::from_secs(c.timeout_secs),
        }
    }
}

impl ChildLaunchSpec {
    pub fn configure(
        &mut self,
        home: &Path,
        store: crate::account::AccountStore,
        cfg: &crate::config::Config,
        parent: ResolvedEndpoint,
    ) {
        self.profile = Some(crate::profile::current());
        self.health_home = Some(home.into());
        self.disabled_models = cfg.disabled_models.clone();
        self.account_key_envs = store
            .accounts()
            .values()
            .filter_map(|a| a.key_env.clone())
            .collect();
        self.account_limits = store
            .accounts()
            .iter()
            .filter_map(|(id, a)| Some((id.clone(), a.max_concurrency?)))
            .collect();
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
        let command = self
            .merge
            .stage_command(self.merge.postbatch_command.as_deref())?;
        Some(super::fast_rounds::Check {
            command: command.to_owned(),
            timeout: self
                .merge
                .verify_timeout
                .unwrap_or(crate::worktree::DEFAULT_VERIFY_TIMEOUT),
        })
    }

    /// Hold an Economy round open on `repo` while some activity may merge there.
    fn fast_round(
        &self,
        repo: &Path,
        outbox: Option<&Arc<AgentRegistry>>,
    ) -> Option<super::fast_rounds::Lease> {
        self.fast_round_check()
            .map(|check| super::fast_rounds::Lease::begin(repo, check, outbox.cloned()))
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
    if let Some(spec) = LAUNCH_SPEC
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
    {
        f(spec);
    }
}

#[cfg(test)]
thread_local! {
    /// Stands in for the installed launch spec on this test's thread.
    pub(crate) static TEST_LAUNCH_SPEC: std::cell::RefCell<Option<ChildLaunchSpec>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) fn installed_launch_spec() -> Option<ChildLaunchSpec> {
    #[cfg(test)]
    if let Some(spec) = TEST_LAUNCH_SPEC.with_borrow(Clone::clone) {
        return Some(spec);
    }
    LAUNCH_SPEC
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn worker_routing() -> Option<Arc<WorkerRouting>> {
    LAUNCH_SPEC
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()?
        .routing
        .clone()
}

pub(crate) fn worker_usage() -> Option<agent_registry::WorkerUsage> {
    let budget = installed_launch_spec()
        .map(|s| s.budget)
        .unwrap_or_default();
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
                    .get_or_init(|| AgentRegistry::new(&crate::config::AgentConfig::default()))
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
    /// The dispatch contract: exactly one goal and 1–12 steps (the
    /// optional step `goal` defaults to 1), carried into the brief's
    /// `## Goals`/`## Steps` and
    /// `plan.json`. It rates the task's difficulty.
    plan: crate::agent::brief::DispatchPlan,
}

#[cfg(test)]
impl AgentItem {
    /// The plan's effective difficulty.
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
        (false, false, false) => Err(["task", "tasks", "chain"]
            .into_iter()
            .find_map(|key| {
                let at = misplaced_in(args, "", key)?;
                let beside = if key == "task" {
                    ", next to `goals` and `plan`"
                } else {
                    ""
                };
                Some(format!(
                    "`{key}` is inside `{at}`; move it to the top level{beside}"
                ))
            })
            .unwrap_or_else(|| "provide exactly one of `task`, `tasks`, or `chain`".into())),
        _ => Err("provide exactly one of `task`, `tasks`, or `chain` (got more than one)".into()),
    }
}

/// Substitute the `{previous}` placeholder with the prior step's output
/// (empty for the first chain step); `{{previous}}` becomes the literal
/// `{previous}`. One left-to-right pass over the task: the inserted output
/// is never scanned. Pure so it can be unit-tested directly.
fn substitute_previous(task: &str, previous: &str) -> String {
    const PLACEHOLDER: &str = "{previous}";
    const ESCAPED: &str = "{{previous}}";
    let mut out = String::with_capacity(task.len());
    let mut rest = task;
    while let Some(at) = rest.find('{') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(after) = rest.strip_prefix(ESCAPED) {
            out.push_str(PLACEHOLDER);
            rest = after;
        } else if let Some(after) = rest.strip_prefix(PLACEHOLDER) {
            out.push_str(previous);
            rest = after;
        } else {
            out.push('{');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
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

/// Fields a `tasks`/`chain` item takes from the top-level schema.
const BATCH_FIELDS: [&str; 13] = [
    "agent",
    "role",
    "tools",
    "model",
    "goals",
    "intent",
    "side_effects",
    "max_actions",
    "report",
    "plan",
    "description",
    "name",
    "supersedes",
];

/// One `tasks`/`chain` item: [`BATCH_FIELDS`] and `differing` copied from the
/// top-level properties without their descriptions (so the structure cannot
/// drift), then `differing`'s own short text and the `extra` fields.
fn batch_item(top: &Value, differing: &[(&str, Option<&str>)], extra: Value) -> Value {
    let shared = BATCH_FIELDS.iter().map(|key| (*key, None));
    let mut props = serde_json::Map::new();
    for (key, text) in shared.chain(differing.iter().copied()) {
        let mut field = top[key].clone();
        strip_descriptions(&mut field);
        if let Some(text) = text {
            field["description"] = text.into();
        }
        props.insert(key.into(), field);
    }
    if let Value::Object(extra) = extra {
        props.extend(extra);
    }
    json!({"type": "object", "properties": props, "required": ["task", "goals", "plan"]})
}

/// `plan.assessment`: one required boolean per yes/no question of the
/// rubric, the number of files changed, and the reason. The points stay out of it.
fn assessment_schema() -> Value {
    use crate::agent::difficulty::{FILES_CHANGED, REASON_CHARS};
    let mut props = serde_json::Map::new();
    let mut required = Vec::new();
    for q in &active_rubric().questions {
        props.insert(
            q.id.clone(),
            json!({"type": "boolean", "description": q.text}),
        );
        required.push(q.id.clone());
    }
    props.insert(
        FILES_CHANGED.into(),
        json!({"type": "integer", "minimum": 0, "description": "expected number of files changed"}),
    );
    required.push(FILES_CHANGED.into());
    props.insert(
        "reason".into(),
        json!({"type": "string", "maxLength": REASON_CHARS, "description": "what the answers rest on; if hard, why not split further."}),
    );
    required.push("reason".into());
    json!({
        "type": "object",
        "description": "answer from what scouting found; unsure means true. Never adjust answers to reach a model.",
        "properties": props,
        "required": required
    })
}

/// Remove the `description` annotations; a property *named* `description`
/// holds an object and stays.
fn strip_descriptions(schema: &mut Value) {
    match schema {
        Value::Object(map) => {
            map.retain(|key, value| key != "description" || !value.is_string());
            map.values_mut().for_each(strip_descriptions);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_descriptions),
        _ => {}
    }
}

#[async_trait]
impl Tool for AgentTool {
    // An agent spawns a whole `nanopi` process; like `bash`, what it
    // touches is opaque, so serialize the batch it appears in.
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn spec(&self) -> ToolSpec {
        // Each field is explained once, on the top-level (single mode) schema;
        // `batch_item` derives the `tasks`/`chain` copies from it.
        let routing = self
            .spec
            .as_ref()
            .map_or_else(worker_routing, |s| s.routing.clone());
        // Single-endpoint mode only (no profile worker routing): the field is
        // removed below whenever a profile routes workers, and an explicit
        // `model` is then refused, so the LLM never chooses worker models.
        let model = json!({"type":"string", "description":"optional: model id; must be served by the active provider; defaults to yours."});
        let intent = json!({"type": "string", "enum": ["quick_test", "find_examples", "investigate", "implement"], "description": "optional: what the user asked for. `quick_test`: only the test itself, the safety limits and the necessary output. Never affects routing."});
        let side_effects = json!({"type": "array", "items": {"type": "string", "enum": ["none", "real_send", "purchase", "deploy"]}, "description": "optional: the largest external impact the task may have; default none. Only what the user explicitly asked for."});
        let max_actions = json!({"type": "integer", "minimum": 0, "description": "optional: most external actions (real sends, paid calls) allowed."});
        let report = json!({"type": "string", "enum": ["minimal", "evidence", "full"], "description": "optional: report detail. minimal: result, exit code and one key piece of evidence."});
        let goals_schema = json!({
            "type": "array",
            "description": "required: the agent's exactly one goal, with how its result is accepted.",
            "items": {
                "type": "object",
                "properties": {
                    "goal": {"type": "string", "maxLength": 300, "description": "what this agent must achieve, one line."},
                    "acceptance": {"type": "string", "maxLength": 500, "description": "the checkable result that shows the goal is met."},
                    "tag": {"type": "string", "maxLength": 40, "description": "most specific task type, e.g. `browser`, `bugfix`, `research`; fallback `coding`; new ok. Steers routing toward models the user tagged for it."}
                },
                "required": ["goal", "acceptance"]
            },
            "minItems": 1,
            "maxItems": 1
        });
        let plan_schema = json!({
            "type": "object",
            "description": "required: the agent's steps (1-12). Fold investigation and code reading into the step they serve. Difficulty is computed from `assessment` and the step count; a task above every worker model's ceiling is refused. Too hard, or more than 12 steps: split into smaller tasks (chain or parallel).",
            "properties": {
                "steps": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "do": {"type": "string", "maxLength": 200, "description": "action and exact target (file, symbol or command)."},
                            "how": {"type": "string", "maxLength": 600, "description": "method, limits, what not to touch."},
                            "verify": {"type": "string", "maxLength": 300, "description": "the check and its expected result."},
                            "goal": {"type": "integer", "minimum": 1, "maximum": 1, "description": "optional; defaults to 1, the only goal."}
                        },
                        "required": ["do", "how", "verify"]
                    },
                    "minItems": 1,
                    "maxItems": 12
                },
                "difficulty": {
                    "type": "string",
                    "enum": ["easy", "medium", "hard"],
                    "description": "optional: raise the computed level, e.g. after a capability failure; never lower."
                },
                "assessment": assessment_schema(),
                "estimated_calls": {
                    "type": "object",
                    "properties": {
                        "min": {"type": "integer", "minimum": 1, "description": "fewest you realistically expect."},
                        "max": {"type": "integer", "minimum": 1, "description": "most before the plan needs revisiting."}
                    },
                    "description": "optional estimate of model calls, never a quota; at least one of min/max; omit when unknown."
                }
            },
            "required": ["steps", "assessment"]
        });
        let mut spec = ToolSpec {
            name: "agent".into(),
            description: concat!(
                "Delegate independent or exploratory work, or reads that would flood ",
                "your own context (recon, planning, review, large file scans), to an ",
                "agent in an isolated context window (a separate nanopi process). Give ",
                "it a complete, self-contained task: it sees none of your conversation. ",
                "It returns a capped report, not its transcript. Prefer one agent ",
                "working through a sequence of dependent steps (chain mode) over ",
                "several short, separate dispatches.\n\n",
                "Put repeated verification (builds, tests, lint, diff --check, packaging) ",
                "only in the last step; earlier steps only read, edit and check cheaply. Keep a ",
                "small task's brief short: give the facts already confirmed, merge ",
                "independent reads, one edit then one check. State the report shape in the ",
                "brief: steps are the ledger, the report is the conclusion — exactly four ",
                "sections (per-goal verdict: met or unmet with evidence, including the ",
                "final verification's real exit code; files changed; deviations from the ",
                "brief; open issues), never repeating details a step summary already ",
                "records, at most 40 lines, no checklist. Small exemption: a 1-2 step task ",
                "that ran without deviations may end its last `step_done` summary with a ",
                "lone line `final`; that counts as the final report. Any deviation or ",
                "an interruption still requires the full report. Size ",
                "each step to finish within 30 minutes; on a `step_overdue` warning stop ",
                "the agent, review its work, split the rest into smaller steps and ",
                "redispatch. On `no_edits`, message it to edit now; again: stop it.\n\n",
                "Provide EXACTLY ONE of three modes:\n",
                "- single: top-level `task`, `goals`, `plan` — one agent, returns its ",
                "final answer.\n",
                "- parallel: `tasks` — runs concurrently (max 8 tasks, 4 at a time); ",
                "returns a section per task.\n",
                "- chain: `chain` — runs sequentially; the literal `{previous}` in each ",
                "task is replaced by the prior step's output (empty for the first); stops ",
                "at the first failed step.\n",
                "Fields of `tasks`/`chain` items mean the same as the top-level ones."
            )
            .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agent": {
                        "type": "string",
                        "description": "optional: a predefined agent, a markdown file in ~/.nanopi/agents (user) or .nanopi/agents (project); default: the built-in general-purpose agent."
                    },
                    "task": {
                        "type": "string",
                        "description": "single mode: the task to delegate, beside `goals` and `plan`."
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
                        "description": "optional: name shown to the user in place of the id: pick a suitable one from this session's agent names; never reuse one."
                    },
                    "goals": goals_schema,
                    "intent": intent,
                    "side_effects": side_effects,
                    "max_actions": max_actions,
                    "report": report,
                    "plan": plan_schema,
                    "isolation": {
                        "type": "string",
                        "enum": ["worktree"],
                        "description": "optional: run in its own git worktree/branch; not dispatched if unavailable. On finish an unchanged worktree is removed, a changed one merged or, on conflict, kept for manual follow-up."
                    },
                    "supersedes": {
                        "type": "string",
                        "description": "id of an earlier agent in this run that this dispatch redoes (its outcome counts against its model)"
                    },
                    "agent_scope": {
                        "type": "string",
                        "enum": ["user", "project", "both"],
                        "description": "Which agent directories to search. Default \"user\"; \"project\"/\"both\" require a trusted project."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "single mode: optional working directory for the agent process. Defaults to the current directory."
                    },
                    "background": {
                        "type": "boolean",
                        "description": "any mode: if true, return ids and archive paths immediately and run in the background; reports are injected into your context as agents finish. Default true in the interactive TUI, false otherwise (waits for the result). Never poll or sleep waiting."
                    }
                }
            }),
        };
        let top = &mut spec.parameters["properties"];
        let tasks = batch_item(
            top,
            &[
                ("task", None),
                ("cwd", Some("working directory; default: the current one.")),
                (
                    "isolation",
                    Some("own git worktree/branch, merged through a serialized queue."),
                ),
            ],
            json!({"scope": {"type": "array", "items": {"type": "string"}, "description": "optional: path globs this task will write (e.g. [\"src/net/**\"]). Advisory: overlaps across the batch produce a warning."}}),
        );
        let chain = batch_item(
            top,
            &[
                (
                    "task",
                    Some("may use `{previous}`; write `{{previous}}` for the literal text."),
                ),
                ("cwd", Some("working directory; default: the current one.")),
            ],
            json!({}),
        );
        top["tasks"] = json!({"type": "array", "items": tasks});
        top["chain"] = json!({"type": "array", "items": chain});
        if routing.is_some() {
            // Profile routing chooses worker models in code; the orchestrator
            // has no model field to fill in.
            let p = &mut spec.parameters["properties"];
            p.as_object_mut().unwrap().remove("model");
            for list in ["tasks", "chain"] {
                p[list]["items"]["properties"]
                    .as_object_mut()
                    .unwrap()
                    .remove("model");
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
            Some(_) => {
                return Err(ToolError::InvalidArgs(
                    "`background` must be a boolean".into(),
                ))
            }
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

#[cfg(test)]
pub(crate) mod tests;
