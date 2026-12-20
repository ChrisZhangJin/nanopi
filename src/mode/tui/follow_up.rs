use super::*;

/// Choose the next turn's text from the follow-up sources, in order.
///
/// 1. `Agent::pending_follow_ups` — a `SteerMessage::FollowUp` handled
///    inside the turn, or a steer `drain_steer_to_follow_ups` demoted.
/// 2. `follow_up_slot` — a human's line that missed its turn, noticed
///    out here in the window where the agent is out of the slot.
/// 3. the pending ledger — a manual steer the running turn never took
///    (the dock's `Queued` area). Started as a [`QueuedTurn::Chat`] so
///    the first-reply withdrawal gate applies: no echo until the reply
///    commits, Esc before that puts the text back in the editor. It
///    sits behind `follow_up_slot` on purpose: a line already queued
///    there is older, and the old `steer_or_queue` rule — once an
///    older message is queued, later ones stay behind it — is what
///    this ordering preserves.
/// 4. finished background-agent reports (`agent_reports`, then the
///    registry's own).
/// 5. a watch notice (`App::watch_notices`, one per watch, coalesced) —
///    held by the typing gate.
/// 6. `plugin_send`'s overflow — a plugin message with no live channel —
///    also held.
///
/// **The software sources go LAST, plugin after watch, and that is a
/// decision rather than an accident of writing order.** A human's
/// queued line is something the user typed and watched land; a plugin's
/// or a watch's is something software decided to spend their money on
/// (a notice is a whole turn). Putting either first would let it cut in
/// front of the person at the keyboard. A watch goes before the plugin
/// because the user declared it in their config, while the plugin
/// overflow is the generic fallback. Unlike agent reports (a job the
/// user dispatched) a watch notice is passive, so it waits for the
/// typing gate like the plugin does (docs/design/watch-sidecar.md §6.1).
///
/// Extracted purely so the ORDER is reachable from a test — the loop
/// body it came from needs a live `Term` and agent slot.
///
/// **Caller obligation, and it is load-bearing.** This CONSUMES from
/// all sources: source 4 additionally clears §2.4's rule 1 and
/// stages the turn origin. So whatever it returns must actually reach
/// `KeyAction::StartTurn`, which early-returns when
/// `app.status == Status::Streaming` — and a plugin message dropped in
/// that early return would be one the guard had already counted as
/// delivered, wedging the plugin and losing the text: `b90b27f`'s shape
/// with a stuck flag on top. Both call sites establish the
/// precondition — the ticker checks `status != Streaming && turn_task
/// .is_none()` before calling, and the turn-completion site sets
/// `status = Idle` well above. Do not add a third call site without it.
/// A watch notice follows the same rule: it is popped here (and staged
/// in `PendingNotices` for `StartTurn`), never steered into a running
/// turn.
///
/// v0.13 adds a source between the human's queued line and the
/// plugin overflow: finished background-agent reports (D-06). It reads
/// `agent_reports` (a send that `send_agent_reports_to_turn` could not
/// steer into a live turn) before a fresh `take_reports()`, so an
/// earlier failed send is delivered before a later report leapfrogs it.
/// Placed after the human sources (typed and watched land) but before
/// the plugin's, matching the plugin's existing "goes LAST" rationale.
#[cfg(test)]
pub(super) fn pick_follow_up(
    from_agent: Option<String>,
    slot: &mut std::collections::VecDeque<QueuedTurn>,
    agent_reports: &mut std::collections::VecDeque<String>,
    ledger: &crate::steer_ledger::SteerLedger,
) -> Option<QueuedTurn> {
    pick_follow_up_with_registry(
        from_agent,
        slot,
        agent_reports,
        crate::agent_registry::global().as_deref(),
        ledger,
    )
}

/// How long after the last editor key the user still counts as typing.
pub(super) const TYPING_QUIET: std::time::Duration = std::time::Duration::from_secs(3);

impl App {
    /// True while plugin messages, watch notices, scheduled tasks and `/loop`
    /// iterations must not start a turn: the editor holds a draft
    /// (chips included) or a key reached it within [`TYPING_QUIET`].
    ///
    /// **Agent reports are NOT behind this gate** (ISSUE #2): a
    /// finished background agent's report is delivered into the
    /// conversation as soon as a safe boundary comes — the idle pick,
    /// a turn's end, or a running turn's next iteration (`SteerMessage::
    /// FollowUp`) — whatever the editor holds. Starting that turn never
    /// touches the editor: the draft's text, cursor, chips and focus
    /// stay exactly as the user left them. Only the software-initiated
    /// sources above keep waiting for the user.
    pub(super) fn hold_unsolicited(&self, now: std::time::Instant) -> bool {
        !self.input.is_empty()
            || self
                .last_edit_key_at
                .is_some_and(|t| now.saturating_duration_since(t) < TYPING_QUIET)
    }
}

/// Plugin messages and watch notices waiting on the user's input to
/// finish. Agent reports are never held (see [`App::hold_unsolicited`]),
/// so they are not counted here.
pub(super) fn unsolicited_waiting(watch: &crate::watch::PendingNotices) -> usize {
    crate::plugin_send::pending_count() + watch.len()
}

/// The dock hint for [`unsolicited_waiting`] messages; `None` for zero.
pub(super) fn reports_waiting_hint(n: usize) -> Option<String> {
    (n > 0).then(|| format!("{n} message(s) waiting · send or clear input to deliver"))
}

/// [`pick_follow_up`] for the idle ticker and the turn end: with `hold`
/// set (the user is writing, [`App::hold_unsolicited`]) the watch
/// notices and the plugin overflow stay queued untouched. Agent reports are taken either
/// way, in their arrival order and after the user's own sources —
/// ISSUE #2: a draft no longer blocks their delivery.
pub(super) fn pick_follow_up_held(
    from_agent: Option<String>,
    slot: &mut std::collections::VecDeque<QueuedTurn>,
    agent_reports: &mut std::collections::VecDeque<String>,
    ledger: &crate::steer_ledger::SteerLedger,
    watch: &mut crate::watch::PendingNotices,
    hold: bool,
) -> Option<QueuedTurn> {
    pick_follow_up_with_registry_held(
        from_agent,
        slot,
        agent_reports,
        crate::agent_registry::global().as_deref(),
        ledger,
        watch,
        hold,
    )
}

/// Same as [`pick_follow_up`], but takes the registry explicitly so
/// tests are not at the mercy of the process-wide `OnceLock` (which
/// only ever accepts its FIRST caller and is shared with every other
/// test in this binary).
#[cfg(test)]
pub(super) fn pick_follow_up_with_registry(
    from_agent: Option<String>,
    slot: &mut std::collections::VecDeque<QueuedTurn>,
    agent_reports: &mut std::collections::VecDeque<String>,
    reg: Option<&crate::agent_registry::AgentRegistry>,
    ledger: &crate::steer_ledger::SteerLedger,
) -> Option<QueuedTurn> {
    pick_follow_up_with_registry_held(
        from_agent,
        slot,
        agent_reports,
        reg,
        ledger,
        &mut Default::default(),
        false,
    )
}

/// [`pick_follow_up_with_registry`] with the typing guard: `hold`
/// skips the watch notices and the plugin overflow (see
/// [`pick_follow_up_held`]).
pub(super) fn pick_follow_up_with_registry_held(
    from_agent: Option<String>,
    slot: &mut std::collections::VecDeque<QueuedTurn>,
    agent_reports: &mut std::collections::VecDeque<String>,
    reg: Option<&crate::agent_registry::AgentRegistry>,
    ledger: &crate::steer_ledger::SteerLedger,
    watch: &mut crate::watch::PendingNotices,
    hold: bool,
) -> Option<QueuedTurn> {
    from_agent
        .map(QueuedTurn::Other)
        .or_else(|| slot.pop_front())
        // The oldest waiting manual steer, as a Chat turn: the text is
        // both the prompt and the draft, so Esc before the first reply
        // hands back exactly what was typed (the delayed-echo
        // convention), and the reply commits it once.
        .or_else(|| {
            ledger.take_next().map(|text| QueuedTurn::Chat {
                draft: text.clone(),
                text,
            })
        })
        // Agent reports: never held by a draft (ISSUE #2). The outbox
        // slot (an earlier failed steer) goes before a fresh batch so
        // order is kept; each is popped/taken, so delivered once.
        .or_else(|| agent_reports.pop_front().map(QueuedTurn::Other))
        .or_else(|| reg.and_then(|r| r.take_reports()).map(QueuedTurn::Other))
        // A watch notice: software spending the user's money, so it
        // waits for the typing gate. `pop` stages the notice so the turn
        // start can print its dim line and mark the turn unattended.
        .or_else(|| {
            if hold {
                None
            } else {
                watch.pop().map(|n| QueuedTurn::Other(n.text()))
            }
        })
        // `take_pending` also stages the turn origin, which is what
        // makes §2.4's rule 2 true for a turn a plugin STARTED (as
        // opposed to one it steered). `KeyAction::StartTurn`'s
        // `plugin_send::reset_turn()` promotes it a moment later.
        .or_else(|| {
            if hold {
                None
            } else {
                crate::plugin_send::take_pending().map(|p| QueuedTurn::Other(p.text))
            }
        })
}

/// Drain the watch sidecar's events (ticker only): a notice is queued
/// (coalesced, one per watch) for the next turn boundary, everything
/// else is a dim line that never reaches the model.
pub(super) fn drain_watch_events(term: &mut Term, app: &mut App) -> Result<()> {
    let Some(rx) = app.watch_rx.as_mut() else {
        return Ok(());
    };
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    for ev in events {
        match ev {
            crate::watch::WatchEvent::Notice { .. } => {
                app.watch_notices.push(&ev);
            }
            other => dim_line(term, &other.describe())?,
        }
    }
    Ok(())
}

impl App {
    /// Start the watch sidecar for this session (TUI only; never `-p`
    /// or a worker). A no-op for an empty list.
    pub(super) fn start_watch(
        &mut self,
        configs: &[crate::config::WatchConfig],
        cwd: &std::path::Path,
    ) {
        if configs.is_empty() {
            return;
        }
        let (set, rx) = crate::watch::WatchSet::start(configs, cwd);
        self.watch = Some(set);
        self.watch_rx = Some(rx);
    }

    /// `/new`, `/resume`, fork: forget what was notified and drop the
    /// undelivered notices of the old conversation. Pending work is
    /// noticed again on the next poll.
    pub(super) fn reset_watch(&mut self) {
        if let Some(w) = self.watch.as_ref() {
            w.reset_dedup();
        }
        self.watch_notices.clear();
    }

    /// Every quit path ends here (design §12.1): kill the poll process
    /// groups and abort the tasks. Watch is not `live_work`; the "keep
    /// work on quit" choice never applies to it. Idempotent.
    pub(super) fn shutdown_watch(&mut self) {
        if let Some(w) = self.watch.take() {
            w.shutdown();
        }
        self.watch_rx = None;
        self.watch_notices.clear();
    }
}

/// One prompt out of the running request's prompt and the oldest
/// Queued prompt (todo-0.19.1 §5).
///
/// `current` is the running request's prompt ONLY when it is not in
/// the context yet (see [`force_insert`]); pass `""` when the model has
/// already seen it, and the merge carries just the queued prompt — the
/// old one is not repeated (the known duplicate of 30d1927).
///
/// The note is not decoration: a cancelled request does NOT roll back
/// tools that already ran — their results stay in the context, and
/// pretending otherwise here would send the model back into a turn
/// whose state this text misdescribes. Stating it is the honest half
/// of the "no rollback" boundary the acceptance decided on.
pub(super) fn merge_force_insert(current: &str, queued: &str) -> String {
    match current.trim().is_empty() {
        true => {
            let note = "[force-insert] The previous model request was cancelled; its prompt is already in the context above and is not repeated. Tools already executed are not rolled back — 此前工具结果保留 (their results stay in the context). The new message:";
            format!("{note}\n\n{queued}")
        }
        false => {
            let note = "[force-insert] The previous model request was cancelled before the model saw it and is merged with the message below; tools already executed are not rolled back — 此前工具结果保留 (their results stay in the context).";
            format!("{current}\n\n{note}\n\n{queued}")
        }
    }
}

/// Force-insert the oldest Queued prompt (todo-0.19.1 §5, T6).
///
/// Offered only while a cancellable model request is streaming —
/// `Streaming` without a live token is not "cancellable", and an
/// already cancelled / withdrawing turn has nothing left to merge
/// into. Takes ONLY the oldest entry (the rest keep their queue order
/// and start as ordinary turns later), merges it into one prompt,
/// queues that as the next turn (ahead of the remaining ledger
/// entries: `follow_up_slot` is picked before the ledger), and cancels
/// the running request.
///
/// Whether the running prompt joins the merge depends on whether the
/// model already has it: a chat prompt still pending its first reply
/// is withdrawn here (the gate's single claim, so it can no longer
/// commit) and IS merged; a committed chat prompt, or any non-chat
/// turn (pushed into the context at turn start), is already in the
/// context and is NOT repeated. Either way it reaches the model once.
///
/// Nothing here can touch the agent: no rollback, no replay of
/// executed tools — their results stay in the context, and the merged
/// prompt says so. Returns whether anything happened, so the caller
/// can stay silent instead of claiming a cancellation that did not.
pub(super) fn force_insert(
    app: &mut App,
    cancel: Option<&CancellationToken>,
    follow_up: &mut std::collections::VecDeque<QueuedTurn>,
    reg: Option<&crate::agent_registry::AgentRegistry>,
) -> bool {
    if app.status != Status::Streaming || app.turn_was_cancelled || app.chat_withdrawn {
        return false;
    }
    let Some(ct) = cancel else {
        return false;
    };
    if ct.is_cancelled() {
        return false;
    }
    let Some(queued) = app.steer_ledger.take_next() else {
        return false;
    };
    // The old prompt goes out merged, not back into the editor: the
    // pending window's draft would otherwise be recovered at turn end
    // and sit next to the merged resend as a duplicate.
    let not_in_context = app
        .pending_chat
        .take()
        .is_some_and(|chat| chat.gate.withdraw());
    let current = match not_in_context {
        true => app.turn_prompt.clone().unwrap_or_default(),
        false => String::new(),
    };
    follow_up.push_back(QueuedTurn::Other(merge_force_insert(&current, &queued)));
    cancel_turn(app, Some(ct), reg);
    true
}

/// D-06's streaming half: hand a finished background agent's batched
/// report to the running turn via `steer_tx`. `take_reports()` already
/// batches everything waiting into one string (`AgentRegistry`,
/// 04-01), so this never needs to merge multiple calls itself. On a
/// failed send — no turn ever ran, or the turn just ended — the text
/// is pushed back onto `agent_report_slot` rather than dropped; the
/// next idle `pick_follow_up` call finds it there first.
pub(super) fn send_agent_reports_to_turn(
    steer_tx: Option<&mpsc::Sender<SteerMessage>>,
    agent_report_slot: &mut std::collections::VecDeque<String>,
) {
    let reg = crate::agent_registry::global();
    send_agent_reports_to_turn_with_registry(steer_tx, agent_report_slot, reg.as_deref());
}

/// Same as [`send_agent_reports_to_turn`], but with an explicit
/// registry for tests (see [`pick_follow_up_with_registry`]).
pub(super) fn send_agent_reports_to_turn_with_registry(
    steer_tx: Option<&mpsc::Sender<SteerMessage>>,
    agent_report_slot: &mut std::collections::VecDeque<String>,
    reg: Option<&crate::agent_registry::AgentRegistry>,
) {
    let Some(reg) = reg else {
        return;
    };
    let Some(text) = reg.take_reports() else {
        return;
    };
    let sent = steer_tx
        .map(|tx| {
            tx.try_send(SteerMessage::FollowUp { text: text.clone() })
                .is_ok()
        })
        .unwrap_or(false);
    if !sent {
        agent_report_slot.push_front(text);
    }
}

/// Park a manual mid-stream message in the pending ledger and notify
/// the running turn.
///
/// This is the keyboard path (`KeyAction::SteerTurn`) and it never
/// echoes: the message appears in the dock's `Queued` area instead of
/// scrollback, so the console gets it exactly once — when the turn
/// actually takes it at a model-call boundary (`SteerTaken`), or when
/// the next turn starts it (`ChatCommitted`, behind the withdrawn-
/// prompt gate from the first-reply convention). Nothing here is a
/// display, and nothing here is consumption: the ledger entry stays
/// until a consumer takes it, and ↑ can take it back until then.
///
/// The marker carries the id plus a clone of the ledger, so the turn's
/// take and the user's retrieve go through the same lock and exactly
/// one of them wins. A marker that does not reach a live channel (the
/// turn ended, the channel is full) costs nothing: the entry is
/// already waiting, and the next idle pick starts it as a turn.
pub(super) fn steer_manual(app: &App, steer_tx: Option<&mpsc::Sender<SteerMessage>>, msg: String) {
    let id = app.steer_ledger.enqueue(msg);
    let delivered = steer_tx.is_some_and(|tx| {
        tx.try_send(SteerMessage::ManualSteer {
            id,
            ledger: app.steer_ledger.clone(),
        })
        .is_ok()
    });
    if !delivered {
        crate::diagnostics::emit(
            crate::diagnostics::Metric::SteerQueued,
            crate::diagnostics::Label::None,
            crate::diagnostics::Numbers {
                items: Some(1),
                follow_up_depth: Some(app.steer_ledger.len() as u64),
                ..Default::default()
            },
        );
    }
}

/// Route a mid-stream message into the running turn, or queue it as the
/// next turn if the turn ended first. The PLUGIN path (`send_user_message`)
/// and nothing else: a line the user typed goes through
/// [`steer_manual`] into the pending ledger instead, where it is
/// visible and retrievable rather than echoed.
///
/// Extracted so the plugin-command path can reach it: `handle_action`
/// is `async`, so recursing into it would need boxing, and routing a
/// plugin's `send_user_message` through `KeyAction::StartTurn` instead
/// would hit its already-streaming early return and silently drop the
/// text — the bug `SlashCmd::Skill` still has.
///
/// The send is attempted BEFORE the echo. It used to be the other way
/// around, which meant the one case that can fail — the turn ending
/// between the keypress and this dispatch, dropping the receiver —
/// printed "[steer] ..." and then discarded the text. The user saw
/// their message land and it was gone.
pub(super) async fn steer_or_queue(
    term: &mut Term,
    steer_tx: Option<&mpsc::Sender<SteerMessage>>,
    follow_up: &mut std::collections::VecDeque<QueuedTurn>,
    msg: String,
) -> Result<()> {
    // Once an older message is queued, keep later messages behind it even
    // if the agent has since freed space in the steer channel.
    let delivered = if follow_up.is_empty() {
        try_steer(steer_tx, msg).await
    } else {
        Err(msg)
    };
    match delivered {
        // Marked so it reads differently from a normal turn.
        Ok(landed) => render_user_echo(term, &format!("[steer] {landed}"))?,
        Err(missed) => {
            crate::diagnostics::emit(
                crate::diagnostics::Metric::SteerQueued,
                crate::diagnostics::Label::None,
                crate::diagnostics::Numbers {
                    items: Some(1),
                    follow_up_depth: Some(follow_up.len() as u64 + 1),
                    ..Default::default()
                },
            );
            // Full queue or nothing left to steer. Keep it for the next turn rather
            // than throwing away something the user typed — the
            // turn-completion handler starts it. Echoed as queued, not
            // as a steer, so the distinction is visible.
            render_user_echo(term, &format!("[queued] {missed}"))?;
            follow_up.push_back(QueuedTurn::Other(missed));
        }
    }
    Ok(())
}

pub(super) async fn recv_optional(
    rx: &mut Option<mpsc::Receiver<AgentEvent>>,
) -> Option<AgentEvent> {
    match rx.as_mut() {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

/// The last assistant message that has visible text; the `/copy` snapshot.
pub(super) fn last_assistant_text(ctx: &crate::agent::context::Context) -> Option<String> {
    ctx.messages.iter().rev().find_map(|m| match m {
        crate::agent::context::ContextMessage::Assistant { content } => {
            let text = content
                .iter()
                .filter_map(|b| match b {
                    crate::agent::context::AssistantBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>();
            (!text.trim().is_empty()).then_some(text)
        }
        _ => None,
    })
}

pub(super) async fn refresh_status(app: &mut App, agent: &Arc<Mutex<Option<Agent>>>) {
    let mut g = agent.lock().await;
    if let Some(a) = g.as_mut() {
        app.usage = a.usage_total.clone();
        // Labels a freshly built agent's ledger; a no-op otherwise, as
        // every in-place endpoint change goes through `swap_endpoint`.
        a.main_usage.select(&app.account_id, &a.model);
        app.endpoint_usage = a.main_usage.current().clone();
        app.context_chars = a.context.estimate_chars();
        app.turn_count = a.turn_count;
        app.cwd = a.cwd.clone();
        app.thinking = a.context.thinking;
        app.personality = a.personality;
        app.skills_cache = a.skills.clone();
        app.tools_cache = a.registry.entries();
        app.session_path = Some(a.session_path.clone());
        app.main_usage_cache = a.main_usage.by_endpoint();
        app.session_conn = Some((a.model.clone(), a.base_url.clone(), a.api_key.clone()));
        app.last_reply = last_assistant_text(&a.context);
        app.commands_cache = a.plugin_commands.clone();
        app.subscriptions_cache = a.event_subscribers.subscriptions();
        app.plugin_grants_cache = a.plugin_grants.clone();
    }
}

/// `/reload` handler: re-reads `config.toml`, `settings.toml`,
/// re-discovers skills, and — since v0.12 — stands `[[extensions]]`
/// back up from disk, then updates the live Agent in place. Mirrors
/// PI's `session.reload()` (`agent-session.ts:2602`) minus the provider
/// swap — mid-session provider swaps stay behind `/model` to avoid
/// accidentally dropping an in-flight streaming connection.
///
/// What it touches: `agent.skills`, `agent.hooks`, `agent.
/// system_base` (rebuilt via `compose_system_prompt` so newly
/// installed skills appear in `<available_skills>`, then re-derived
/// into `context.system`), and everything
/// `Agent::reload_extensions` owns — the plugin half of the registry,
/// the plugin command palette, the event subscriber table, and the
/// grant rows. It rebuilds the system BASE only: an active plugin
/// context contribution SURVIVES a reload for a plugin that is still
/// loaded and still holds `allow_context`. A contribution is not a
/// skill, and dropping one from under a working plugin would silently
/// disable its capability with no way back short of a restart.
/// `reload_extensions` DOES drop the contribution of a plugin that
/// vanished from the config or that came back without the grant, and
/// names it in the report line — see the decision list on that method.
///
/// What it does NOT touch: `agent.provider`, `agent.model`,
/// `agent.base_url`, `agent.api_key`, session state, or messages. Nor
/// any host-side plugin state: a plugin's `host-store` file, its
/// `plugin_send` loop guard, and its spent session budget all survive,
/// deliberately — see `Agent::reload_extensions`.
///
/// The three prerequisites the previous version of this comment named
/// as missing are in place, which is what made the extension half
/// possible: `ToolRegistry::unregister_plugin` (so a reload can remove
/// as well as add, and re-registering the same names does not hit
/// `register_external`'s collision refusal), `crate::wasm::generation`
/// (so an `Arc<dyn Tool>` clone already handed out cannot keep calling
/// the instance that was replaced — it refuses in-band instead), and
/// load-before-unregister ordering (so nothing waits on the bridge
/// mutex a turn may be holding: the reload never takes it). The
/// wasmtime `Store` and its epoch ticker are not leaked per reload
/// either — the ticker holds a `Weak<Engine>` and exits when the last
/// bridge `Arc` drops.
/// The `/reload` report line's extensions clause.
///
/// Pulled out as a pure function because it is where the only bug this
/// line has had actually lived, and `handle_reload` itself has no test
/// seam — `Term` is `Terminal<CrosstermBackend<Stdout>>`, not a
/// `TestBackend`.
///
/// There are two distinct reasons `ext_report` can be `None`, and they
/// need different words:
///
/// - **The agent is mid-turn.** It is MOVED OUT of the slot for the
///   duration of a turn, so a `/reload` typed while the model is
///   streaming finds it empty and reloads nothing at all — not skills,
///   not hooks, not extensions. This used to fall through to the
///   config-parse message below and report
///   "extensions unchanged (config.toml did not parse)" against a
///   perfectly valid config, sending the user to debug TOML when the
///   real answer was "wait for the turn".
/// - **`config.toml` genuinely failed to parse**, which the note
///   underneath the line spells out.
///
/// Saying "unchanged" rather than nothing keeps the habit that made the
/// extension reload possible in the first place: the line always states
/// what it did NOT do. It just has to state it truthfully.
pub(super) fn reload_extensions_clause(
    ext_report: Option<&crate::agent::build::ExtensionReloadReport>,
    agent_busy: bool,
) -> String {
    match ext_report {
        Some(r) => r.line(),
        None if agent_busy => {
            "nothing reloaded (a turn is in flight — run /reload again once it finishes)"
                .to_string()
        }
        None => "extensions unchanged (config.toml did not parse)".to_string(),
    }
}

/// Pulled out of `handle_reload` for testability (ORC-02 / WR-01):
/// `ToolRegistry::orchestrator()` is deliberately a closed list so
/// `write`/`edit` and plugin tools can never leak in. A plugin tool registered
/// straight into the LIVE registry by a `/reload` while orchestrator mode
/// is active would be callable from orchestrator mode, defeating that
/// guarantee. Apply the reload to the SAVED pre-orchestrator registry
/// instead, leaving the live restricted registry untouched, so the
/// reloaded plugin tools reappear when the user toggles orchestrator mode
/// back off.
pub(super) fn reload_extensions_guarded(
    app: &mut App,
    a: &mut Agent,
    exts: &[crate::config::ExtensionConfig],
) -> crate::agent::build::ExtensionReloadReport {
    if app.orchestrator {
        let mut saved = app
            .saved_registry
            .take()
            .unwrap_or_else(|| a.registry.clone());
        std::mem::swap(&mut a.registry, &mut saved);
        let report = a.reload_extensions(exts);
        std::mem::swap(&mut a.registry, &mut saved);
        app.saved_registry = Some(saved);
        // `reload_extensions` set `context.tools` and the plugin dispatch
        // from the registry that was swapped in (the saved one) — reset
        // both to the restricted registry that is actually live.
        a.context.tools = a.registry.all_specs();
        a.install_plugin_dispatch();
        report
    } else {
        a.reload_extensions(exts)
    }
}
