use super::*;

/// Resolve + override + validate + run one dispatch item, waiting for it.
///
/// Where the registry says foreground dispatches are detached (the
/// interactive TUI), the agent runs on its own tracked task and this only
/// awaits it: dropping this future (Esc cancelling the turn) leaves the
/// agent running. Everywhere else the agent is owned by this future and
/// dies with it.
pub(super) async fn run_item(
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
    let prepared = prepare_routed_run(
        l,
        &cfg,
        task,
        run_cwd,
        item.description.as_deref(),
        item.name.as_deref(),
        item.isolation.as_deref(),
        item.role.as_deref(),
        Some(&item.plan),
        item.supersedes.is_none(),
    );
    if let Ok(p) = &prepared {
        note_supersedes(&l.registry, item, p);
    }
    match prepared {
        Ok(prepared) if l.registry.detach_foreground() => {
            spawn_detached(&l.registry, prepared).result().await
        }
        Ok(prepared) => run_body(&l.registry, prepared).await,
        Err(soft) => soft,
    }
}

/// `background: true` counterpart to [`run_item`]: identical
/// resolve/override/validate pipeline, then `prepare_run` +
/// `spawn_background` instead of awaiting the run (CTL-01).
pub(super) async fn run_item_background(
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
pub(super) async fn prepare_item(
    l: &Launcher,
    item: &AgentItem,
    task: &str,
    scope: AgentScope,
    run_cwd: &Path,
) -> Result<PreparedRun, ToolOutput> {
    let cfg = build_item_config(l, item, scope, run_cwd)?;
    let prepared = prepare_routed_run(
        l,
        &cfg,
        task,
        run_cwd,
        item.description.as_deref(),
        item.name.as_deref(),
        item.isolation.as_deref(),
        item.role.as_deref(),
        Some(&item.plan),
        item.supersedes.is_none(),
    )?;
    note_supersedes(&l.registry, item, &prepared);
    Ok(prepared)
}

/// v0.19: a redispatch that names the agent it redoes marks that agent's
/// outcome superseded (background, best-effort). The run is the new
/// agent's run directory name. An unknown id is only a note.
pub(super) fn note_supersedes(reg: &AgentRegistry, item: &AgentItem, prepared: &PreparedRun) {
    let Some(old) = item.supersedes.as_deref() else {
        return;
    };
    if old == prepared.id {
        crate::note!("nanopi: debug: supersedes: {old} cannot supersede itself");
        return;
    }
    // Read by the failure hint: a redo that fails again is moved, not split.
    if let Err(e) = crate::agent::brief::update_front_matter(&prepared.dir, &[("supersedes", old)])
    {
        crate::note!("nanopi: debug: supersedes: {e}");
    }
    if !reg.snapshot().iter().any(|e| e.id == old) {
        crate::note!("nanopi: debug: supersedes: unknown agent {old} in this run");
    }
    let Some(run) = prepared
        .dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
    else {
        crate::note!(
            "nanopi: debug: supersedes: no run directory for {}",
            prepared.id
        );
        return;
    };
    crate::stats::outcome::mark_superseded_in_background(run, old, &prepared.id);
}

/// How a queued chain step / batch item is labelled for people.
pub(super) fn item_label(item: &AgentItem) -> String {
    item.name
        .clone()
        .or_else(|| item.description.clone())
        .or_else(|| item.agent.clone())
        .unwrap_or_else(|| {
            let t: String = item.task.chars().take(60).collect();
            if t.len() < item.task.len() {
                format!("{t}…")
            } else {
                t
            }
        })
}

/// The agent's name for people, as written into its brief.
pub(super) fn brief_name(dir: &Path) -> Option<String> {
    let brief = std::fs::read_to_string(dir.join("brief.md")).ok()?;
    crate::agent::brief::front_matter_get(&brief, "name")
        .filter(|n| !n.trim().is_empty() && n != "(none)")
}

/// `background: true` parallel: prepare every task, start each as a
/// tracked background agent, and return at once with one
/// entry per task. Each report reaches the conversation on its own as
/// that agent finishes; a batch supervisor holds the batch's Economy rounds
/// and runs the post-batch integration check once all have finished.
pub(super) async fn run_parallel_background(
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
    let prepared: Vec<(AgentItem, Result<PreparedRun, ToolOutput>)> =
        join_all(items.into_iter().map(|item| {
            let run_cwd = resolve_cwd(base_cwd, item.cwd.as_deref());
            async move {
                let task = with_scope_note(&item.task, &item.scope);
                let p = prepare_item(l, &item, &task, scope, &run_cwd).await;
                (item, p)
            }
        }))
        .await;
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
                if let Some(n) = route_note {
                    line["route_note"] = json!(n);
                }
                if let Some(r) = route_meta {
                    line["route"] = r;
                }
                agents.push(line);
            }
            Err(soft) => {
                any_error = true;
                agents.push(json!({"id": null, "name": item_label(&item), "state": "failed", "error": soft.content}));
            }
        }
    }
    let started: Vec<Value> = agents
        .iter()
        .filter_map(|a| a["id"].as_str().map(|s| json!(s)))
        .collect();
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
            }))
            .await
            .into_iter()
            .flatten()
            .collect();
            let mut summary = format_parallel(
                &outs
                    .iter()
                    .map(|o| (String::new(), o.clone()))
                    .collect::<Vec<_>>(),
            );
            if let Some(v) = batch_verify(&spec, outs.iter(), &mut summary).await {
                reg.push_entry(format!("[batch {batch} integration] {v}"));
            }
        });
        l.registry
            .track_background(&batch_id, handle, CancellationToken::new());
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
pub(super) fn run_chain_background(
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
    let steps: Vec<Value> = labels
        .iter()
        .enumerate()
        .map(|(i, label)| {
            json!({
                "step": format!("{}/{total}", i + 1), "label": label, "state": "queued",
            })
        })
        .collect();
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
pub(super) async fn supervise_chain(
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
            ending = Some(format!(
                "failed at step {step}/{total} ({id}): the agent's task ended without a result"
            ));
            break;
        };
        reg.push_entry(f.entry);
        let state = reg
            .snapshot()
            .into_iter()
            .find(|e| e.id == id)
            .map(|e| e.state)
            .unwrap_or(AgentState::Failed);
        previous = f.out.content.clone();
        outs.push(f.out);
        if state == AgentState::Stopped || token.is_cancelled() {
            ending = Some(format!("stopped at step {step}/{total} ({id})"));
            break;
        }
        if state != AgentState::Completed {
            ending = Some(format!(
                "failed at step {step}/{total} ({id}: {})",
                state.as_str()
            ));
            break;
        }
    }
    token.cancel();
    let mut summary = format_parallel(
        &outs
            .iter()
            .map(|o| (String::new(), o.clone()))
            .collect::<Vec<_>>(),
    );
    let verify = batch_verify(&l.spec, outs.iter(), &mut summary).await;
    let head = format!(
        "[chain {chain_id} finished: {}]",
        ending.as_deref().unwrap_or("done")
    );
    match verify {
        Some(v) => format!("{head} {v}"),
        None => head,
    }
}

/// Discover + trust-gate a single agent. On failure returns a
/// soft-error `ToolOutput` describing what went wrong.
pub(super) fn resolve_agent(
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
    if agent.source == AgentSource::Project && !crate::trust::is_trusted(run_cwd) {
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
pub(super) async fn run_parallel(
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
pub(super) fn batch_rounds(
    l: &Launcher,
    base: &Path,
    items: &[AgentItem],
) -> Vec<crate::tool::fast_rounds::Lease> {
    if l.spec.fast_round_check().is_none() {
        return Vec::new();
    }
    let repos: std::collections::BTreeSet<PathBuf> = items
        .iter()
        .filter_map(|i| crate::worktree::detect(&resolve_cwd(base, i.cwd.as_deref())))
        .collect();
    repos
        .iter()
        .filter_map(|repo| l.spec.fast_round(repo, Some(&l.registry)))
        .collect()
}

/// Tell the agent the write scope it was given (advisory, M5).
pub(super) fn with_scope_note(task: &str, scope: &[String]) -> String {
    if scope.is_empty() {
        return task.to_string();
    }
    format!(
        "{task}\n\nWrite scope: {}. Other agents are editing other parts of the repo in parallel; \
         keep your edits inside this scope and say in your report if you had to go outside it.",
        scope
            .iter()
            .map(|g| format!("`{g}`"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Literal part of a scope glob up to its first wildcard, and whether
/// it has one.
pub(super) fn glob_prefix(g: &str) -> (&str, bool) {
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
pub(super) fn scopes_overlap(a: &str, b: &str) -> bool {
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
pub(super) fn scope_overlap_warnings(items: &[AgentItem]) -> Vec<String> {
    let label = |i: usize| {
        items[i]
            .name
            .clone()
            .or_else(|| items[i].description.clone())
            .unwrap_or_else(|| format!("tasks[{i}]"))
    };
    let mut out = Vec::new();
    for i in 0..items.len() {
        for j in i + 1..items.len() {
            let hit = items[i].scope.iter().find_map(|a| {
                items[j]
                    .scope
                    .iter()
                    .find(|b| scopes_overlap(a, b))
                    .map(|b| (a, b))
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
pub(super) fn writes_files(item: &AgentItem) -> bool {
    item.tools.as_ref().is_none_or(|tools| {
        tools.iter().any(|tool| {
            matches!(
                crate::tool::normalize_tool_name(tool).as_str(),
                "write" | "edit" | "bash"
            )
        })
    })
}

/// Require a worktree for every write-capable task in a parallel batch
/// with two or more writers. Launch must enforce the requirement, even
/// when Git is unavailable or a task's cwd is outside a repository.
pub(super) fn apply_auto_worktree(policy: &MergePolicy, items: &mut [AgentItem]) -> Option<String> {
    if !policy.auto_worktree || items.iter().filter(|i| writes_files(i)).count() < 2 {
        return None;
    }
    let mut n = 0;
    for item in items
        .iter_mut()
        .filter(|i| i.isolation.is_none() && writes_files(i))
    {
        item.isolation = Some("worktree".into());
        n += 1;
    }
    (n > 0).then(|| format!("auto_worktree: required isolation for {n} parallel write task(s)"))
}

/// Run the integration check once per repo in which this batch landed
/// changes, with that repo's merge queue held for the duration of the check.
/// Under Economy the check belongs to the repo's integration round instead
/// (see `fast_rounds`), so the batch only says it was deferred.
pub(super) async fn batch_verify<'a>(
    spec: &ChildLaunchSpec,
    outs: impl Iterator<Item = &'a ToolOutput>,
    batch: &mut ToolOutput,
) -> Option<String> {
    let policy = &spec.merge;
    let cmd = policy.stage_command(policy.postbatch_command.as_deref())?;
    let mut repos = BTreeMap::new();
    for meta in outs
        .filter_map(|o| o.metadata.as_ref())
        .filter(|m| m["worktree_outcome"] == "merged")
    {
        if let Some(root) = meta["worktree_repo"].as_str() {
            repos
                .entry(PathBuf::from(root))
                .or_insert_with(Vec::new)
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
    let timeout = policy
        .verify_timeout
        .unwrap_or(crate::worktree::DEFAULT_VERIFY_TIMEOUT);
    let multiple_repos = repos.len() > 1;
    let mut lines = Vec::new();
    let mut passed = true;
    let mut verification_ms = 0u64;
    let mut measured = false;
    for (root, contributors) in repos {
        let merged = contributors.len();
        let tree = if multiple_repos {
            format!("main tree {}", root.display())
        } else {
            "main tree".into()
        };
        let cmd = cmd.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            let (v, ms) = crate::worktree::with_merge_lock(&root, || {
                let started = Instant::now();
                let v = crate::worktree::run_verify(&cmd, &root, timeout);
                (v, duration_ms(started.elapsed()))
            });
            let timings = LifecycleTimings {
                postbatch_verify_ms: Some(ms),
                ..Default::default()
            };
            for dir in contributors.into_iter().flatten() {
                timings.publish(&dir, POSTBATCH_TIMING);
            }
            (v, ms)
        })
        .await;
        let (ok, detail, timing) = match result {
            Ok((v, ms)) => {
                measured = true;
                verification_ms = verification_ms.saturating_add(ms);
                (v.ok, v.detail, format!(" [{ms} ms]"))
            }
            Err(e) => (
                false,
                format!("could not complete integration check: {e}"),
                String::new(),
            ),
        };
        passed &= ok;
        let summary = if ok {
            format!("passed ({detail})")
        } else {
            format!("FAILED — changes were already merged; no rollback was performed. {detail}")
        };
        lines.push(format!(
            "integration verify on {tree} after {merged} merge(s): {summary}{timing}"
        ));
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
pub(super) async fn run_chain(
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

pub(super) async fn run_chain_steps(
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
