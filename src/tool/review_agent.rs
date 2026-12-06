//! `review_agent`: the orchestrator's rating of a finished worker
//! (`crate::feedback`). Main-process-only like the other control tools
//! (`agent_ctl`): never in `standard()`, stripped from any child's
//! `--tools` via `agent::CONTROL_TOOLS`.
//!
//! The orchestrator checks the agent's result item by item against what
//! its brief asked for, then calls this once per finished agent. The
//! rating is the orchestrator's assessment of the worker's
//! problem-solving, stored with rater `orchestrator`; the user corrects it
//! with `/feedback revise`. A second review of the same agent revises the
//! stored row (history kept) instead of adding one.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::agent::context::ToolSpec;
use crate::agent_registry::{self, AgentRegistry, AgentState};
use crate::feedback::{self, AgentFacts, ChecklistItem, Difficulty, ItemStatus, Recorded, Review, Store, Verdict};
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

pub const NAME: &str = "review_agent";

fn in_band_error(msg: impl Into<String>) -> ToolOutput {
    ToolOutput { content: msg.into(), is_error: true, metadata: None, images: Vec::new() }
}

fn ok_text(msg: impl Into<String>) -> ToolOutput {
    ToolOutput { content: msg.into(), is_error: false, metadata: None, images: Vec::new() }
}

#[derive(Default)]
pub struct ReviewAgentTool {
    registry: Option<Arc<AgentRegistry>>,
    fallback: OnceLock<Arc<AgentRegistry>>,
}

impl ReviewAgentTool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Test/embedding constructor bound to an explicit registry.
    pub fn with_registry(reg: Arc<AgentRegistry>) -> Self {
        Self { registry: Some(reg), ..Self::default() }
    }

    fn registry(&self) -> Arc<AgentRegistry> {
        self.registry.clone().or_else(agent_registry::global).unwrap_or_else(|| {
            self.fallback
                .get_or_init(|| AgentRegistry::new(&crate::config::AgentConfig::default()))
                .clone()
        })
    }
}

/// Most briefs say `model: (inherit)`; the route the registry recorded
/// (updated on failover) is what actually ran, so it wins when it names a
/// model. A missing account is filled from it too.
fn fill_route(facts: &mut AgentFacts, route: &crate::worker_routing::RouteRecord) {
    let known = |v: &Option<String>| v.as_deref().map(str::trim).filter(|s| !s.is_empty() && *s != "(inherit)").map(str::to_string);
    if let Some(model) = known(&route.model) {
        facts.model = Some(model);
        facts.account = known(&route.account).or_else(|| facts.account.take());
    } else if facts.account.is_none() {
        facts.account = known(&route.account);
    }
    if facts.route_source.is_none() {
        facts.route_source = known(&route.source);
    }
    if facts.route_reason.is_none() {
        facts.route_reason = known(&route.reason);
    }
}

/// Parse the arguments. Malformed shapes are in-band errors (the model
/// retries); only a missing `agent_id` is a hard `InvalidArgs`.
fn parse_review(args: &Value) -> Result<Review, String> {
    let items = match args.get("checklist") {
        Some(Value::Array(a)) => a,
        Some(_) => return Err("`checklist` must be an array of {requirement, status, evidence}".into()),
        None => return Err("`checklist` is required: list each requirement of the dispatched task with its status and evidence".into()),
    };
    let mut checklist = Vec::with_capacity(items.len());
    for (i, it) in items.iter().enumerate() {
        let field = |k: &str| it.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let status_raw = field("status");
        let status = ItemStatus::parse(&status_raw).ok_or_else(|| {
            format!("checklist item {}: `status` must be met | partial | unmet | unverified (got `{status_raw}`)", i + 1)
        })?;
        checklist.push(ChecklistItem { requirement: field("requirement"), status, evidence: field("evidence") });
    }
    let verdict_raw = args.get("verdict").and_then(Value::as_str).unwrap_or("");
    let verdict = Verdict::ALL
        .into_iter()
        .find(|v| v.as_str() == verdict_raw.trim())
        .ok_or_else(|| format!("`verdict` must be solved | solved_with_regressions | not_solved | unsure (got `{verdict_raw}`)"))?;
    let rationale = args.get("rationale").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let difficulty_actual = match args.get("difficulty_actual").and_then(Value::as_str) {
        None | Some("") => None,
        Some(d) => Some(Difficulty::parse(d).ok_or_else(|| format!("`difficulty_actual` must be easy | medium | hard (got `{d}`)"))?),
    };
    Ok(Review { checklist, verdict, rationale, difficulty_actual })
}

#[async_trait]
impl Tool for ReviewAgentTool {
    fn spec(&self) -> ToolSpec {
        let status = json!({"type": "string", "enum": ["met", "partial", "unmet", "unverified"]});
        ToolSpec {
            name: NAME.into(),
            description: "Record your review of a finished agent, once you have verified its work (read the report, \
                inspected the changes, ran quick checks). Check the result item by item against what the task you \
                dispatched (its brief) asked for. This is your assessment of the agent's problem-solving, separate \
                from what the user thinks. Reviewing the same agent again replaces the earlier review (history is kept)."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agent_id": {"type": "string", "description": "id of the finished agent (e.g. \"a1\")."},
                    "checklist": {
                        "type": "array",
                        "minItems": 1,
                        "description": "one item per requirement of the dispatched task.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "requirement": {"type": "string", "description": "what the brief asked for."},
                                "status": status,
                                "evidence": {"type": "string", "description": "what you read, inspected or ran to judge it."}
                            },
                            "required": ["requirement", "status", "evidence"]
                        }
                    },
                    "verdict": {
                        "type": "string",
                        "enum": ["solved", "solved_with_regressions", "not_solved", "unsure"],
                        "description": "`solved` requires no unmet item and an agent that finished its run."
                    },
                    "rationale": {"type": "string", "description": "one to three sentences explaining the verdict."},
                    "difficulty_actual": {
                        "type": "string",
                        "enum": ["easy", "medium", "hard"],
                        "description": "optional: how hard the task turned out to be."
                    }
                },
                "required": ["agent_id", "checklist", "verdict", "rationale"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let id = args
            .get("agent_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArgs("`agent_id` is required".into()))?
            .to_string();
        let review = match parse_review(&args) {
            Ok(r) => r,
            Err(e) => return Ok(in_band_error(e)),
        };
        let reg = self.registry();
        // Same lookup as `send_message`: this process's registry, else an
        // agent of this run left by an earlier process.
        let entry = match reg.snapshot().into_iter().find(|e| e.id == id) {
            Some(e) => e,
            None => match reg.adopt_from_disk(&crate::paths::project_agents_dir(&ctx.cwd), &id) {
                Ok(e) => e,
                Err(_) => return Ok(in_band_error(format!("no such agent: {id}"))),
            },
        };
        if !entry.state.is_terminal() {
            return Ok(in_band_error(format!(
                "agent {id} is still {}: review it after it finishes and you have checked its report",
                entry.state.as_str()
            )));
        }
        let Some(mut facts) = AgentFacts::from_dir(&entry.dir) else {
            return Ok(in_band_error(format!("agent {id} has no brief in {}", entry.dir.display())));
        };
        // The registry's state wins over a stale report (e.g. stopped mid-run).
        if entry.state != AgentState::Completed || facts.end_state.is_none() {
            facts.end_state = Some(entry.state.as_str().to_string());
        }
        fill_route(&mut facts, &entry.route);
        let mut store = match Store::open_default() {
            Ok(s) => s,
            Err(e) => return Ok(in_band_error(e)),
        };
        let (what, row) = match feedback::record_review(&mut store, &facts, &review, None) {
            Ok(Recorded::Inserted(r)) => ("recorded", r),
            Ok(Recorded::Revised(r)) => ("revised", r),
            Err(e) => return Ok(in_band_error(e)),
        };
        let (met, total) = feedback::checklist_counts(row.checklist.as_deref()).unwrap_or((0, 0));
        // The model is what the rating is about; the agent id is only how
        // this run refers to the worker.
        let who = row.model_label().map(|m| format!(" ({m})")).unwrap_or_default();
        Ok(ok_text(format!(
            "review {what} for agent {id}{who}: {} ({met}/{total} items met), rating #{}",
            row.verdict, row.id
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::brief::{render_brief_with_meta, render_report, BriefMeta, BriefSpec, ReportMeta};
    use crate::config::AgentConfig as AgentLimits;

    struct Rig {
        _home: crate::TempNanopiHome,
        root: tempfile::TempDir,
        reg: Arc<AgentRegistry>,
        tool: ReviewAgentTool,
    }

    fn rig() -> Rig {
        let home = crate::TempNanopiHome::new();
        let reg = AgentRegistry::new(&AgentLimits::default());
        let tool = ReviewAgentTool::with_registry(reg.clone());
        Rig { _home: home, root: tempfile::tempdir().unwrap(), reg, tool }
    }

    /// A tracked agent whose dir holds a brief and, unless running, a report.
    fn agent(rig: &Rig, state: AgentState) -> String {
        agent_on(rig, state, None, None)
    }

    /// Like `agent`, with the brief's `model:` / `account:` front matter set.
    fn agent_on(rig: &Rig, state: AgentState, model: Option<&str>, account: Option<&str>) -> String {
        let (id, dir) = rig.reg.reserve(rig.root.path()).unwrap();
        let brief = render_brief_with_meta(
            &BriefSpec { task: "add a --json flag".into(), role: None, tools: vec![], model: model.map(Into::into) },
            &BriefMeta {
                route: crate::worker_routing::RouteRecord { account: account.map(Into::into), ..Default::default() },
                id: id.clone(),
                state: state.as_str().into(),
                started: "2026-12-05T16:00:00+08:00".into(),
                parent: "run1".into(),
                label: Some("json flag".into()),
                worktree: None,
                branch: None,
                name: None,
            },
        );
        std::fs::write(dir.join("brief.md"), brief).unwrap();
        if state.is_terminal() {
            let report = render_report(
                &ReportMeta {
                    id: id.clone(),
                    state: state.as_str().into(),
                    ended: "2026-12-05T16:05:00+08:00".into(),
                    turns: Some(3),
                    tokens: Some(1200),
                    limit: None,
                    worktree: None,
                    branch: None,
                },
                "did it",
                &[],
                &[],
                &[],
            );
            std::fs::write(dir.join("report.md"), report).unwrap();
        }
        rig.reg.set_state(&id, state);
        id
    }

    fn args(id: &str, verdict: &str, statuses: &[&str]) -> Value {
        let items: Vec<Value> = statuses
            .iter()
            .enumerate()
            .map(|(i, s)| json!({"requirement": format!("req {i}"), "status": s, "evidence": "read the diff"}))
            .collect();
        json!({"agent_id": id, "checklist": items, "verdict": verdict, "rationale": "checked it"})
    }

    async fn run(rig: &Rig, a: Value) -> ToolOutput {
        rig.tool.execute(a, &ToolContext { cwd: rig.root.path().to_path_buf() }).await.unwrap()
    }

    #[tokio::test]
    async fn records_then_revises() {
        let rig = rig();
        let id = agent(&rig, AgentState::Completed);
        let out = run(&rig, args(&id, "not_solved", &["met", "unmet"])).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("recorded") && out.content.contains("1/2 items met"), "{}", out.content);
        let out = run(&rig, args(&id, "solved", &["met", "met"])).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("revised") && out.content.contains("2/2"), "{}", out.content);
        let store = Store::open_default().unwrap();
        let rows = store.all().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].rater.as_str(), rows[0].verdict.as_str()), ("orchestrator", "solved"));
        assert_eq!(store.revisions(rows[0].id).unwrap().len(), 1);
        let dir = rig.reg.snapshot().into_iter().find(|e| e.id == id).unwrap().dir;
        assert!(dir.join("rating.json").exists());
        // An inherited model is not a model name.
        assert!(!out.content.contains("inherit"));
    }

    #[tokio::test]
    async fn confirmation_names_the_model() {
        let rig = rig();
        let id = agent_on(&rig, AgentState::Completed, Some("anthropic/claude-haiku-5-5"), Some("office"));
        let out = run(&rig, args(&id, "solved", &["met"; 8][..7].iter().chain(&["unmet"]).copied().collect::<Vec<_>>())).await;
        assert!(out.is_error, "unmet item blocks solved: {}", out.content);
        let mut st = vec!["met"; 7];
        st.push("partial");
        let out = run(&rig, args(&id, "solved_with_regressions", &st)).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            out.content,
            format!("review recorded for agent {id} (claude-haiku-5-5): solved_with_regressions (7/8 items met), rating #1"),
        );
        let row = &Store::open_default().unwrap().all().unwrap()[0];
        assert_eq!(row.model.as_deref(), Some("claude-haiku-5-5"), "stored without the provider prefix");
        assert_eq!(row.account.as_deref(), Some("office"));
        // Re-review keeps naming the model.
        let out = run(&rig, args(&id, "solved", &["met"; 8])).await;
        assert!(out.content.contains("review revised") && out.content.contains("(claude-haiku-5-5): solved (8/8"), "{}", out.content);
    }

    #[tokio::test]
    async fn live_route_names_the_model_of_an_inheriting_agent() {
        let rig = rig();
        let id = agent(&rig, AgentState::Completed);
        rig.reg.record_route(
            &id,
            crate::worker_routing::RouteRecord { account: Some("office".into()), model: Some("claude-haiku-5-5".into()), ..Default::default() },
            false,
        );
        let out = run(&rig, args(&id, "solved", &["met"])).await;
        assert!(out.content.contains(&format!("agent {id} (claude-haiku-5-5):")), "{}", out.content);
        let row = &Store::open_default().unwrap().all().unwrap()[0];
        assert_eq!((row.account.as_deref(), row.model.as_deref()), (Some("office"), Some("claude-haiku-5-5")));
    }

    #[tokio::test]
    async fn unknown_model_is_left_out_of_the_confirmation() {
        let rig = rig();
        let id = agent(&rig, AgentState::Completed);
        let out = run(&rig, args(&id, "solved", &["met"])).await;
        assert!(out.content.starts_with(&format!("review recorded for agent {id}: solved")), "{}", out.content);
    }

    #[tokio::test]
    async fn rejects_unknown_running_and_invalid() {
        let rig = rig();
        let out = run(&rig, args("a99", "solved", &["met"])).await;
        assert!(out.is_error && out.content.contains("no such agent"), "{}", out.content);
        let out = run(&rig, args("../etc", "solved", &["met"])).await;
        assert!(out.is_error && out.content.contains("no such agent"), "{}", out.content);

        let running = agent(&rig, AgentState::Running);
        let out = run(&rig, args(&running, "solved", &["met"])).await;
        assert!(out.is_error && out.content.contains("still running"), "{}", out.content);

        let done = agent(&rig, AgentState::Completed);
        let out = run(&rig, args(&done, "solved", &[])).await;
        assert!(out.is_error && out.content.contains("`checklist` is empty"), "{}", out.content);
        let out = run(&rig, args(&done, "solved", &["met", "unmet"])).await;
        assert!(out.is_error && out.content.contains("unmet item"), "{}", out.content);
        let out = run(&rig, args(&done, "great", &["met"])).await;
        assert!(out.is_error && out.content.contains("`verdict` must be"), "{}", out.content);
        let out = run(&rig, args(&done, "solved", &["done"])).await;
        assert!(out.is_error && out.content.contains("`status` must be"), "{}", out.content);
        let mut a = args(&done, "solved", &["met"]);
        a["checklist"][0]["evidence"] = json!("");
        let out = run(&rig, a).await;
        assert!(out.is_error && out.content.contains("no `evidence`"), "{}", out.content);
        let mut a = args(&done, "solved", &["met"]);
        a.as_object_mut().unwrap().remove("checklist");
        assert!(run(&rig, a).await.is_error);
        assert!(rig.tool.execute(json!({}), &ToolContext { cwd: rig.root.path().into() }).await.is_err());
        assert!(Store::open_default().unwrap().all().unwrap().is_empty(), "nothing stored on rejection");
    }

    #[tokio::test]
    async fn unfinished_agents_cannot_be_solved() {
        let rig = rig();
        for state in [AgentState::Failed, AgentState::Interrupted, AgentState::LimitReached, AgentState::Stopped] {
            let id = agent(&rig, state);
            let out = run(&rig, args(&id, "solved", &["met"])).await;
            assert!(out.is_error && out.content.contains("cannot be rated `solved`"), "{state:?}: {}", out.content);
            let out = run(&rig, args(&id, "not_solved", &["unmet"])).await;
            assert!(!out.is_error, "{state:?}: {}", out.content);
        }
    }
}
