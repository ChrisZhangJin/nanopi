use super::*;

/// Output of [`prepare_run`]: the synchronous half of a dispatch
/// (reserve the slot, write `brief.md`, regenerate the index, build the
/// child command) with nothing async yet started. `run_body` consumes
/// it; `spawn_background` moves it into a `tokio::spawn`'d task.
pub(crate) struct PreparedRun {
    pub(super) id: String,
    pub(super) dir: PathBuf,
    pub(super) command: Command,
    pub(super) endpoint: Option<ResolvedEndpoint>,
    pub(super) policy: ChildLaunchSpec,
    pub(super) plan: Option<WorkerPlan>,
    pub(super) route_note: Option<String>,
    /// Scored routing explanation for the dispatch result's metadata
    /// (`route: {chosen, reason, candidates}`); `None` when not scored.
    pub(super) route_meta: Option<Value>,
    pub(super) timeout: Duration,
    /// ISO-01: the worktree the child runs in, when isolation was
    /// requested. `run_body` finishes it after the child exits.
    pub(super) worktree: Option<crate::worktree::Worktree>,
    /// The MCP tools this run's agent may call through the parent. Granted
    /// in `run_body`, which both dispatch paths and `send_message`
    /// continuation reach, so there is one place that has to be right.
    pub(super) mcp: McpAccess,
    pub(super) continuation: bool,
    /// Economy: this worker's activity in its repo's integration round, from
    /// reservation until its worktree is finished.
    pub(super) round: Option<crate::tool::fast_rounds::Lease>,
}

/// The MCP tools an agent was dispatched with, and the channel that will
/// enforce them.
///
/// The channel is looked up when the run is *prepared* and carried along,
/// rather than looked up in `run_body`, so a test can hand a run its own
/// server instead of installing the process-wide one (which would race
/// every other test that asserts there is none).
pub(super) struct McpAccess {
    /// Registered names (`mcp__server__tool`), lowercase. Only the grant
    /// reads them, and there is no grant without Unix sockets.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(super) tools: Vec<String>,
    #[cfg(unix)]
    pub(super) server: Option<Arc<crate::mcp::ipc::IpcServer>>,
}

impl McpAccess {
    /// What `tools` (an agent's whole `tools` list) asks of the channel:
    /// just its `mcp__…` names. The list was validated against the
    /// channel by `validate_tools` when the model supplied it inline;
    /// an agent *file's* own list is not validated, and a name the channel
    /// does not serve is harmless — it is granted, and can never be
    /// listed or called.
    pub(super) fn for_tools(tools: &[String]) -> Self {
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

    pub(super) fn available(&self) -> bool {
        if self.tools.is_empty() {
            return true;
        }
        #[cfg(unix)]
        if let Some(server) = &self.server {
            let names = server.tool_names();
            return server.socket_path().exists()
                && self.tools.iter().all(|tool| names.contains(tool));
        }
        false
    }
}

/// An agent's grant on the parent's channel, held for as long as its
/// process can run. Dropping it revokes — on normal exit, and when the
/// dispatch future is dropped (a stop, Ctrl-C), so a finished or killed
/// agent's id can never be used again.
pub(super) struct McpGrant {
    #[cfg(unix)]
    pub(super) held: Option<(Arc<crate::mcp::ipc::IpcServer>, String)>,
}

impl McpGrant {
    /// Grant *before* the child is spawned: the child connects as soon as
    /// it starts, and an id with no grant is refused at the handshake.
    /// Nothing is granted to an agent with no MCP tools, so the channel
    /// refuses it outright rather than serving it an empty list.
    #[cfg_attr(not(unix), allow(unused_variables))]
    pub(super) fn acquire(access: &McpAccess, id: &str) -> Self {
        #[cfg(unix)]
        {
            if let (false, Some(server)) = (access.tools.is_empty(), &access.server) {
                server.grant(id, access.tools.iter().cloned());
                return Self {
                    held: Some((Arc::clone(server), id.to_string())),
                };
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
    pub(super) fn bind(&self, pid: u32) {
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
    pub(super) fn archive_path(&self) -> String {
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
pub(super) fn names_in_use(reg: &AgentRegistry, except: &str) -> Vec<String> {
    reg.snapshot()
        .into_iter()
        .filter(|e| e.id != except)
        .filter_map(|e| {
            let brief = std::fs::read_to_string(e.dir.join("brief.md")).ok()?;
            crate::agent::brief::front_matter_get(&brief, "name")
        })
        .collect()
}

pub(super) fn resolve_worker_model(
    spec: &ChildLaunchSpec,
    agent: &AgentConfig,
    cwd: &Path,
    role: Option<&str>,
    difficulty: Difficulty,
    steps: usize,
) -> Result<(Option<ResolvedEndpoint>, RouteRecord), ToolOutput> {
    if let (Some(routing), Some(parent)) = (&spec.routing, &spec.parent) {
        let restriction = crate::config::project_worker_pool(cwd).map_err(soft_error)?;
        let (ep, route) = routing
            .resolve(
                parent,
                difficulty,
                &agent.name,
                role,
                agent.model.as_deref(),
                restriction.as_ref(),
                |k| std::env::var(k).ok(),
            )
            .map_err(soft_error)?;
        return Ok((Some(ep), route));
    }
    // No worker routing: the worker runs on the parent's model (or the
    // inline/agent-file model), judged by the same frontier rule.
    if let Some(model) = agent
        .model
        .as_deref()
        .or(spec.parent.as_ref().map(|p| p.model.as_str()))
    {
        // Same ceiling rule as the roster: the `/account` setting (no
        // profile roster here, so no `[workers.max_difficulty]` cap).
        let account = spec.parent.as_ref().map_or("", |p| p.account_id.as_str());
        let max = spec
            .health_home
            .as_deref()
            .map_or(crate::worker_routing::DEFAULT_MAX_DIFFICULTY, |home| {
                crate::worker_routing::account_ceiling_in(home, account, model)
            });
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
        source: Some(
            if agent.model.is_some() {
                "agent_file"
            } else {
                "default"
            }
            .into(),
        ),
        reason: Some(
            if agent.model.is_some() {
                "Agent file pins this model"
            } else {
                "Inherited parent endpoint"
            }
            .into(),
        ),
    };
    Ok((endpoint, route))
}

pub(super) fn redact(text: &str, ep: &ResolvedEndpoint) -> String {
    crate::provider::redact_diagnostic(text, &ep.api_key, &ep.base_url)
}

#[derive(Clone)]
pub(super) struct WorkerPlan {
    pub(super) spec: ChildLaunchSpec,
    pub(super) program: ChildProgram,
    pub(super) cwd: PathBuf,
    pub(super) tools: Vec<String>,
    pub(super) needs: BriefNeeds,
    pub(super) fallbacks: Vec<WorkerModel>,
    /// 1-based attempt number of the current route.
    pub(super) attempt: u32,
}

/// Briefs larger than this are excluded from models whose context window
/// is unknown (design §5; threshold still open, §13).
pub(super) const UNKNOWN_CONTEXT_MAX_TOKENS: u64 = 32_000;

#[derive(Clone, Copy)]
pub(super) struct BriefNeeds {
    pub(super) vision: bool,
    pub(super) estimated_tokens: u64,
}

impl BriefNeeds {
    pub(super) fn new(task: &str, role: &str) -> Self {
        // Briefs are text-only today. Recognize inline Markdown images and
        // image data URIs; plain paths in prose don't imply an attachment.
        Self {
            vision: task.contains("](") && task.contains("![") || task.contains("data:image/"),
            estimated_tokens: (task.len().saturating_add(role.len()) as u64).div_ceil(4),
        }
    }

    /// Pool baseline and hard gates (design §4–§5) for an automatically
    /// routed candidate: tools and (for image tasks) vision must be known
    /// `true`, and the brief must fit the context window. The error is the
    /// short exclusion reason shown in the route reason.
    pub(super) fn check(self, m: &WorkerModel) -> Result<(), String> {
        self.check_pinned(m).and_then(|unknown| match unknown {
            Some(cap) => Err(format!("{} {cap} support unknown", m.id)),
            None => self.context_gate(m),
        })
    }

    /// The user-pinned variant: a capability known `false` is still an
    /// error, an unknown one is used anyway and returned so the route
    /// reason can say so. Context stays a warning here.
    pub(super) fn check_pinned(self, m: &WorkerModel) -> Result<Option<&'static str>, String> {
        let mut unknown = None;
        for (needed, value, cap) in [
            (true, m.tags.tools, "tools"),
            (self.vision, m.tags.vision, "vision"),
        ] {
            match value {
                _ if !needed => {}
                Some(false) => {
                    return Err(format!(
                        "Worker model {} does not support required {cap}",
                        m.id
                    ))
                }
                None => unknown = unknown.or(Some(cap)),
                Some(true) => {}
            }
        }
        Ok(unknown)
    }

    /// Input plus reserved output must fit 60% of the window; with the
    /// window unknown, briefs over [`UNKNOWN_CONTEXT_MAX_TOKENS`] are out.
    pub(super) fn context_gate(self, m: &WorkerModel) -> Result<(), String> {
        self.context_warning(m)
            .map_or(Ok(()), |_| Err(format!("{}: context too small", m.id)))
    }

    pub(super) fn context_warning(self, m: &WorkerModel) -> Option<String> {
        let Some(ctx) = m.context else {
            return (self.estimated_tokens > UNKNOWN_CONTEXT_MAX_TOKENS).then(|| {
                format!(
                    "estimated brief context ({} tokens) exceeds {UNKNOWN_CONTEXT_MAX_TOKENS} and {}'s context window is unknown",
                    self.estimated_tokens, m.id
                )
            });
        };
        (self.estimated_tokens.saturating_mul(5) > u64::from(ctx) * 3).then(|| {
            format!(
                "estimated brief context ({} tokens) exceeds 60% of {}'s context window ({ctx})",
                self.estimated_tokens, m.id
            )
        })
    }
}

pub(super) fn worker_block(
    reg: &AgentRegistry,
    spec: &ChildLaunchSpec,
    account: &str,
    model: &str,
) -> Option<String> {
    crate::config::disabled_model(&spec.disabled_models, account, model)
        .or_else(|| {
            spec.health_home
                .as_deref()
                .and_then(|home| crate::account_gate::model_gate_in(home, account, model))
        })
        .or_else(|| {
            reg.account_down(account)
                .then(|| "account circuit open".into())
        })
        .or_else(|| {
            spec.health_home
                .as_deref()
                .and_then(|home| crate::provider::health::snapshot(home).block(account, model))
        })
        .or_else(|| {
            (reg.remaining_tokens(&spec.budget, account, model) == Some(0)).then(|| "budget".into())
        })
        .or_else(|| {
            spec.health_home
                .as_deref()
                .is_some_and(|home| crate::provider::balance::exhausted_for_routing(home, account))
                .then(|| "balance exhausted".into())
        })
}

/// `worker_block` without the provider-health cooldown: a hold that only
/// a wait (not a different route) resolves.
pub(super) fn hard_block(
    reg: &AgentRegistry,
    spec: &ChildLaunchSpec,
    account: &str,
    model: &str,
) -> Option<String> {
    crate::config::disabled_model(&spec.disabled_models, account, model)
        .or_else(|| {
            spec.health_home
                .as_deref()
                .and_then(|home| crate::account_gate::disabled_in(home, account, model))
        })
        .or_else(|| {
            reg.account_down(account)
                .then(|| "account circuit open".into())
        })
        .or_else(|| {
            (reg.remaining_tokens(&spec.budget, account, model) == Some(0)).then(|| "budget".into())
        })
}

/// Same-transcript continuations after a transient provider failure.
pub(super) const MAX_AUTO_CONTINUES: u32 = 3;
/// Longest cooldown a worker waits out in place before relaunching.
pub(super) const MAX_COOLDOWN_WAIT_SECS: u64 = 120;
/// Backoff per auto-continue attempt when no cooldown hint exists.
pub(super) const AUTO_CONTINUE_BACKOFF_SECS: u64 = 15;
/// One "second" of cooldown wait; scaled down so tests run fast.
#[cfg(not(test))]
pub(super) const WAIT_UNIT: Duration = Duration::from_secs(1);
#[cfg(test)]
pub(super) const WAIT_UNIT: Duration = Duration::from_millis(1);

/// The `(retry in Ns)` hint of a provider-health block.
pub(super) fn retry_in_secs(block: &str) -> Option<u64> {
    let i = block.find("(retry in ")? + "(retry in ".len();
    block[i..].split_once("s)")?.0.parse().ok()
}

#[cfg(test)]
pub(crate) fn retry_in_secs_for_test(block: &str) -> Option<u64> {
    retry_in_secs(block)
}

/// A health-only block that a short in-place wait resolves.
pub(super) fn short_cooldown(
    reg: &AgentRegistry,
    spec: &ChildLaunchSpec,
    account: &str,
    model: &str,
) -> Option<u64> {
    if hard_block(reg, spec, account, model).is_some() {
        return None;
    }
    let block = spec
        .health_home
        .as_deref()
        .and_then(|home| crate::provider::health::snapshot(home).block(account, model))?;
    retry_in_secs(&block).filter(|&s| s <= MAX_COOLDOWN_WAIT_SECS)
}

/// HTTP status / network cause of a failed child, read from the adapter-owned
/// prefix of the child's error string. Never carries provider text.
pub(super) fn failure_diag(out: &ToolOutput) -> crate::provider::Diagnostic {
    out.metadata
        .as_ref()
        .and_then(|m| m.get("error"))
        .and_then(Value::as_str)
        .map(crate::provider::Diagnostic::from_error)
        .unwrap_or_default()
}

/// Wire name of an `ErrorKind` (its serde form), `"other"` if it has none.
pub(super) fn error_kind_name(kind: ErrorKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "other".into())
}

/// Fixed category text for a transient failure kind (no provider text).
pub(super) fn transient_category(kind: ErrorKind) -> String {
    match kind {
        ErrorKind::RateLimit => "rate limited",
        ErrorKind::Server => "provider service error",
        ErrorKind::Connect => "connection failed",
        ErrorKind::Network => "response interrupted or timed out",
        ErrorKind::ModelUnavailable => "model unavailable",
        _ => "other",
    }
    .into()
}

pub(super) fn transient(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::RateLimit
            | ErrorKind::Server
            | ErrorKind::Connect
            | ErrorKind::Network
            | ErrorKind::ModelUnavailable
    )
}

pub(super) fn blocked_route_note(block: &str) -> String {
    if block == "budget" {
        "downgraded: budget".into()
    } else {
        format!("fallback: {block}")
    }
}

impl WorkerPlan {
    pub(super) fn fallback(
        &mut self,
        reg: &AgentRegistry,
        reason: &str,
    ) -> Option<(ResolvedEndpoint, RouteRecord)> {
        let (routing, parent) = (self.spec.routing.as_ref()?, self.spec.parent.as_ref()?);
        // Recheck the target project's whitelist, even when it changed while
        // the first child was running. Do not re-resolve any failed route.
        let additional = crate::config::project_worker_pool(&self.cwd).ok()?;
        while !self.fallbacks.is_empty() {
            let m = self.fallbacks.remove(0);
            if !routing.allows(&m, additional.as_ref())
                || self.needs.check(&m).is_err()
                || worker_block(reg, &self.spec, &m.account, &m.model).is_some()
            {
                continue;
            }
            if let Ok(ep) = routing.endpoint(parent, &m, |k| std::env::var(k).ok()) {
                self.attempt += 1;
                return Some((
                    ep,
                    RouteRecord {
                        account: Some(m.account),
                        model: Some(m.model),
                        source: Some("fallback".into()),
                        reason: Some(reason.into()),
                    },
                ));
            }
        }
        None
    }

    pub(super) fn command(
        &self,
        endpoint: &ResolvedEndpoint,
        dir: &Path,
        cwd: &Path,
        id: &str,
        remaining: Option<u64>,
    ) -> Command {
        let mut limits = self.spec.limits.clone();
        if let Some(remaining) = remaining {
            limits.token_budget = effective_token_budget(limits.token_budget, Some(remaining));
        }
        let mut command = self.program.command();
        command
            .args(build_child_args(&limits, dir, &self.tools, Some(endpoint)))
            .current_dir(cwd);
        configure_child_env(&mut command, &self.spec, Some(endpoint), id);
        set_worker_cargo_target_dir(&mut command, dir, id);
        command.env(crate::agent::worker_events::DIR_ENV, dir);
        command
    }

    pub(super) fn context_warning(&self, endpoint: &ResolvedEndpoint) -> Option<String> {
        self.needs.context_warning(
            self.spec
                .routing
                .as_ref()?
                .metadata(&endpoint.account_id, &endpoint.model)?,
        )
    }
}

/// Preserve the brief body/amendments verbatim across a retry. A new
/// transcript prevents replaying failed-attempt context to another account.
pub(super) fn persist_fallback_route(
    dir: &Path,
    route: &RouteRecord,
    previous: &ResolvedEndpoint,
) -> std::io::Result<()> {
    let from = crate::worker_routing::model_label(&previous.account_id, &previous.model);
    let record = dir.join(TOOLS_RECORD);
    let mut saved: Option<Value> = None;
    // The brief rewrite (and the tools.json update before it) runs inside
    // `update_front_matter_with`, i.e. under `brief_write_lock`, so the
    // attempt counter is read and written without a racing rewrite.
    let result = crate::agent::brief::update_front_matter_with(dir, |text| {
        let attempt = (crate::agent::brief::front_matter_get(text, "route_attempt")
            .and_then(|n| n.parse::<u32>().ok())
            .unwrap_or(1)
            + 1)
        .to_string();
        let mut fields = Vec::new();
        for (key, value) in [
            ("account", route.account.as_deref()),
            ("model", route.model.as_deref()),
            ("route_source", route.source.as_deref()),
            ("route_reason", route.reason.as_deref()),
            ("route_previous", Some(from.as_str())),
            ("route_attempt", Some(attempt.as_str())),
        ] {
            if let Some(value) = value {
                fields.push((key.to_string(), value.to_string()));
            }
        }
        // Validate the front matter before touching tools.json.
        let mut check = text.to_string();
        for (key, value) in &fields {
            check = crate::agent::brief::upsert_front_matter_field(&check, key, value).ok_or_else(
                || {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "invalid brief front-matter",
                    )
                },
            )?;
        }
        // Update both records. An interruption between writes leaves them
        // inconsistent, which disk adoption must reject, not guess through.
        let mut data: Value = serde_json::from_slice(&std::fs::read(&record)?)?;
        if !data.is_object() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid dispatch record",
            ));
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

pub(super) fn persist_attempt_cache(dir: &Path, usage: &Value) -> std::io::Result<()> {
    let sample = usage
        .get("cache_sample")
        .and_then(|v| serde_json::from_value::<crate::event::CacheSample>(v.clone()).ok())
        .and_then(crate::agent::brief::valid_cache_sample);
    if let Some(sample) = sample {
        let path = dir.join(crate::agent::brief::CACHE_SAMPLE_FILE);
        crate::migration::publish(&path, &serde_json::to_string(&sample)?, true)?;
    }
    Ok(())
}

/// Unlike the general session reader, reject a missing or misplaced
/// header and incomplete records without panicking on an empty file.
pub(super) fn read_attempt(
    path: &Path,
) -> Result<
    (
        crate::session::SessionHeader,
        Vec<crate::session::SessionEntry>,
    ),
    (),
> {
    use crate::session::SessionEntry;
    use std::io::{BufRead, BufReader};
    let mut lines = BufReader::new(std::fs::File::open(path).map_err(|_| ())?).lines();
    let parse = |line: std::io::Result<String>| {
        serde_json::from_str::<SessionEntry>(&line.map_err(|_| ())?).map_err(|_| ())
    };
    let SessionEntry::Header {
        version: 2,
        id,
        parent_id,
        cwd,
        model,
        base_url,
        name,
        ..
    } = parse(lines.next().ok_or(())?)?
    else {
        return Err(());
    };
    let entries = lines.map(parse).collect::<Result<Vec<_>, _>>()?;
    if entries
        .iter()
        .any(|e| matches!(e, SessionEntry::Header { .. }))
    {
        return Err(());
    }
    Ok((
        crate::session::SessionHeader {
            id,
            parent_id,
            cwd: cwd.into(),
            model,
            base_url,
            name,
            personality: None,
        },
        entries,
    ))
}

pub(super) const REPLAY_BLOCK_FILE: &str = "tool-dispatched";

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
pub(super) fn tools_can_write(tools: &[String]) -> bool {
    tools.is_empty()
        || tools
            .iter()
            .any(|t| !replay_read_only(&crate::tool::normalize_tool_name(t)))
}

/// Release an Economy round lease off the async executor when dropping it
/// runs `git` (a watched unisolated writer).
pub(super) async fn release_round(round: Option<crate::tool::fast_rounds::Lease>) {
    if let Some(r) = round.filter(crate::tool::fast_rounds::Lease::watching) {
        let _ = tokio::task::spawn_blocking(move || drop(r)).await;
    }
}

/// Record before dispatch, independently of best-effort session appends.
pub(crate) fn block_replay(session: &Path) -> std::io::Result<()> {
    let dir = session
        .parent()
        .ok_or_else(|| std::io::Error::other("missing worker session directory"))?;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(REPLAY_BLOCK_FILE))?;
    Ok(())
}

pub(super) fn replay_check(dir: &Path, ep: &ResolvedEndpoint) -> Result<(), &'static str> {
    use crate::session::SessionEntry;
    match std::fs::symlink_metadata(dir.join(REPLAY_BLOCK_FILE)) {
        Ok(_) => return Err("a potentially side-effecting tool was dispatched"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("could not verify worker replay evidence"),
    }
    let path = dir.join("transcript.jsonl");
    let ambiguous = "started attempt transcript is missing, invalid, or ambiguous";
    if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
        return Err(ambiguous);
    }
    let (header, entries) = read_attempt(&path).map_err(|_| ambiguous)?;
    if header.model != ep.model || header.base_url != ep.base_url {
        return Err(ambiguous);
    }
    let mut calls = HashSet::new();
    for entry in &entries {
        match entry {
            SessionEntry::ToolCall { id, tool_name, .. } => {
                if !replay_read_only(tool_name) {
                    return Err("a potentially side-effecting tool was dispatched");
                }
                if !calls.insert(id) {
                    return Err(ambiguous);
                }
            }
            SessionEntry::ToolResult { tool_call_id, .. } if !calls.remove(tool_call_id) => {
                return Err(ambiguous)
            }
            SessionEntry::ModelChange { .. } => return Err(ambiguous),
            _ => {}
        }
    }
    if !calls.is_empty() {
        return Err(ambiguous);
    }
    Ok(())
}

pub(super) fn archive_first_attempt(
    dir: &Path,
    route: &RouteRecord,
    previous: &ResolvedEndpoint,
) -> std::io::Result<()> {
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
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        persist_fallback_route(dir, route, previous)
    })();
    if result.is_err() {
        for file in moved {
            let _ = std::fs::rename(archive.join(file), dir.join(file));
        }
        let _ = std::fs::remove_dir(&archive);
    }
    result
}

pub(super) fn prepare_run(
    l: &Launcher,
    agent: &AgentConfig,
    task: &str,
    cwd: &Path,
    label: Option<&str>,
    name: Option<&str>,
    isolation: Option<&str>,
) -> Result<PreparedRun, ToolOutput> {
    prepare_routed_run(
        l, agent, task, cwd, label, name, isolation, None, None, false,
    )
}

/// Pick the best-scored usable route from the effective roster and return
/// the rest, in score order, for failover.
pub(super) fn select_profile_worker(
    l: &Launcher,
    routing: &WorkerRouting,
    parent: &ResolvedEndpoint,
    needs: BriefNeeds,
    additional: Option<&crate::config::WorkersSection>,
    difficulty: Difficulty,
    steps: usize,
    task_tag: Option<&str>,
    diagnostics: &mut crate::agent::brief::RouteDiagnostics,
) -> Result<(ResolvedEndpoint, RouteRecord, Vec<WorkerModel>), ToolOutput> {
    let ranked = routing.eligible(additional, difficulty);
    let latency = routing.latency();
    // Pool baseline and hard gates (design §4–§5) before any ranking; each
    // exclusion is kept for the route reason or the error.
    let mut excluded = Vec::new();
    let mut candidates = Vec::new();
    for m in ranked.iter().copied() {
        match needs.check(m) {
            Ok(()) => candidates.push(m),
            Err(e) => excluded.push(e),
        }
    }
    if candidates.is_empty() && !ranked.is_empty() {
        return Err(soft_error(format!(
            "No eligible worker model: {}",
            excluded.join("; ")
        )));
    }
    if candidates.is_empty() {
        // Nothing in the roster takes this task: say how fine to split.
        let best = routing.highest_difficulty(additional, |m| {
            needs.check(m).is_ok()
                && worker_block(&l.registry, &l.spec, &m.account, &m.model).is_none()
        });
        return Err(soft_error(crate::worker_routing::difficulty_error(
            difficulty, steps, best,
        )));
    }
    // Availability is a hard gate: unavailable matches must not constrain
    // the scored ordering of candidates that can actually be dispatched.
    let mut unavailable = None;
    let mut blocked = Vec::new();
    candidates.retain(|m| {
        let error = worker_block(&l.registry, &l.spec, &m.account, &m.model)
            .map(|block| format!("{}: {block}", m.id))
            .or_else(|| {
                routing
                    .endpoint(parent, m, |k| std::env::var(k).ok())
                    .err()
                    .map(|_| format!("{}: endpoint unavailable", m.id))
            });
        if let Some(error) = error {
            blocked.push(error.clone());
            unavailable.get_or_insert(error);
            false
        } else {
            true
        }
    });
    if candidates.is_empty() {
        return Err(soft_error(
            unavailable.unwrap_or_else(|| "No available worker models".into()),
        ));
    }
    // Scored order (best first); the next phase turns it into the route reason.
    let mut stats_unavailable: Vec<&'static str> = Vec::new();
    let now = chrono::Utc::now().timestamp_millis();
    let outcomes = crate::worker_routing::load_outcomes(now).unwrap_or_else(|e| {
        crate::note!("nanopi: debug: routing outcomes unavailable: {e}");
        stats_unavailable.push("outcomes");
        Vec::new()
    });
    let network = crate::worker_routing::network_stats(now).unwrap_or_else(|e| {
        crate::note!("nanopi: debug: routing network stats unavailable: {e}");
        stats_unavailable.push("network");
        BTreeMap::new()
    });
    let last_used = crate::worker_routing::load_worker_last_used().unwrap_or_else(|e| {
        crate::note!("nanopi: debug: worker usage history unavailable: {e}");
        stats_unavailable.push("worker usage");
        None
    });
    let scored = routing.score_tagged_with_idle(
        &candidates,
        difficulty,
        &latency,
        &outcomes,
        task_tag,
        &network,
        last_used.as_ref(),
        now,
        |m| {
            let cap = l
                .spec
                .account_limits
                .get(&m.account)
                .copied()
                .filter(|&n| n > 0)
                .unwrap_or(4);
            (l.registry.running_on(&m.account, &m.model) as f64 / cap as f64).min(1.0)
        },
    );
    let rank: BTreeMap<&str, usize> = scored
        .iter()
        .enumerate()
        .map(|(i, s)| (s.id.as_str(), i))
        .collect();
    candidates.sort_by_key(|m| rank.get(m.id.as_str()).copied().unwrap_or(usize::MAX));
    let source = routing.preference_route().0;
    let mut remaining = candidates.into_iter();
    while let Some(m) = remaining.next() {
        let resolved = (|| {
            if let Some(block) = worker_block(&l.registry, &l.spec, &m.account, &m.model) {
                return Err(format!("{}: {block}", m.id));
            }
            routing
                .endpoint(parent, m, |k| std::env::var(k).ok())
                .map_err(|_| format!("{}: endpoint unavailable", m.id))
        })();
        match resolved {
            Ok(ep) => {
                if let Some(stats) = latency.get(&m.id) {
                    diagnostics.completion_ms =
                        stats.mean_complete_ms().map(|ms| ms.round() as u64);
                    diagnostics.completion_samples =
                        diagnostics.completion_ms.map(|_| stats.complete_count());
                }
                // The scored path explains the actual pick against the rest.
                let weights = routing.weights();
                let reason = crate::worker_routing::route_reason(
                    routing.scoring_preference(),
                    weights,
                    &scored,
                    &m.id,
                    &excluded,
                );
                let reason = if stats_unavailable.is_empty() {
                    reason
                } else {
                    diagnostics.stats_unavailable = true;
                    crate::worker_routing::truncate_route_reason(format!(
                        "stats unavailable ({}); priors used · {reason}",
                        stats_unavailable.join(", ")
                    ))
                };
                if let Some(c) = scored.iter().find(|s| s.id == m.id) {
                    diagnostics.success = Some(c.components.success);
                    diagnostics.samples = Some(c.n);
                }
                diagnostics.runner_up = scored.iter().find(|s| s.id != m.id).map(|s| s.id.clone());
                diagnostics.route_meta = Some(json!({
                    "chosen": m.id, "reason": reason, "task_tag": task_tag,
                    "scored_count": scored.len(),
                    "difficulty": difficulty.as_str(),
                    "difficulty_excluded": routing.difficulty_excluded(additional, difficulty)
                        .iter()
                        .map(|m| json!({"id": m.id, "max_difficulty": m.max_difficulty.as_str()}))
                        .collect::<Vec<_>>(),
                    "stats_unavailable": (!stats_unavailable.is_empty()).then_some(&stats_unavailable),
                    "candidates": crate::worker_routing::route_candidates_json(&scored, &m.id, weights),
                }));
                let route = RouteRecord {
                    account: Some(m.account.clone()),
                    model: Some(m.model.clone()),
                    source: Some(source.into()),
                    reason: Some(reason),
                };
                let rest: Vec<&WorkerModel> = remaining.collect();
                let fallbacks = rest
                    .iter()
                    .filter(|next| routing.may_fallback(m, next))
                    .map(|&next| next.clone())
                    .collect();
                diagnostics.rotation = Some(crate::tool::agent::RotationPool {
                    ranked: std::iter::once(m).chain(rest).cloned().collect(),
                    scored,
                    latency,
                    excluded,
                    blocked,
                });
                return Ok((ep, route, fallbacks));
            }
            Err(e) => {
                unavailable.get_or_insert(e);
            }
        }
    }
    let mut msg =
        unavailable.unwrap_or_else(|| "No worker models in the active profile/project pool".into());
    if !excluded.is_empty() {
        msg.push_str(&format!("; excluded: {}", excluded.join("; ")));
    }
    Err(soft_error(msg))
}

/// The task difficulty and step count of a dispatch: from its plan, else
/// (internal dispatches without a plan) easy.
pub(super) fn dispatch_difficulty(
    plan: Option<&crate::agent::brief::DispatchPlan>,
) -> (Difficulty, usize) {
    plan.map_or((Difficulty::Easy, 0), |p| (p.difficulty(), p.steps.len()))
}
