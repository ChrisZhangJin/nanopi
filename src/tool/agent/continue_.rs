use super::*;

/// What a detached run hands to whoever awaits it: the tool result, and
/// the outbox text that stands in for it if nobody is there to take it.
pub(super) struct Finished {
    pub(super) out: ToolOutput,
    pub(super) entry: String,
}

/// The waiting half of a detached foreground dispatch. Awaiting
/// [`result`](Self::result) gives the tool result like a plain foreground
/// call would. Dropping it first (the turn was cancelled) leaves the
/// agent running; whatever it produced, now or later, goes to the outbox
/// instead, so a result is delivered exactly once: to the caller or to
/// the next turn, never both and never neither.
pub(super) struct DetachedWait {
    pub(super) rx: Option<tokio::sync::oneshot::Receiver<Finished>>,
    pub(super) reg: Arc<AgentRegistry>,
}

impl DetachedWait {
    pub(super) fn new(
        rx: tokio::sync::oneshot::Receiver<Finished>,
        reg: &Arc<AgentRegistry>,
    ) -> Self {
        Self {
            rx: Some(rx),
            reg: Arc::clone(reg),
        }
    }

    pub(super) async fn result(mut self) -> ToolOutput {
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
pub(super) fn spawn_detached(reg: &Arc<AgentRegistry>, prepared: PreparedRun) -> DetachedWait {
    let (tx, rx) = tokio::sync::oneshot::channel();
    spawn_tracked(reg, prepared, Some(tx));
    DetachedWait::new(rx, reg)
}

/// Run `prepared` on a detached, registry-tracked task. `reply`, when
/// given, receives the result for a caller still waiting; a report for
/// the outbox is pushed only when nobody takes it (always, if `None`).
pub(super) fn spawn_tracked(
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
                if !dir_task.join("report.md").exists() && !reg_task.is_detached(&id_task) {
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
        let text = if let Some(ep) = &endpoint {
            redact(&text, ep)
        } else {
            text
        };
        let capped = cap_report(text, &report_path);
        let routed_report = out
            .as_ref()
            .filter(|out| has_route_notes(out))
            .map(|out| cap_report(out.content.clone(), &report_path));
        let entry = AgentRegistry::report_entry(
            &id_task,
            final_state,
            routed_report.as_deref().unwrap_or(&capped),
        );
        match reply {
            Some(tx) => {
                let out = out.unwrap_or_else(|| ToolOutput {
                    content: format!("[agent {id_task} stopped]\n\n{capped}"),
                    is_error: true,
                    metadata: Some(
                        json!({"agent_id": id_task, "agent_dir": dir_task.to_string_lossy()}),
                    ),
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

/// The run's route is not simply the one it was prepared with. Its result
/// text names the changes and is redacted for the route that produced it.
fn has_route_notes(out: &ToolOutput) -> bool {
    out.metadata
        .as_ref()
        .is_some_and(|meta| meta["route_notes"].is_array())
}

/// Told to the model with every background dispatch: without it, models
/// tend to keep the turn open and poll (`list_agents`, `bash sleep`),
/// which blocks the foreground conversation the dispatch was meant to
/// free up.
pub(super) const BACKGROUND_NOTE: &str =
    "The agent is running in the background. Its report will be \
added to the conversation automatically when it finishes. Do not wait, poll list_agents, \
or sleep for it: tell the user it has started and end your turn.";

/// Parent-written dispatch record, separate from the lossy brief.
pub(super) const TOOLS_RECORD: &str = "tools.json";

pub(super) fn persist_tools(
    dir: &Path,
    tools: &[String],
    endpoint: Option<&ResolvedEndpoint>,
    program: &ChildProgram,
) -> std::io::Result<()> {
    write_private(
        &dir.join(TOOLS_RECORD),
        &json!({
            "tools": tools,
            "account": endpoint.map(|ep| &ep.account_id),
            "model": endpoint.map(|ep| &ep.model),
            // The exact executable (plus leading args) this dispatch ran.
            // A continuation re-invokes exactly this, never `current_exe()`:
            // an embedding or test harness supplies its own program, and
            // there `current_exe()` is not `nanopi` at all.
            "program": program.program.to_string_lossy(),
            "leading_args": program.leading_args,
        })
        .to_string(),
    )
}

/// The child program recorded by the original dispatch, when the record
/// carries a complete one. `None` for records written before the program
/// was recorded (or a damaged one): the caller falls back to the
/// launcher's own program, i.e. the pre-existing behaviour.
pub(super) fn recorded_program(record: &Value) -> Option<ChildProgram> {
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
    Some(ChildProgram {
        program: program.into(),
        leading_args,
    })
}

/// An adopted worker's allowlist must agree with the complete original
/// record. Neither file is a source of MCP authority.
pub(super) fn recover_tools(record: &Value, brief_tools: &str) -> Option<Vec<String>> {
    let tools: Vec<String> = serde_json::from_value(record.get("tools")?.clone()).ok()?;
    let rendered = if tools.is_empty() {
        "(all)".into()
    } else {
        tools.join(", ")
    };
    (rendered == brief_tools).then_some(tools)
}

/// Continue only the recorded route and privileges. In particular, never
/// call the fresh route selector with an existing transcript.
pub(crate) fn prepare_continue(
    l: &Launcher,
    id: &str,
    dir: &Path,
    _cwd: &Path,
) -> Result<PreparedRun, String> {
    prepare_continue_with_channel(
        l,
        id,
        dir,
        None,
        #[cfg(unix)]
        crate::mcp::ipc::global(),
    )
}

pub(super) fn prepare_continue_with_channel(
    l: &Launcher,
    id: &str,
    dir: &Path,
    transfer: Option<&Target>,
    #[cfg(unix)] server: Option<Arc<crate::mcp::ipc::IpcServer>>,
) -> Result<PreparedRun, String> {
    let error = |why: &str| format!("Cannot continue agent {id}: {why}");
    let original = dir
        .ancestors()
        .nth(4)
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| error("original project directory unavailable"))?;
    let original = original
        .canonicalize()
        .map_err(|_| error("original project directory unavailable"))?;
    let original = original.as_path();
    if !transfer.is_some_and(|t| t.live) {
        undo_switch(dir).map_err(|e| error(&e))?;
    }
    let brief = std::fs::read_to_string(dir.join("brief.md"))
        .map_err(|_| error("original brief unavailable"))?;
    if brief.lines().next() != Some("---") || !brief.lines().skip(1).any(|line| line == "---") {
        return Err(error("invalid original brief"));
    }
    let fields = crate::agent::brief::parse_front_matter(&brief);
    let get = |key: &str| -> Result<Option<&str>, String> {
        let mut values = fields
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_str());
        let first = values.next();
        if values.next().is_some() {
            return Err(error("ambiguous original dispatch record"));
        }
        Ok(first)
    };
    if get("id")? != Some(id) || get("parent")? != Some(l.registry.run_id()) {
        return Err(error(
            "original dispatch record does not match this agent and run",
        ));
    }
    let live_tools = l.registry.recorded_agent_tools(id);
    // The parent-written dispatch record (tools.json), read once: the
    // privileges check below and the program the original dispatch ran
    // both come from it. Missing or malformed is not fatal here — the
    // `live_tools` path only needs it for the program.
    let record: Option<Value> = std::fs::read(dir.join(TOOLS_RECORD))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    // A continuation re-invokes exactly the program the first attempt
    // ran. `l.program` is only a fallback for records written before the
    // program was recorded: defaulting to `current_exe()` would run
    // whatever binary happens to be executing — a test harness or an
    // embedding, where that is not `nanopi` at all.
    let program = record
        .as_ref()
        .and_then(recorded_program)
        .unwrap_or_else(|| l.program.clone());
    let entry = l
        .registry
        .snapshot()
        .into_iter()
        .find(|e| e.id == id && e.dir == dir);
    let route = entry.as_ref().map(|e| &e.route);
    let (account, model) = if live_tools.is_some() {
        (
            route.and_then(|r| r.account.as_deref()),
            route.and_then(|r| r.model.as_deref()),
        )
    } else {
        (get("account")?, get("model")?)
    };
    let (Some(account), Some(model)) = (
        account.filter(|s| !s.is_empty()),
        model.filter(|s| !s.is_empty() && *s != "(inherit)"),
    ) else {
        return Err(error("original account/model not recorded"));
    };
    let parent = l
        .spec
        .parent
        .as_ref()
        .ok_or_else(|| error("no active worker endpoint"))?;
    let restriction = crate::config::project_worker_pool(original)?;
    let endpoint = if let Some(target) = transfer {
        // Already chosen and gated; the recorded route need not be usable.
        target.endpoint.clone()
    } else if let Some(routing) = &l.spec.routing {
        routing
            .resume(parent, account, model, restriction.as_ref(), |k| {
                std::env::var(k).ok()
            })
            .map_err(|_| error("original account/model is not available in the active pool"))?
    } else if parent.account_id == account
        && parent.model == model
        && restriction
            .as_ref()
            .is_none_or(|r| r.allows_model(account, model, &parent.account_id))
    {
        parent.clone()
    } else {
        return Err(error("original account/model is not the active endpoint"));
    };
    let blocked = match transfer {
        None => worker_block(&l.registry, &l.spec, account, model),
        Some(_) => None,
    };
    if let Some(block) = blocked {
        // A short provider cooldown is waited out by `run_body`.
        if short_cooldown(&l.registry, &l.spec, account, model).is_none() {
            return Err(error(&format!("original route blocked: {block}")));
        }
    }
    let tools = match live_tools {
        Some(ref tools) => tools.clone(),
        None => {
            let record = record
                .as_ref()
                .ok_or_else(|| error("original tool privileges cannot be confirmed"))?;
            let tools = recover_tools(record, get("tools")?.unwrap_or_default())
                .ok_or_else(|| error("original tool privileges cannot be confirmed"))?;
            if record["account"].as_str() != Some(account)
                || record["model"].as_str() != Some(model)
            {
                return Err(error("original account/model cannot be confirmed"));
            }
            if tools.iter().any(|t| crate::mcp::proxy::is_mcp_name(t)) {
                return Err(error(
                    "MCP grants do not carry over between processes; dispatch a new agent",
                ));
            }
            validate_tools_with(&tools, &[])
                .map_err(|_| error("original tools are no longer available"))?
        }
    };
    let mcp = McpAccess::for_tools(&tools);
    #[cfg(unix)]
    let mcp = McpAccess { server, ..mcp };

    let worktree = match l.registry.original_worktree(id) {
        Some(worktree) => worktree,
        None => match (get("worktree")?, get("branch")?) {
            (Some(path), Some(branch)) => Some(
                crate::worktree::from_front_matter(path, branch)
                    .map_err(|_| error("invalid original worktree record"))?,
            ),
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
            || crate::worktree::detect(original).as_deref() != Some(wt.repo_root.as_path())
        {
            return Err(error("worktree does not match the original dispatch"));
        }
    }
    let child_cwd = worktree.as_ref().map_or(original, |wt| wt.path.as_path());
    let transcript = dir.join("transcript.jsonl");
    // The transcript's endpoint and cwd are independent corroboration of
    // the brief. Refuse a moved endpoint even if its account id was reused.
    match std::fs::symlink_metadata(&transcript) {
        Ok(meta) if meta.is_file() && meta.len() > 0 => {
            let (header, entries) = if transfer.is_some() {
                read_transcript(&transcript)
            } else {
                read_attempt(&transcript)
            }
            .map_err(|_| error("invalid original transcript"))?;
            let base_url = match transfer {
                Some(_) => old_base_url(l, account, model),
                None => Some(endpoint.base_url.clone()),
            };
            if header.cwd != child_cwd
                || !route_explained(
                    &transfer_records(dir),
                    &header,
                    &entries,
                    model,
                    base_url.as_deref(),
                )
            {
                return Err(error(
                    "original transcript endpoint or cwd does not match the authorized route",
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && live_tools.is_some() => {}
        _ => return Err(error("original transcript cannot be confirmed")),
    }
    if !mcp.available() {
        return Err(error("original MCP grants are unavailable"));
    }
    let worktree = worktree
        .as_ref()
        .map(crate::worktree::reopen)
        .transpose()
        .map_err(|_| {
            error("original worktree is unavailable or no longer on its recorded branch")
        })?;
    let child_cwd = worktree.as_ref().map_or(original, |wt| wt.path.as_path());
    let plan = WorkerPlan {
        spec: l.spec.clone(),
        program,
        cwd: original.to_path_buf(),
        tools,
        needs: BriefNeeds::new("", ""),
        fallbacks: Vec::new(),
        attempt: 1,
    };
    let remaining =
        l.registry
            .remaining_tokens(&l.spec.budget, &endpoint.account_id, &endpoint.model);
    let command = plan.command(&endpoint, dir, child_cwd, id, remaining);
    let live = transfer.is_some_and(|t| t.live);
    let round = l
        .spec
        .fast_round_check()
        .filter(|_| !live)
        .and_then(|check| {
            let repo = worktree
                .as_ref()
                .map(|wt| wt.repo_root.clone())
                .or_else(|| crate::worktree::detect(original))?;
            let lease =
                crate::tool::fast_rounds::Lease::begin(&repo, check, Some(&l.registry).cloned());
            Some(if worktree.is_none() && tools_can_write(&plan.tools) {
                lease.watch_tree(dir)
            } else {
                lease
            })
        });
    Ok(PreparedRun {
        id: id.to_string(),
        dir: dir.to_path_buf(),
        command,
        endpoint: Some(endpoint),
        policy: l.spec.clone(),
        plan: Some(plan),
        route_note: None,
        route_meta: None,
        timeout: l.spec.limits.timeout,
        round,
        worktree,
        mcp,
        continuation: true,
    })
}

/// Preserve the last report without leaving its front matter in the current
/// report's path. Links to step files remain relative to the same directory.
pub(super) fn archive_attempt_report(dir: &Path, reason: &str) {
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
        let (final_state, result) = tokio::select! {
            biased;
            _ = token_task.cancelled() => (AgentState::Stopped, None),
            out = run_body(reg_ref, prepared) => {
                let state = reg_ref.snapshot().into_iter().find(|e| e.id == id_task)
                    .map_or(AgentState::Failed, |e| e.state);
                let as_is = out.is_error || has_route_notes(&out);
                (state, as_is.then_some(out.content))
            }
        };
        let report_path = dir_task.join("report.md");
        if final_state == AgentState::Stopped && !report_path.exists() {
            // Cancellation can win before run_body is polled at all.
            ensure_report(&dir_task, &id_task, final_state, "stopped by parent");
            reg_task.set_state(&id_task, final_state);
        }
        let text = std::fs::read_to_string(&report_path).unwrap_or_default();
        let text = if let Some(ep) = &endpoint {
            redact(&text, ep)
        } else {
            text
        };
        let capped = cap_report(result.unwrap_or(text), &report_path);
        reg_task.push_report(&id_task, final_state, &capped);
    });

    reg.track_background(&id, handle, token);
}
