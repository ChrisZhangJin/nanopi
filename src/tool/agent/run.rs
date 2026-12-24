use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_routed_run(
    l: &Launcher,
    agent: &AgentConfig,
    task: &str,
    cwd: &Path,
    label: Option<&str>,
    name: Option<&str>,
    isolation: Option<&str>,
    role: Option<&str>,
    dispatch_plan: Option<&crate::agent::brief::DispatchPlan>,
    // Whether this dispatch may take part in idle rotation: a new, planned
    // task, not an internal one or a redo.
    rotate: bool,
) -> Result<PreparedRun, ToolOutput> {
    let reg = &*l.registry;
    let tools = agent.tools.clone().unwrap_or_default();
    let task_rating = dispatch_difficulty(dispatch_plan);
    let difficulty = task_rating.effective();
    let mut plan = None;
    let mut route_note = None;
    let mut diagnostics = crate::agent::brief::RouteDiagnostics {
        policy: Some("inherited"),
        ..Default::default()
    };
    let (mut endpoint, mut route) = if let (Some(routing), Some(parent)) =
        (&l.spec.routing, &l.spec.parent)
    {
        let additional = crate::config::project_worker_pool(cwd).map_err(soft_error)?;
        let needs = BriefNeeds::new(
            task,
            if agent.system_prompt.trim().is_empty() {
                &agent.description
            } else {
                &agent.system_prompt
            },
        );
        diagnostics.policy = Some(routing.preference.map_or("Fixed", |p| p.label()));
        // This count describes the effective roster after capability and
        // dispatch guards, not a credential probe on every account.
        let health = l
            .spec
            .health_home
            .as_deref()
            .map(crate::provider::health::snapshot);
        diagnostics.eligible = Some(
            routing
                .models
                .iter()
                .filter(|m| {
                    routing.allows(m, additional.as_ref())
                        && needs.check(m).is_ok()
                        && crate::config::disabled_model(
                            &l.spec.disabled_models,
                            &m.account,
                            &m.model,
                        )
                        .is_none()
                        && routing.gate(m).is_none()
                        && !reg.account_down(&m.account)
                        && health
                            .as_ref()
                            .is_none_or(|h| h.block(&m.account, &m.model).is_none())
                        && reg.remaining_tokens(&l.spec.budget, &m.account, &m.model) != Some(0)
                })
                .count(),
        );
        let pinned = routing.pinned(&agent.name, role, agent.model.as_deref());
        if routing.preference.is_some() && !pinned {
            let (ep, route, fallbacks) = select_profile_worker(
                l,
                routing,
                parent,
                needs,
                additional.as_ref(),
                task_rating.clone(),
                dispatch_plan.and_then(|p| p.tag()),
                &mut diagnostics,
            )?;
            plan = Some(WorkerPlan {
                spec: l.spec.clone(),
                program: l.program.clone(),
                cwd: cwd.into(),
                tools: tools.clone(),
                needs,
                fallbacks,
                attempt: 1,
            });
            (Some(ep), route)
        } else {
            let (model, mut route) = routing
                .select(
                    task_rating.clone(),
                    &agent.name,
                    role,
                    agent.model.as_deref(),
                    additional.as_ref(),
                )
                .map_err(soft_error)?;
            // User-fixed model (override, agent file, fixed default): an
            // unknown capability is used anyway and said so (design §4).
            let unknown = needs.check_pinned(model).map_err(soft_error)?;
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
                spec: l.spec.clone(),
                program: l.program.clone(),
                cwd: cwd.into(),
                tools: tools.clone(),
                needs,
                fallbacks: fallbacks
                    .into_iter()
                    .filter(|m| m.max_difficulty >= difficulty && seen.insert(m.id.as_str()))
                    .cloned()
                    .collect(),
                attempt: 1,
            };
            let selected = if let Some(block) =
                worker_block(reg, &l.spec, &model.account, &model.model)
            {
                let note = blocked_route_note(&block);
                let selected = worker.fallback(reg, &note).ok_or_else(|| {
                    soft_error(format!(
                        "Cannot start {}: {block}; no eligible fallback",
                        model.id
                    ))
                })?;
                route_note = Some(note);
                selected
            } else {
                let ep = routing
                    .endpoint(parent, model, |k| std::env::var(k).ok())
                    .map_err(soft_error)?;
                let base = match route.source.as_deref() {
                    Some("override") => "Configured override pins this model",
                    Some("agent_file") => "Agent file pins this model",
                    _ => "Configured or inherited worker default",
                };
                route.reason = Some(match unknown {
                    Some(cap) => format!("{base}; {cap} support unknown, used as pinned by user"),
                    None => base.into(),
                });
                (ep, route)
            };
            plan = Some(worker);
            (Some(selected.0), selected.1)
        }
    } else {
        let resolved = resolve_worker_model(&l.spec, agent, cwd, role, task_rating)?;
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
        let repo = isolation_root
            .clone()
            .or_else(|| crate::worktree::detect(cwd))?;
        let lease =
            crate::tool::fast_rounds::Lease::begin(&repo, check, Some(&l.registry).cloned());
        Some(if isolation_root.is_none() && tools_can_write(&tools) {
            lease.watch_tree(&dir)
        } else {
            lease
        })
    });
    let role = if agent.system_prompt.trim().is_empty() {
        (!agent.description.trim().is_empty()).then(|| agent.description.clone())
    } else {
        Some(agent.system_prompt.clone())
    };

    // The worktree path uses only the registry run id and reserved agent id.
    let worktree = match isolation_root {
        Some(root) => {
            match crate::worktree::create(&root, reg.run_id(), &id) {
                Ok(wt) => Some(wt),
                Err(e) => {
                    let reason = format!("Worktree isolation requested but creation failed; agent not dispatched: {e}");
                    ensure_report(&dir, &id, AgentState::Failed, &reason);
                    reg.record_route(&id, route, l.spec.routing.is_some());
                    reg.set_state(&id, AgentState::Failed);
                    return Err(soft_error(reason));
                }
            }
        }
        None => None,
    };
    let child_cwd = worktree.as_ref().map_or(cwd, |wt| wt.path.as_path());

    let started = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let worker_name = crate::agent::names::choose(name, &names_in_use(reg, &id));
    let write_brief = |route: &RouteRecord, diagnostics: &crate::agent::brief::RouteDiagnostics| {
        let brief = render_brief_with_meta(
            &BriefSpec {
                task: crate::personality::with_brief_strategy(
                    &crate::agent::system_prompt::with_worker_verification(
                        task,
                        l.spec.routing.as_ref().and_then(|r| r.preference),
                    ),
                    l.spec.personality,
                ),
                role: role.clone(),
                tools: tools.clone(),
                model: route.model.clone(),
                plan: dispatch_plan.cloned(),
            },
            &BriefMeta {
                id: id.clone(),
                state: "queued".to_string(),
                started: started.clone(),
                parent: reg.run_id().to_string(),
                label: label.map(str::to_string),
                name: Some(worker_name.clone()),
                worktree: worktree
                    .as_ref()
                    .map(|w| w.path.to_string_lossy().into_owned()),
                branch: worktree.as_ref().map(|w| w.branch.clone()),
                route: route.clone(),
                // The dispatch's pinned mode, recorded in the brief's
                // front matter (todo-0.19.1 #7). Absent when unset.
                personality: l.spec.personality.map(|p| p.as_str().to_string()),
            },
        );
        let brief = diagnostics.insert(&brief).unwrap_or(brief);
        // The effective difficulty of the plan; the brief
        // records it for the panel and the archive.
        let brief = match dispatch_plan {
            Some(_) => crate::agent::brief::upsert_front_matter_field(
                &brief,
                "difficulty",
                difficulty.as_str(),
            )
            .unwrap_or(brief),
            None => brief,
        };
        write_private(&dir.join("brief.md"), &brief)
    };
    // The brief is the last thing that can refuse this dispatch, so it is on
    // disk before the rotation decision counts it.
    let written = write_brief(&route, &diagnostics);
    if let (true, Some(pool), Some(ep), Some(worker)) = (
        rotate && written.is_ok(),
        diagnostics.rotation.take(),
        endpoint.as_mut(),
        plan.as_mut(),
    ) {
        let ordinary = (
            ep.clone(),
            route.clone(),
            worker.fallbacks.clone(),
            diagnostics.route_meta.clone(),
        );
        pool.commit(
            l,
            &dir.to_string_lossy(),
            difficulty,
            ep,
            &mut route,
            &mut worker.fallbacks,
            &mut diagnostics,
        );
        if route != ordinary.1 {
            if let Err(e) = write_brief(&route, &diagnostics) {
                // The ordinary brief is already in place, so run that: a
                // counted dispatch must not be refused.
                crate::note!("nanopi: debug: rotation dropped, cannot rewrite brief: {e}");
                (*ep, route, worker.fallbacks, diagnostics.route_meta) = ordinary;
            }
        }
    }
    let console_note = route_note
        .as_deref()
        .zip(endpoint.as_ref())
        .map(|(note, ep)| {
            let note = redact(note, ep);
            match l.spec.parent.as_ref() {
                Some(parent) => redact(&note, parent),
                None => note,
            }
        });
    reg.record_route_with_note(
        &id,
        route.clone(),
        l.spec.routing.is_some(),
        console_note.as_deref(),
    );
    if let Err(e) = written {
        ensure_report(
            &dir,
            &id,
            AgentState::Failed,
            &format!("cannot write brief: {e}"),
        );
        reg.set_state(&id, AgentState::Failed);
        return Err(failed_output(&format!("cannot write brief: {e}"), ""));
    }
    if let Some(meta) = &diagnostics.route_meta {
        if let Err(e) = write_private(
            &dir.join(crate::agent::brief::ROUTE_META_FILE),
            &meta.to_string(),
        ) {
            crate::note!("nanopi: debug: cannot archive dispatch routing: {e}");
        }
    }
    // Machine-readable copy of the orchestrator's plan (steps + estimate),
    // read by the worker (progress steps) and the panel (estimate vs
    // actual). Written only when a plan was supplied; never rewritten by
    // the worker, and kept across continuations (same directory).
    if let Some(dp) = dispatch_plan {
        if let Err(e) = crate::agent::brief::write_plan(&dir, dp) {
            crate::note!(
                "nanopi: debug: cannot write plan.json ({}): {e}",
                dir.display()
            );
        }
        crate::stats::rubric::record_dispatch_in_background(reg.run_id(), &id, dp);
        // todo 0.19.1 #3: persist every goal tag this dispatcher generated
        // (all goals, at dispatch time — success is not required), so the
        // `/account` tag editor can offer them later. Background,
        // best-effort; `nanopi_home()` is the store's own directory.
        let tags: Vec<String> = dp.goals.iter().filter_map(|g| g.tag.clone()).collect();
        crate::stats::outcome::record_goal_tags_in_background(
            &crate::paths::nanopi_home().unwrap_or_default(),
            tags,
        );
    }
    if let Some(run_dir) = dir.parent() {
        if let Err(e) = archive::regenerate_index(run_dir) {
            crate::note!(
                "nanopi: debug: regenerate_index({}): {e}",
                run_dir.display()
            );
        }
    }

    let mcp = McpAccess::for_tools(&tools);
    // Record original privileges and isolation for same-process continuation.
    reg.record_agent_tools(&id, tools.clone());
    reg.record_original_worktree(&id, worktree.clone());
    if let Err(e) = persist_tools(&dir, &tools, endpoint.as_ref(), &l.program) {
        // Not fatal to this run; disk adoption requires a complete record.
        crate::note!(
            "nanopi: debug: cannot write {TOOLS_RECORD} in {}: {e}",
            dir.display()
        );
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

    // Q2a: detached mid-run. The child is still working and will write its
    // own report; finalizing here (fallback report, worktree finish, state)
    // would clobber it. Reattach (Q2c) picks it up.
    if reg.is_detached(&id) {
        sg.done = true;
        sg.worktree = None;
        return out;
    }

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
pub(super) async fn attempt_loop(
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
        // A transfer that arrived while no process was running.
        if let Some(pending) = reg.take_transfer(id) {
            if hand_over(reg, id, dir, pending, endpoint, plan, notes) {
                (switched, retried, resuming) = (true, true, false);
                auto_continues = 0;
                last_failure = None;
            }
        }
        let account_limit = endpoint.as_ref().and_then(|ep| {
            policy
                .account_limits
                .get(&ep.account_id)
                .map(|&n| (ep.account_id.as_str(), n))
        });
        let frontier_limit = endpoint
            .as_ref()
            .filter(|ep| crate::models::is_frontier(&ep.model))
            .and(policy.budget.max_frontier_parallel);
        sg.clock.start(WorkerPhase::Queue);
        // A transfer must not wait for a slot on the account it leaves.
        let permits = tokio::select! {
            biased;
            _ = transfer_signal(reg, id, TransferStage::Pause) => None,
            permits = reg.acquire_worker(account_limit, frontier_limit) => Some(permits),
        };
        sg.clock.stop();
        if reg.is_closed() {
            return (
                failed_output("worker registry is shutting down", ""),
                auto_continues,
            );
        }
        let Some(permits) = permits else {
            continue;
        };
        let mut remaining = None;
        if let Some(ep) = endpoint.as_ref() {
            remaining = reg.remaining_tokens(&policy.budget, &ep.account_id, &ep.model);
            let block = if resuming {
                hard_block(reg, &policy, &ep.account_id, &ep.model)
            } else {
                worker_block(reg, &policy, &ep.account_id, &ep.model)
            };
            if let Some(block) = block {
                drop(permits);
                if continuation && !resuming {
                    if let Some(secs) = short_cooldown(reg, &policy, &ep.account_id, &ep.model) {
                        notes.push(format!(
                            "continuation waited {secs}s: original model cooling down"
                        ));
                        // Timeline: a real supervisor-side cool-down is a
                        // `retry_wait` span (design §1.2), so the strip and
                        // the reducer see the wait as planned time.
                        cooldown_wait(
                            timeline,
                            crate::agent::worker_timeline::Ids::new().with_dispatch(dispatch),
                            secs,
                        )
                        .await;
                        resuming = true;
                        continue;
                    }
                }
                let note = blocked_route_note(&block);
                if !retried {
                    if let Some((next, route)) = plan.as_mut().and_then(|p| p.fallback(reg, &note))
                    {
                        if persist_fallback_route(&dir, &route, ep).is_ok() {
                            reg.record_route(&id, route, true);
                            notes.push(note.into());
                            *endpoint = Some(next);
                            switched = true;
                            continue;
                        }
                    }
                }
                notes.push(if continuation {
                    format!("continuation not started: original route blocked ({block})")
                } else {
                    format!("worker not started: {block}; no eligible fallback")
                });
                return (
                    last_failure.unwrap_or_else(|| {
                        failed_output(&format!("worker not started: {block}"), "")
                    }),
                    auto_continues,
                );
            }
        }
        if let (Some(plan), Some(ep)) = (plan.as_ref(), endpoint.as_ref()) {
            if continuation
                || switched
                || resuming
                || effective_token_budget(policy.limits.token_budget, remaining)
                    != policy.limits.token_budget
            {
                command =
                    Some(plan.command(ep, &dir, child_cwd.unwrap_or(&plan.cwd), &id, remaining));
            }
            if let Some(warning) = plan.context_warning(ep) {
                notes.push(format!("Warning: {warning}"));
            }
        }
        if continuation {
            if !mcp.available() {
                return (
                    failed_output(
                        "continuation not started: original MCP grants are unavailable",
                        "",
                    ),
                    auto_continues,
                );
            }
            if let Some(wt) = &worktree {
                match crate::worktree::reopen(wt) {
                    Ok(reopened) => sg.worktree = Some(reopened),
                    Err(_) => {
                        return (
                            failed_output(
                                "continuation not started: original worktree no longer available",
                                "",
                            ),
                            auto_continues,
                        )
                    }
                }
            }
        }
        // A continuation reuses the directory, but its usage belongs only to
        // this process. Never carry a prior sample into an unreported attempt.
        for file in [
            crate::agent::brief::CACHE_SAMPLE_FILE,
            crate::agent::brief::CACHE_LIVE_FILE,
        ] {
            if let Err(e) = std::fs::remove_file(dir.join(file)) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    crate::note!("nanopi: cannot clear prior worker cache sample: {e}");
                }
            }
        }
        // A stopped attempt never got to remove its pause request, and nobody
        // would release the next worker from it.
        crate::tool::agent_ctl::clear_pause_markers(dir);
        let Some(mut cmd) = command.take() else {
            unreachable!("each attempt has a command")
        };
        // The child adopts this identity, so its lines land in this dispatch
        // and its `proc_exit` pairs with the `proc_start` below.
        cmd.env(crate::agent::worker_timeline::PROC_ENV, child.to_hex());
        cmd.env(
            crate::agent::worker_timeline::DISPATCH_ENV,
            dispatch.to_hex(),
        );
        reg.set_state(&id, AgentState::Running);
        // A fresh route starts a new attempt; a same-route restart after an
        // absorbed failure resumes the streak (readers clear it on success).
        let kind = if resuming {
            crate::agent::worker_events::Kind::Resume
        } else {
            crate::agent::worker_events::Kind::AttemptStart
        };
        let _ = crate::agent::worker_events::append(
            &dir,
            &crate::agent::worker_events::Event {
                diag: Default::default(),
                at: crate::util::time::now_millis(),
                kind,
                category: None,
                count: None,
                wait_secs: None,
                attempt: plan.as_ref().map(|p| p.attempt),
            },
        );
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
        let interrupt = transfer_signal(reg, id, TransferStage::Interrupt);
        let spawned = spawn_and_collect_with(cmd, timeout, interrupt, |pid| {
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
        });
        // Dropping the collect future kills the worker's process group.
        let mut out = tokio::select! {
            biased;
            out = spawned => out,
            _ = transfer_signal(reg, id, TransferStage::Kill) => {
                failed_output("worker stopped for a model transfer", "")
            }
        };
        crate::tool::agent_ctl::clear_pause_control(reg, &id, &dir);
        sg.clock.stop();
        drop(grant);
        // Q2a: a detached child reports through its own report.md; its
        // (closed) pipes say nothing, so never retry or fall back on them.
        if reg.is_detached(&id) {
            sg.child_live = false;
            return (out, auto_continues);
        }
        // Timeline: the child is gone. A failed child is `error`; a
        // successful one is `ok` (the exit code is only known as a number
        // when the envelope reports one, so it stays unknown otherwise).
        let child_outcome = if out_status(&out).is_some_and(status_is_success) {
            crate::agent::worker_timeline::Outcome::Ok
        } else {
            crate::agent::worker_timeline::Outcome::Error
        };
        timeline.proc_exit(dispatch, child, child_outcome, None);
        sg.child_live = false;
        let kind = failed_error_kind(&out).unwrap_or(ErrorKind::Other);
        if let Some(ep) = endpoint.as_ref() {
            out.content = redact(&out.content, ep);
            if out.is_error {
                // A failed child's text can echo provider URLs or tokens the
                // two literal replacements above do not know about.
                out.content = out
                    .content
                    .lines()
                    .map(crate::provider::scrub_error_text)
                    .collect::<Vec<_>>()
                    .join("\n");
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
                    if let Some(text) = meta[key].as_str() {
                        meta[key] = json!(crate::provider::scrub_error_text(&redact(text, ep)));
                    }
                }
            }
            if kind == ErrorKind::Auth
                && policy.health_home.as_deref().is_none_or(|home| {
                    crate::provider::health::snapshot(home)
                        .block(&ep.account_id, &ep.model)
                        .is_none()
                })
            {
                reg.trip_account(&ep.account_id);
                notes.push(format!(
                    "account {} circuit opened for 10 minutes",
                    ep.account_id
                ));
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
        // The handover: this attempt is not a result, whatever it returned,
        // unless the worker finished first.
        if let Some(pending) = reg.take_transfer(id) {
            if out_status(&out).is_some_and(status_is_success) {
                let _ = pending
                    .done
                    .send(Err("the agent finished before the handover".into()));
            } else if hand_over(reg, id, dir, pending, endpoint, plan, notes) {
                (switched, retried) = (true, true);
                auto_continues = 0;
                last_failure = None;
                continue;
            }
        }
        if let (Some(plan), Some(ep)) = (plan.as_mut(), endpoint.as_ref()) {
            if transient(kind)
                && auto_continues < MAX_AUTO_CONTINUES
                && replay_check(&dir, ep).is_err()
            {
                // Work already happened, so a replay elsewhere is unsafe:
                // continue the same transcript on the same model instead.
                auto_continues += 1;
                let kind_name = error_kind_name(kind);
                let label = crate::worker_routing::model_label(&ep.account_id, &ep.model);
                let brief_path = dir.join("brief.md");
                let text = format!("The previous model request failed ({kind_name}). Continue the task from where you left off; do not redo finished steps.");
                // Numbering and append happen under one brief lock hold.
                if let Err(e) = crate::agent::brief::append_next_amendment(&brief_path, &text) {
                    notes.push(format!(
                        "auto-continue skipped: cannot amend brief ({})",
                        e.kind()
                    ));
                    return (out, auto_continues);
                }
                let hinted = policy
                    .health_home
                    .as_deref()
                    .and_then(|home| {
                        crate::provider::health::snapshot(home).block(&ep.account_id, &ep.model)
                    })
                    .and_then(|b| retry_in_secs(&b));
                let secs = hinted
                    .unwrap_or(AUTO_CONTINUE_BACKOFF_SECS * u64::from(auto_continues))
                    .min(MAX_COOLDOWN_WAIT_SECS)
                    .min(timeout.as_secs());
                let note = format!("auto-continue {auto_continues}/{MAX_AUTO_CONTINUES}: provider {kind_name} on {label} → {label}");
                crate::diagnostics::emit_detail(
                    crate::diagnostics::Metric::AutoContinue,
                    crate::diagnostics::Label::None,
                    crate::diagnostics::Numbers {
                        attempt: Some(u64::from(auto_continues)),
                        items: Some(secs),
                        ..Default::default()
                    },
                    || {
                        crate::diagnostics::Detail::default()
                            .reason(&note)
                            .model(&ep.model)
                            .account(&ep.account_id)
                    },
                );
                // Best effort: telemetry never fails the worker.
                let attempt_no = plan.attempt;
                record_provider_failure(&dir, &out, kind, auto_continues, Some(attempt_no));
                let _ = crate::agent::worker_events::append(
                    &dir,
                    &crate::agent::worker_events::Event {
                        diag: Default::default(),
                        at: crate::util::time::now_millis(),
                        kind: crate::agent::worker_events::Kind::AutoContinue,
                        category: None,
                        count: Some(auto_continues),
                        wait_secs: Some(secs),
                        attempt: Some(attempt_no),
                    },
                );
                plan.attempt += 1;
                // The process is gone; stop must not target a reused pid.
                reg.clear_pid(&id);
                notes.push(if secs > 0 {
                    format!("{note} after {secs}s wait")
                } else {
                    note
                });
                last_failure = Some(out);
                // The failed child report is no longer this dispatch's final
                // report. Keep it separately so a crash on restart cannot
                // make the supervisor reuse stale state or progress.
                archive_attempt_report(&dir, "auto-continued");
                // Timeline: the continuation cooldown (design §1.2,
                // `retry_wait` in the supervisor's scope). It carries the
                // continuation it leads to, so the strip shows the real count.
                let wait = cooldown_wait(
                    timeline,
                    crate::agent::worker_timeline::Ids {
                        cont: Some(auto_continues),
                        ..Default::default()
                    }
                    .with_dispatch(dispatch),
                    secs,
                );
                tokio::select! {
                    _ = wait => {}
                    _ = transfer_signal(reg, id, TransferStage::Pause) => {}
                }
                if reg.is_closed() {
                    return (
                        failed_output("worker registry is shutting down", ""),
                        auto_continues,
                    );
                }
                resuming = true;
                continue;
            }
        }
        if retried || kind == ErrorKind::Other {
            return (out, auto_continues);
        }
        let (Some(plan), Some(ep)) = (plan.as_mut(), endpoint.as_ref()) else {
            return (out, auto_continues);
        };
        let note = format!(
            "fallback: provider {} on {}",
            error_kind_name(kind),
            crate::worker_routing::model_label(&ep.account_id, &ep.model)
        );
        let Some((next, route)) = plan.fallback(reg, &note) else {
            return (out, auto_continues);
        };
        if let Some(wt) = worktree.clone() {
            let unchanged = tokio::task::spawn_blocking(move || crate::worktree::unchanged(&wt))
                .await
                .unwrap_or(false);
            if !unchanged {
                notes.push(
                    "fallback skipped: worktree changed or could not be verified clean".into(),
                );
                return (out, auto_continues);
            }
        }
        if let Err(reason) = replay_check(&dir, ep) {
            notes.push(format!("fallback skipped: {reason}"));
            return (out, auto_continues);
        }
        if let Err(e) = archive_first_attempt(&dir, &route, ep) {
            notes.push(format!(
                "fallback skipped: unable to preserve first attempt ({})",
                e.kind()
            ));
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
/// `metadata.status` of a child envelope, if it reports one.
pub(super) fn out_status(out: &ToolOutput) -> Option<&str> {
    out.metadata
        .as_ref()
        .and_then(|m| m.get("status"))
        .and_then(|v| v.as_str())
}

/// Terminal statuses that count as a successful run (timeline `ok`,
/// non-failed agent state).
pub(super) fn status_is_success(status: &str) -> bool {
    matches!(status, "completed" | "limit_reached")
}

/// The failure kind of a child envelope whose status is `failed`; `None`
/// when the run did not fail or the kind is missing/unknown.
pub(super) fn failed_error_kind(out: &ToolOutput) -> Option<ErrorKind> {
    if out_status(out) != Some("failed") {
        return None;
    }
    out.metadata
        .as_ref()
        .and_then(|m| serde_json::from_value::<ErrorKind>(m["error_kind"].clone()).ok())
}

/// Record a transient provider failure in `worker_events`. Best effort:
/// telemetry never fails the worker. Only a fixed category is recorded,
/// never the provider's text.
pub(super) fn record_provider_failure(
    dir: &Path,
    out: &ToolOutput,
    kind: ErrorKind,
    count: u32,
    attempt: Option<u32>,
) {
    let _ = crate::agent::worker_events::append(
        dir,
        &crate::agent::worker_events::Event {
            diag: failure_diag(out),
            at: crate::util::time::now_millis(),
            kind: crate::agent::worker_events::Kind::ProviderFailure,
            category: Some(crate::agent::worker_events::sanitize_category(
                &transient_category(kind),
            )),
            count: Some(count),
            wait_secs: None,
            attempt,
        },
    );
}

/// A supervisor-side planned wait of `secs`, shown as a `retry_wait` span
/// (design §1.2) so the strip and the reducer see it as planned time.
pub(super) async fn cooldown_wait(
    timeline: &crate::agent::worker_timeline::TimelineWriter,
    ids: crate::agent::worker_timeline::Ids,
    secs: u64,
) {
    let cooldown = timeline.span(crate::agent::worker_timeline::Phase::RetryWait, ids, None);
    tokio::time::sleep(WAIT_UNIT * u32::try_from(secs).unwrap_or(u32::MAX)).await;
    cooldown.end(
        crate::agent::worker_timeline::Outcome::Ok,
        crate::agent::worker_timeline::Fields::wait(secs.saturating_mul(1000)),
    );
}

pub(super) async fn finalize_run(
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
    if let Some(kind) = failed_error_kind(&out) {
        if transient(kind) {
            record_provider_failure(
                dir,
                &out,
                kind,
                auto_continues,
                plan.as_ref().map(|p| p.attempt),
            );
        }
    }
    if out_status(&out) == Some("completed") && auto_continues > 0 {
        let _ = crate::agent::worker_events::append(
            &dir,
            &crate::agent::worker_events::Event {
                diag: Default::default(),
                at: crate::util::time::now_millis(),
                kind: crate::agent::worker_events::Kind::Recovered,
                category: None,
                count: Some(auto_continues),
                wait_secs: None,
                attempt: plan.as_ref().map(|p| p.attempt),
            },
        );
    }

    let kind = failed_error_kind(&out);
    let status = out_status(&out).unwrap_or("failed").to_string();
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
    let hint = failure_hint(id, dir, &status, kind, endpoint.as_ref());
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
            (
                finish_worktree_and_record(&dir2, &id2, &wt, &merge, round.as_ref(), dispatch),
                round,
            )
        })
        .await
        {
            sg.round = round;
            worktree_outcome = Some(outcome);
            timings.merge_ms = worktree_timings.merge_ms;
            timings.premerge_verify_ms = worktree_timings.premerge_verify_ms;
        }
    }

    let report = dir.join("report.md");
    if let Ok(text) = std::fs::read_to_string(&report) {
        let text = endpoint
            .as_ref()
            .map_or_else(|| text.clone(), |ep| redact(&text, ep));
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
    // Added to the file only now, so the result text built above and the
    // note below carry the hint once between them.
    if let Some(hint) = hint {
        if let Ok(text) = std::fs::read_to_string(&report) {
            if let Err(e) = write_private(&report, &format!("{text}\n\n{hint}\n")) {
                crate::note!("nanopi: debug: cannot add the failure hint: {e}");
            }
        }
        notes.push(hint);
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
    if let Some(o @ crate::worktree::WorktreeOutcome::VerifyFailed { branch, .. }) =
        &worktree_outcome
    {
        notes.push(format!(
            "verify_failed: {branch} was NOT merged ({})",
            o.key()
        ));
    }
    if !notes.is_empty() {
        out.content = format!("{}\n\n{}", notes.join("\n"), out.content);
        if let Some(m) = out.metadata.as_mut() {
            m["route_notes"] = json!(notes);
        }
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
    if let Some(r) = &prepared.route_meta {
        metadata["route"] = r.clone();
    }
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
    cancelled_call_note_with(
        tool,
        agent_registry::global().is_some_and(|r| r.detach_foreground()),
    )
}

pub(super) fn cancelled_call_note_with(tool: &str, detached: bool) -> String {
    if detached && tool.eq_ignore_ascii_case("agent") {
        "[cancelled by user before the tool returned. The agents it dispatched were NOT stopped: \
         they keep running, and each report is added to the conversation when it finishes. \
         list_agents shows them; do not dispatch them again.]"
            .to_string()
    } else {
        "[cancelled by user before tool completed]".to_string()
    }
}
