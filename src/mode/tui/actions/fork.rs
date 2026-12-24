use crate::mode::theme::SECTION;
use crate::mode::tui::*;

/// Forking a session and picking / finishing a summary.
pub(in crate::mode::tui) async fn fork_summary_actions(
    action: KeyAction,
    app: &mut App,
    term: &mut Term,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) -> Result<()> {
    match action {
        KeyAction::OpenForkPicker => {
            // Tree-aware picker: walk the parent_id chain upward from
            // the current session, then render as a depth-first tree
            // (matches PI's Session Tree — see img/pi_fork_tree.jpg).
            //
            // Example: root [A, B, C, D] with a child fork [A, B, B1, B2]
            // renders as
            //     A, B, B1, B2, C, D
            // — at the divergence point (index 2 in root, since A+B
            // are the shared prefix), we descend into the child's
            // "new tail" first (B1, B2), then pop back to the parent
            // and continue with C, D. This is DFS on a nested-branch
            // tree; each session's items are indented by depth so
            // users see which branch a message is on.
            let session_path = {
                let g = agent_slot.lock().await;
                g.as_ref().map(|a| a.session_path.clone())
            };
            let Some(session_path) = session_path else {
                return Ok(());
            };

            // PI-parity: the picker lists user messages from THIS session
            // only. To fork off an ancestor, `/resume` it first, then
            // `/fork`. See `packages/coding-agent/src/modes/interactive/
            // components/user-message-selector.ts` — PI has no cross-
            // session tree either.
            let entries = match session::read_session(&session_path) {
                Ok((_, e)) => e,
                Err(_) => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            "[fork: could not read current session]",
                            Style::default().fg(Color::Red),
                        )]),
                    )?;
                    return Ok(());
                }
            };
            let rows = session::tree_items(&entries);
            let user_rows: Vec<&session::TreeRow> =
                rows.iter().filter(|r| r.role == "user").collect();
            if user_rows.is_empty() {
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        "[fork: no user messages in this session yet]",
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    )]),
                )?;
                return Ok(());
            }
            let total = user_rows.len();
            let items: Vec<MenuItem<(PathBuf, usize)>> = user_rows
                .iter()
                .enumerate()
                .map(|(i, row)| {
                    MenuItem::new(
                        row.preview.clone(),
                        format!("Message {} of {}", i + 1, total),
                        (session_path.clone(), row.entry_index),
                    )
                })
                .collect();
            app.fork_picker = Some(MenuState::new(items));
        }
        KeyAction::ForkChosen(source_path, target_idx) => {
            // Since the picker only surfaces the current session,
            // `source_path` is always the active session and the cut-off
            // is the tail from target_idx onward. prefill = the target
            // user message's text (all picker items are user rows now).
            let src_entries = match session::read_session(&source_path) {
                Ok((_, e)) => e,
                Err(e) => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("[fork read failed: {e}]"),
                            Style::default().fg(Color::Red),
                        )]),
                    )?;
                    return Ok(());
                }
            };
            let prefill = src_entries.get(target_idx).and_then(|e| match e {
                session::SessionEntry::Message { role, content, .. } if role == "user" => {
                    Some(content.clone())
                }
                _ => None,
            });
            let cut_off = if target_idx < src_entries.len() {
                src_entries[target_idx..].to_vec()
            } else {
                Vec::new()
            };
            let pending = PendingFork {
                source_path,
                target_entry_idx: target_idx,
                prefill,
                cut_off,
            };
            if !pending.cut_off.is_empty() {
                app.pending_fork = Some(pending);
                app.summary_prompt = Some(MenuState::new(vec![
                    MenuItem::new(
                        "No summary".to_string(),
                        "Fork without summarizing the abandoned tail".to_string(),
                        SummaryChoice::NoSummary,
                    ),
                    MenuItem::new(
                        "Summarize".to_string(),
                        "Have the model summarize the cut-off tail (default prompt)".to_string(),
                        SummaryChoice::DefaultSummary,
                    ),
                    MenuItem::new(
                        "Summarize with custom prompt".to_string(),
                        "Type your own instructions, then Enter".to_string(),
                        SummaryChoice::CustomSummary,
                    ),
                ]));
            } else {
                execute_fork(pending, None, app, term, agent_slot).await?;
            }
        }
        KeyAction::SummaryChosen(choice) => {
            let Some(pending) = app.pending_fork.take() else {
                return Ok(());
            };
            match choice {
                SummaryChoice::NoSummary => {
                    execute_fork(pending, None, app, term, agent_slot).await?;
                }
                SummaryChoice::DefaultSummary => {
                    spawn_summarize_task(app, agent_slot, pending, None).await;
                }
                SummaryChoice::CustomSummary => {
                    // Stash again; wait for the next TextBuffer Submit
                    // to arrive as RunCustomSummary(text).
                    app.pending_fork = Some(pending);
                    app.capture = CaptureMode::CustomSummary;
                    app.status_note = Some("custom summarize prompt — Enter to submit".into());
                }
            }
        }
        KeyAction::RunCustomSummary(text) => {
            let Some(pending) = app.pending_fork.take() else {
                app.status_note = None;
                return Ok(());
            };
            app.status_note = None;
            spawn_summarize_task(app, agent_slot, pending, Some(text)).await;
        }
        KeyAction::SummaryFinished(outcome) => {
            app.status_note = None;
            match outcome {
                SummarizeOutcome::Ok { summary, fork } => {
                    execute_fork(fork, summary, app, term, agent_slot).await?;
                }
                SummarizeOutcome::Err { error, fork } => {
                    insert_line(
                        term,
                        Line::from(vec![Span::styled(
                            format!("[summarize error: {error} — forking without summary]"),
                            Style::default().fg(Color::Yellow),
                        )]),
                    )?;
                    execute_fork(fork, None, app, term, agent_slot).await?;
                }
            }
        }
        KeyAction::CancelPendingFork => {
            app.pending_fork = None;
            app.capture = CaptureMode::None;
            app.status_note = None;
        }
        _ => {}
    }
    Ok(())
}

/// Swap the live Agent for `new_agent`, firing the session-lifecycle
/// hooks in between (spec §2.2c). Used at all four agent-swap sites
/// (`/new`, `/resume`, `/import`, fork).
///
/// Order is load-bearing: `session_shutdown` MUST fire on the OUTGOING
/// agent, still installed in the slot, before the slot is swapped —
/// one line late (swap first, fire second) and the shutdown payload
/// would carry the incoming session's id instead of the outgoing one,
/// silently misattributing the teardown to the wrong session for any
/// audit or cleanup hook. `session_start` then fires on the
/// newly-installed incoming agent. Holding the mutex guard across both
/// `await`s is correct here: this all runs on one task, and the hook
/// subprocess has no path back into `agent_slot`.
pub(in crate::mode::tui) async fn swap_agent_with_reason(
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    incoming_agent: Agent,
    reason: &str,
) {
    let mut g = agent_slot.lock().await;
    if let Some(outgoing) = g.as_ref() {
        outgoing.fire_session_shutdown(reason).await;
    }
    g.replace(incoming_agent);
    // Every caller moves to another conversation, so what jobs were told
    // to do on completion no longer applies (a fork included: it is a new
    // session, and going back to the source does not revive it).
    if let Some(jobs) = crate::tool::job::JobManager::shared_peeked() {
        jobs.end_conversation();
    }
    if let Some(incoming) = g.as_ref() {
        incoming.fire_session_start(reason).await;
    }
}

/// Finalize a fork: create the new session file, optionally append a
/// BranchSummary entry with the LLM-generated text, load it as the
/// active Agent (transplanting provider / permission / hooks from the
/// old Agent), then update the App's session id + prefill.
pub(in crate::mode::tui) async fn execute_fork(
    fork: PendingFork,
    summary: Option<String>,
    app: &mut App,
    term: &mut Term,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) -> Result<()> {
    end_goal_and_loop(term, app, "forked")?;
    let (cwd, model, base_url, api_key, permission, hooks) = {
        let g = agent_slot.lock().await;
        let a = match g.as_ref() {
            Some(a) => a,
            None => return Ok(()),
        };
        (
            a.cwd.clone(),
            a.model.clone(),
            a.base_url.clone(),
            a.api_key.clone(),
            a.permission.clone(),
            a.hooks.clone(),
        )
    };

    let (new_path, new_header, _fresh_prefill) =
        match session::fork_session_at(&cwd, &fork.source_path, fork.target_entry_idx) {
            Ok(t) => t,
            Err(e) => {
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        format!("[fork failed: {e}]"),
                        Style::default().fg(Color::Red),
                    )]),
                )?;
                return Ok(());
            }
        };

    // Persist the summary as a BranchSummary session entry BEFORE
    // loading — that way load_session replays it as part of context.
    if let Some(text) = summary.as_ref().filter(|s| !s.is_empty()) {
        let _ = session::append_entry(
            &new_path,
            &session::SessionEntry::BranchSummary {
                timestamp: crate::util::time::now_iso8601(),
                summary: text.clone(),
            },
        );
    }

    let _ = session::set_active_session(&cwd, &new_path);

    let mut new_agent = match Agent::load_session(&new_path, &cwd) {
        Ok(a) => a,
        Err(e) => {
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    format!("[fork load failed: {e}]"),
                    Style::default().fg(Color::Red),
                )]),
            )?;
            return Ok(());
        }
    };
    let provider = session_provider(app, &base_url, &api_key, &model);
    let registry = rebuild_registry(app);
    new_agent.context.tools = registry.all_specs();
    let diags = new_agent.hydrate_resumed(
        provider,
        registry,
        permission,
        hooks,
        model.clone(),
        base_url,
        api_key,
        app.skill_load.clone(),
        app.no_context_files,
        app.prompt_overrides.clone(),
        &app.extensions,
    );
    crate::agent::build::print_skill_diagnostics(&diags);
    if app.orchestrator {
        app.saved_registry = None;
        apply_orchestrator_mode(app, &mut new_agent, true);
    }
    // todo-0.19.1 #7: the fork copied any PersonalityChange entries,
    // so `load_session` replayed them into the fork agent's value.
    if new_agent.system_base.is_some() {
        let base = new_agent.system_base.clone().expect("checked above");
        new_agent.set_system_base(append_personality_to_base(&base, new_agent.personality));
    }
    app.personality = new_agent.personality;
    let new_session_id = new_header.id;

    // The fork carries the source's replayed mode; dispatches from the
    // fork must pin THAT value, not the live session's.
    let forked_personality = new_agent.personality;
    crate::tool::agent::update_launch_spec(|spec| spec.personality = forked_personality);
    swap_agent_with_reason(agent_slot, new_agent, "fork").await;

    app.model_probe = None;
    app.session_id = new_session_id.to_string();
    app.trace = session::read_session(&new_path)
        .map(|(_, e)| Trace::from_entries(&e))
        .unwrap_or_default();
    refresh_status(app, agent_slot).await;
    start_resume_compact(app, agent_slot);
    app.input.clear();
    if let Some(text) = fork.prefill.as_ref().filter(|s| !s.is_empty()) {
        app.input.insert_str(text);
    }

    let short = &new_session_id.to_string()[..8];
    let summary_note = if summary.is_some() {
        " · with summary"
    } else {
        ""
    };
    insert_line(
        term,
        Line::from(vec![Span::styled(
            format!(
                "[forked at entry {} → new session {}{}]",
                fork.target_entry_idx, short, summary_note
            ),
            Style::default().fg(SECTION).add_modifier(Modifier::ITALIC),
        )]),
    )?;
    Ok(())
}

/// Spawn the async summarization task and stash its handle on `app`.
/// The main loop's tick polls `summarize_task.is_finished()` to pick
/// up the result and dispatch `SummaryFinished`. A fresh
/// OpenAiProvider is built for the task (the Agent's provider is
/// `Box<dyn Provider>` which isn't Send-safe to share out).
pub(in crate::mode::tui) async fn spawn_summarize_task(
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
    pending: PendingFork,
    custom: Option<String>,
) {
    let (model, base_url, api_key) = {
        let g = agent_slot.lock().await;
        match g.as_ref() {
            Some(a) => (a.model.clone(), a.base_url.clone(), a.api_key.clone()),
            None => return,
        }
    };
    let provider = session_provider(app, &base_url, &api_key, &model);
    let cut_off = pending.cut_off.clone();
    let task = tokio::spawn(async move {
        match crate::agent::branch_summary::summarize_branch(
            &cut_off,
            custom.as_deref(),
            provider.as_ref(),
        )
        .await
        {
            Ok(summary) => SummarizeOutcome::Ok {
                summary,
                fork: pending,
            },
            Err(error) => SummarizeOutcome::Err {
                error,
                fork: pending,
            },
        }
    });
    app.status_note = Some("summarizing branch…".into());
    app.summarize_task = Some(task);
}
