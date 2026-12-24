//! Main-process-only agent control tools (CTL-02/03/04/06):
//! `list_agents`, `stop_agent`, `send_message`, `pause_agent`, `resume_agent`,
//! `agent_transfer`.
//!
//! These never ship to a child (T-04-06): they are registered only on
//! the top-level registry (`ToolRegistry::standard_with_control`), not
//! inside `ToolRegistry::standard()`, and `build_child_args` strips
//! their names defensively from any `--tools` list regardless.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::agent::brief::{self, front_matter_get};
use crate::agent::context::ToolSpec;
use crate::agent_registry::{self, AgentRegistry};
use crate::tool::agent::{self, AgentTool};
use crate::tool::args::{opt_str, required_str};
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

fn registry_for(
    explicit: &Option<Arc<AgentRegistry>>,
    fallback: &OnceLock<Arc<AgentRegistry>>,
) -> Arc<AgentRegistry> {
    explicit
        .clone()
        .or_else(agent_registry::global)
        .unwrap_or_else(|| {
            fallback
                .get_or_init(|| AgentRegistry::new(&crate::config::AgentConfig::default()))
                .clone()
        })
}

fn in_band_error(msg: impl Into<String>) -> ToolOutput {
    ToolOutput {
        content: msg.into(),
        is_error: true,
        metadata: None,
        images: Vec::new(),
    }
}

fn ok_json(v: Value) -> ToolOutput {
    ToolOutput {
        content: v.to_string(),
        is_error: false,
        metadata: None,
        images: Vec::new(),
    }
}

/// `list_agents` (CTL-04): id/description/state/elapsed/turns/tokens/
/// report path for every agent tracked in this run. Live fields come
/// from the registry snapshot; description/turns/tokens/worktree/branch
/// are read from each agent dir's `brief.md`/`report.md` front matter
/// at call time, not cached.
#[derive(Default)]
pub struct ListAgentsTool {
    registry: Option<Arc<AgentRegistry>>,
    fallback: OnceLock<Arc<AgentRegistry>>,
}

impl ListAgentsTool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Test/embedding constructor bound to an explicit registry.
    pub fn with_registry(reg: Arc<AgentRegistry>) -> Self {
        Self {
            registry: Some(reg),
            fallback: OnceLock::new(),
        }
    }
}

fn describe_entry(
    dir: &Path,
    id: &str,
    state: &str,
    elapsed_secs: u64,
    route: &crate::worker_routing::RouteRecord,
) -> Value {
    let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap_or_default();
    let description = front_matter_get(&brief, "label")
        .filter(|s| !s.trim().is_empty() && s != "(none)")
        .unwrap_or_else(|| "(none)".to_string());

    let report = std::fs::read_to_string(dir.join("report.md")).ok();
    let (turns, tokens, worktree, branch) = match &report {
        Some(r) => (
            front_matter_get(r, "turns"),
            front_matter_get(r, "tokens"),
            front_matter_get(r, "worktree"),
            front_matter_get(r, "branch"),
        ),
        None => (None, None, None, None),
    };

    let mut entry = json!({
        "id": id,
        "description": description,
        "name": front_matter_get(&brief, "name"),
        "state": state,
        "elapsed_secs": elapsed_secs,
        "turns": turns,
        "tokens": tokens,
        "report_path": dir.join("report.md").to_string_lossy(),
    });
    for (key, value) in [
        ("account", &route.account),
        ("model", &route.model),
        ("route_source", &route.source),
        ("route_reason", &route.reason),
    ] {
        if let Some(value) = value.as_ref() {
            entry[key] = json!(value);
        }
    }
    let timings = crate::agent::brief::LifecycleTimings::load(dir);
    if !timings.is_empty() {
        entry["timings"] = json!(timings);
    }
    if let Some(w) = worktree {
        entry["worktree"] = json!(w);
    }
    if let Some(b) = branch {
        entry["branch"] = json!(b);
    }
    let transfers = agent::transfer_records(dir);
    if !transfers.is_empty() {
        entry["transfers"] = json!(transfers
            .iter()
            .map(|t| format!("{} at {}", t.summary(), t.at))
            .collect::<Vec<_>>());
    }
    entry
}

#[async_trait]
impl Tool for ListAgentsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_agents".into(),
            description: "List every agent tracked in this run: id, description, state, \
                elapsed time, turns, tokens and its report path."
                .into(),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let reg = registry_for(&self.registry, &self.fallback);
        let snap = reg.snapshot();
        let chain_views = reg.chain_views();
        if snap.is_empty() && chain_views.is_empty() {
            return Ok(ok_json(json!({
                "agents": [],
                "message": "no agents in this run",
            })));
        }
        let mut agents: Vec<Value> = snap
            .iter()
            .map(|e| {
                let mut v = describe_entry(
                    &e.dir,
                    &e.id,
                    if e.state == agent_registry::AgentState::Running && e.pid.is_some() {
                        pause_state(&e.dir).unwrap_or("running")
                    } else {
                        e.state.as_str()
                    },
                    e.started.elapsed().as_secs(),
                    &e.route,
                );
                if let Some((chain, step, total)) = reg.chain_step_of(&e.id) {
                    v["chain"] = json!(chain);
                    v["chain_step"] = json!(format!("chain step {step}/{total}"));
                }
                v
            })
            .collect();
        // Background chain steps that have no agent yet (or never will).
        agents.extend(
            chain_views
                .iter()
                .filter(|s| s.agent_id.is_none())
                .map(|s| {
                    json!({
                        "id": null,
                        "chain": s.chain_id,
                        "chain_step": format!("chain step {}/{}", s.step, s.total),
                        "description": s.label,
                        "state": s.state,
                    })
                }),
        );
        Ok(ok_json(json!({ "agents": agents })))
    }
}

/// `stop_agent` (CTL-03): `{id}` or `{id: "all"}`. Waits for the
/// stopped background task(s) so the partial report exists before
/// returning.
#[derive(Default)]
pub struct StopAgentTool {
    registry: Option<Arc<AgentRegistry>>,
    fallback: OnceLock<Arc<AgentRegistry>>,
}

impl StopAgentTool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Test/embedding constructor bound to an explicit registry.
    pub fn with_registry(reg: Arc<AgentRegistry>) -> Self {
        Self {
            registry: Some(reg),
            fallback: OnceLock::new(),
        }
    }
}

#[async_trait]
impl Tool for StopAgentTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "stop_agent".into(),
            description: "Stop a running agent by id, ending it `stopped` with a partial \
                report. Stopping a chain step (or the chain id, e.g. \"c1\") stops the whole \
                chain: later steps never start. Pass id \"all\" to stop every live agent."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "agent id (e.g. \"a1\"), chain id (e.g. \"c1\"), or \"all\"."}
                },
                "required": ["id"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let id = required_str(&args, "id")?.to_string();
        let reg = registry_for(&self.registry, &self.fallback);

        if id.eq_ignore_ascii_case("all") {
            reg.mark_stop_source("all", "orchestrator");
            let stopped = reg.stop_all();
            reg.wait_stopped(&stopped).await;
            return Ok(ok_json(json!({ "stopped": stopped })));
        }

        reg.mark_stop_source(&id, "orchestrator");
        match reg.stop(&id) {
            Ok(()) => {
                reg.wait_stopped(std::slice::from_ref(&id)).await;
                Ok(ok_json(json!({ "id": id, "state": "stopped" })))
            }
            Err(e) => Ok(in_band_error(e)),
        }
    }
}

/// `send_message` (CTL-02/CTL-06): amend a running agent's brief, or
/// continue a finished one under the same id. An id absent from this
/// process's in-memory registry is adopted from
/// `agents_root/<run_id>/<id>/brief.md` (+ `report.md`) before giving up
/// (CTL-06/D-05: "also works for agents from an earlier nanopi process
/// in the same run") — see `AgentRegistry::adopt_from_disk`.
#[derive(Default)]
pub struct SendMessageTool {
    registry: Option<Arc<AgentRegistry>>,
    fallback: OnceLock<Arc<AgentRegistry>>,
}

impl SendMessageTool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Test/embedding constructor bound to an explicit registry.
    pub fn with_registry(reg: Arc<AgentRegistry>) -> Self {
        Self {
            registry: Some(reg),
            fallback: OnceLock::new(),
        }
    }
}

#[async_trait]
impl Tool for SendMessageTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "send_message".into(),
            description: "Send a message to an agent. If it is still running, the message is \
                appended to its brief and picked up at its next turn boundary. If it already \
                finished, it is continued under the same id with the message as its next task."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "agent id (e.g. \"a1\")."},
                    "message": {"type": "string", "description": "the message/instruction to deliver."}
                },
                "required": ["id", "message"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let id = required_str(&args, "id")?.to_string();
        let message = required_str(&args, "message")?.to_string();

        let reg = registry_for(&self.registry, &self.fallback);
        Ok(deliver_message(&reg, &id, &message, &ctx.cwd))
    }
}

/// Deliver `message` to agent `id`: appended to its brief while it runs,
/// or, once it has ended (done, failed, stopped at a limit), it is
/// continued under the same id with its transcript and the message as
/// its next task. Shared by the `send_message` tool and `/agents
/// continue`. Every outcome is in-band.
pub fn deliver_message(
    reg: &Arc<AgentRegistry>,
    id: &str,
    message: &str,
    cwd: &std::path::Path,
) -> ToolOutput {
    let id = id.to_string();
    let entry = match reg.snapshot().into_iter().find(|e| e.id == id) {
        Some(e) => e,
        None => {
            // CTL-06: not in this process's in-memory snapshot — it
            // may have been dispatched by an earlier nanopi process
            // in the same run (joined via NANOPI_RUN_ID). Adopt it
            // from disk before giving up; any rejection (missing,
            // malformed, non-terminal, interrupted, other-run) is
            // surfaced in-band unchanged.
            match reg.adopt_from_disk(&crate::paths::project_agents_dir(cwd), &id) {
                Ok(e) => e,
                Err(e) => return in_band_error(e),
            }
        }
    };

    let brief_path = entry.dir.join("brief.md");
    let existing = std::fs::read_to_string(&brief_path).unwrap_or_default();
    let next_n = brief::parse_amendments(&existing).len() as u32 + 1;

    if !entry.state.is_terminal() {
        if let Err(e) = brief::append_amendment(&brief_path, next_n, &message) {
            return in_band_error(format!("cannot amend brief: {e}"));
        }
        return ok_json(json!({ "id": id, "delivered": "amended" }));
    }

    // Terminal: continue under the same id (CTL-06/D-05). Same-run
    // only — a dir from a different run id is refused.
    if entry
        .dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        != Some(reg.run_id())
    {
        return in_band_error("cannot continue agents from other runs".to_string());
    }

    let mut l = AgentTool::new().launcher();
    l.registry = reg.clone();
    let prepared = match agent::prepare_continue(&l, &id, &entry.dir, cwd) {
        Ok(prepared) => prepared,
        Err(e) => return in_band_error(e),
    };
    if let Err(e) = brief::append_amendment(&brief_path, next_n, &message) {
        return in_band_error(format!("cannot amend brief: {e}"));
    }
    if let Err(e) = reg.reactivate(&id) {
        return in_band_error(e);
    }

    agent::spawn_continue_background(&reg, prepared);
    ok_json(json!({ "id": id, "delivered": "continuing" }))
}

/// How long `agent_transfer` waits to report the handover.
const HANDOVER_REPORT_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// `agent_transfer`: move an agent to another model with its context.
#[derive(Default)]
pub struct TransferAgentTool {
    registry: Option<Arc<AgentRegistry>>,
    fallback: OnceLock<Arc<AgentRegistry>>,
}

impl TransferAgentTool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Test/embedding constructor bound to an explicit registry.
    pub fn with_registry(reg: Arc<AgentRegistry>) -> Self {
        Self {
            registry: Some(reg),
            fallback: OnceLock::new(),
        }
    }
}

#[async_trait]
impl Tool for TransferAgentTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "agent_transfer".into(),
            description: format!(
                "Move a running or ended agent to another model in the worker pool, keeping its \
                 id, transcript, steps, tools and worktree. Use it when the model is not capable \
                 enough, its account is out of credit, or its network is too slow. The new model \
                 re-reads the whole context without the old cache. At most {} transfers per \
                 agent.",
                agent::MAX_TRANSFERS
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "agent id (e.g. \"a1\")."},
                    "reason": {"type": "string", "enum": agent::TransferReason::NAMES,
                        "description": "why it is moved; billing also leaves the account, and only capability counts against the old model."},
                    "model": {"type": "string", "description": "target model from the worker pool; omit to pick the best scored one."},
                    "message": {"type": "string", "description": "extra instruction for the new model."}
                },
                "required": ["id", "reason"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let id = required_str(&args, "id")?;
        let Some(reason) = agent::TransferReason::parse(required_str(&args, "reason")?) else {
            return Ok(in_band_error(format!(
                "reason must be one of: {}",
                agent::TransferReason::NAMES.join(", ")
            )));
        };
        let reg = registry_for(&self.registry, &self.fallback);
        let model = opt_str(&args, "model").filter(|m| !m.trim().is_empty());
        let started = match agent::transfer_agent(
            &reg,
            id,
            reason,
            model,
            opt_str(&args, "message"),
            &ctx.cwd,
        ) {
            Ok(started) => started,
            Err(e) => return Ok(in_band_error(e)),
        };
        let state = match started.done {
            None => "continuing",
            Some(done) => match tokio::time::timeout(HANDOVER_REPORT_WAIT, done).await {
                Ok(Ok(Ok(()))) => "transferred",
                Ok(Ok(Err(e))) => return Ok(in_band_error(format!("agent {id}: {e}"))),
                Ok(Err(_)) => {
                    return Ok(in_band_error(format!(
                        "agent {id} ended or was stopped before the handover"
                    )))
                }
                Err(_) => "pending",
            },
        };
        Ok(ok_json(json!({
            "id": id,
            "state": state,
            "from": started.from,
            "to": started.to,
            "note": agent::BACKGROUND_NOTE_TRANSFER,
        })))
    }
}

/// Serialize pause/resume transitions within the supervisor. The worker
/// acknowledges only at a checkpoint, independently of this lock.
static PAUSE_CONTROL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn pause_state(dir: &Path) -> std::io::Result<&'static str> {
    let request = dir.join("pause.request").try_exists()?;
    let ack = dir.join("pause.ack").try_exists()?;
    Ok(match (request, ack) {
        (true, true) => "paused",
        (true, false) => "pausing",
        (false, true) => "resuming",
        (false, false) => "running",
    })
}

pub(crate) fn clear_pause_control(reg: &AgentRegistry, id: &str, dir: &Path) {
    let _guard = PAUSE_CONTROL.lock().unwrap_or_else(|e| e.into_inner());
    reg.clear_pid(id);
    remove_pause_markers(dir);
}

/// Request a pause without reporting on it (a model transfer's first step).
pub(crate) fn request_pause(dir: &Path) {
    let _guard = PAUSE_CONTROL.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(e) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join("pause.request"))
    {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            crate::note!("nanopi: cannot request worker pause: {e}");
        }
    }
}

pub(crate) fn clear_pause_markers(dir: &Path) {
    let _guard = PAUSE_CONTROL.lock().unwrap_or_else(|e| e.into_inner());
    remove_pause_markers(dir);
}

/// Release a worker that keeps running; it removes its own ack.
#[cfg(unix)]
pub(crate) fn clear_pause_request(dir: &Path) {
    let _guard = PAUSE_CONTROL.lock().unwrap_or_else(|e| e.into_inner());
    remove_markers(dir, &["pause.request"]);
}

fn remove_pause_markers(dir: &Path) {
    remove_markers(dir, &["pause.request", "pause.ack"]);
}

fn remove_markers(dir: &Path, files: &[&str]) {
    for file in files {
        if let Err(e) = std::fs::remove_file(dir.join(file)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                crate::note!("nanopi: cannot clear worker pause marker: {e}");
            }
        }
    }
}

fn change_pause(reg: &AgentRegistry, id: &str, resume: bool, message: Option<&str>) -> ToolOutput {
    let _guard = PAUSE_CONTROL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = reg.snapshot().into_iter().find(|e| e.id == id) else {
        return in_band_error(format!("unknown agent {id}"));
    };
    if entry.state != agent_registry::AgentState::Running || entry.pid.is_none() {
        return in_band_error(format!("agent {id} has no active worker process"));
    }
    let request = entry.dir.join("pause.request");
    let result = (|| -> std::io::Result<&str> {
        let state = pause_state(&entry.dir)?;
        if resume {
            if state != "paused" {
                return Ok(state);
            }
            let brief_path = entry.dir.join("brief.md");
            let existing = std::fs::read_to_string(&brief_path)?;
            if let Some(msg) = message.filter(|m| !m.trim().is_empty()) {
                brief::append_amendment(
                    &brief_path,
                    brief::parse_amendments(&existing).len() as u32 + 1,
                    msg,
                )?;
            }
            std::fs::remove_file(&request)?;
            Ok("resuming")
        } else {
            if state == "running" {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(request)?;
                return pause_state(&entry.dir);
            }
            Ok(state)
        }
    })();
    match result {
        Ok(state) if resume && state != "resuming" => in_band_error(format!(
            "agent {id} is {state}; resume requires confirmed pause"
        )),
        Ok(state) if !resume && state == "resuming" => in_band_error(format!(
            "agent {id} is resuming; try again after context reload"
        )),
        Ok(state) => ok_json(json!({"id":id, "state":state})),
        Err(e) => in_band_error(format!("cannot update pause state for agent {id}: {e}")),
    }
}

macro_rules! pause_tool {
    ($ty:ident, $name:literal, $resume:literal, $desc:literal) => {
        #[derive(Default)]
        pub struct $ty {
            registry: Option<Arc<AgentRegistry>>,
            fallback: OnceLock<Arc<AgentRegistry>>,
        }

        impl $ty {
            pub fn new() -> Self { Self::default() }
            pub fn with_registry(reg: Arc<AgentRegistry>) -> Self {
                Self { registry: Some(reg), fallback: OnceLock::new() }
            }
        }

        #[async_trait]
        impl Tool for $ty {
            fn spec(&self) -> ToolSpec {
                let mut properties = json!({"id":{"type":"string", "description":"Worker agent ID."}});
                if $resume {
                    properties["message"] = json!({"type":"string", "description":"Optional amendment saved before releasing the pause."});
                }
                ToolSpec { name: $name.into(), description: $desc.into(),
                    parameters: json!({"type":"object", "properties":properties, "required":["id"]}) }
            }
            async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
                let id = required_str(&args, "id")?;
                let reg = registry_for(&self.registry, &self.fallback);
                Ok(change_pause(&reg, id, $resume, opt_str(&args, "message")))
            }
        }
    };
}

pause_tool!(PauseAgentTool, "pause_agent", false,
    "Request a live worker to pause at a safe boundary. Returns pausing until acknowledged, then paused. Use list_agents to inspect status; do not busy-wait.");
pause_tool!(ResumeAgentTool, "resume_agent", true,
    "Resume a confirmed paused worker. Optionally append a message first. The worker rereads its complete current brief before the next model request.");

#[cfg(test)]
mod tests;
