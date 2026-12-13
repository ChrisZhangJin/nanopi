use super::*;

/// Upper bound on how many events one plugin may request via
/// `list-events`. There are only 11 lifecycle events total
/// (`crate::agent::hook::EVENT_NAMES`), so this is generous headroom,
/// not a meaningful limit — it exists to reject a plugin returning
/// obvious garbage rather than to police a legitimate use.
pub(super) const MAX_EVENTS_PER_PLUGIN: usize = 32;

pub(super) fn parse_event_requests(json: &str) -> Result<Vec<String>, String> {
    let wire: Vec<String> = serde_json::from_str(json)
        .map_err(|e| format!("list-events returned invalid JSON: {e} (got {json:?})"))?;
    if wire.len() > MAX_EVENTS_PER_PLUGIN {
        return Err(format!(
            "list-events returned {} events, more than the {MAX_EVENTS_PER_PLUGIN} allowed",
            wire.len()
        ));
    }
    Ok(wire)
}

/// What `list-tools` returns, before conversion to `ToolSpec`.
#[derive(Debug, Deserialize)]
pub(super) struct WireToolSpec {
    name: String,
    description: String,
    /// JSON Schema object for the tool's parameters.
    parameters: serde_json::Value,
}

/// What `execute-tool` returns.
#[derive(Debug, Deserialize)]
pub(super) struct WireToolOutput {
    pub(super) content: String,
    #[serde(default)]
    pub(super) is_error: bool,
}

/// What `list-commands` returns, before conversion to `CommandSpec`.
#[derive(Debug, Deserialize)]
pub(super) struct WireCommandSpec {
    name: String,
    description: String,
}

/// What `execute-command` returns.
///
/// Externally tagged, so the payload must be a one-key object. An
/// unknown key matches no variant and a second key is trailing data —
/// both land as "invalid JSON", which is the intent: the action shape
/// is closed, not extensible by a plugin guessing.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum WireCommandAction {
    Print(String),
    SendUserMessage(String),
    Error(String),
}

/// Upper bound on how many commands one plugin may add to the palette.
/// Not a security control — a 500-row palette is simply unusable.
pub(super) const MAX_COMMANDS_PER_PLUGIN: usize = 64;
/// Matches `resources::MAX_DESCRIPTION_LENGTH`; the palette truncates
/// for display anyway, this just stops a plugin parking a novel in
/// memory for the session.
pub(super) const MAX_COMMAND_DESCRIPTION: usize = 1024;
/// Cap on a single action payload. A plugin returning 10 MB of `print`
/// would otherwise be rendered into scrollback a line at a time.
///
/// `pub` because `host-notify` writes to the same scrollback and so has
/// the same ceiling — shared rather than a second `64 * 1024` that can
/// drift from this one.
pub const MAX_ACTION_PAYLOAD: usize = 64 * 1024;

pub(super) fn parse_command_specs(json: &str) -> Result<Vec<crate::command::CommandSpec>, String> {
    let wire: Vec<WireCommandSpec> = serde_json::from_str(json)
        .map_err(|e| format!("list-commands returned invalid JSON: {e} (got {json:?})"))?;
    if wire.len() > MAX_COMMANDS_PER_PLUGIN {
        return Err(format!(
            "list-commands returned {} commands, more than the {MAX_COMMANDS_PER_PLUGIN} allowed",
            wire.len()
        ));
    }
    Ok(wire
        .into_iter()
        .map(|w| crate::command::CommandSpec {
            name: w.name,
            description: truncate_chars(w.description, MAX_COMMAND_DESCRIPTION),
        })
        .collect())
}

/// Truncate on a char boundary, appending an ellipsis when cut.
pub(super) fn truncate_chars(s: String, max: usize) -> String {
    if s.chars().count() <= max {
        return s;
    }
    crate::util::text::clip(&s, max)
}

pub(super) fn parse_tool_specs(json: &str) -> Result<Vec<ToolSpec>, String> {
    let wire: Vec<WireToolSpec> = serde_json::from_str(json)
        .map_err(|e| format!("list-tools returned invalid JSON: {e} (got {json:?})"))?;
    Ok(wire
        .into_iter()
        .map(|w| ToolSpec {
            name: w.name,
            description: w.description,
            parameters: w.parameters,
        })
        .collect())
}

pub(super) type ExecuteFunc = wasmtime::component::TypedFunc<(String, String), (String,)>;
/// Same signature as `ExecuteFunc`, deliberately a distinct alias:
/// tools and commands are separate namespaces and the two handles must
/// never be swapped.
pub(super) type CommandFunc = wasmtime::component::TypedFunc<(String, String), (String,)>;
/// Same signature again, distinct alias for the same reason as
/// `CommandFunc`: events are a third namespace, and the handle must
/// never be swapped with the other two.
pub(super) type EventFunc = wasmtime::component::TypedFunc<(String, String), (String,)>;

pub(super) struct BridgeInner {
    pub(super) store: Store<PluginState>,
    pub(super) execute: ExecuteFunc,
    /// `None` when the component exports no `execute-command`.
    pub(super) execute_command: Option<CommandFunc>,
    /// `None` when the component exports no `handle-event`, or exports
    /// `list-events` returning an empty list.
    pub(super) handle_event: Option<EventFunc>,
}

pub(super) struct ComponentBridge {
    /// Who this bridge belongs to, and WHICH instance of them it is.
    ///
    /// Duplicated from `rebuild` on purpose: every entry path below
    /// consults them before taking the lock, and reaching through
    /// `rebuild` — the trap-recovery ingredients — to answer "am I still
    /// the live instance" would read as if the two were related. See
    /// `crate::wasm::generation`.
    pub(super) plugin_name: Arc<str>,
    pub(super) instance_id: u64,
    pub(super) specs: Vec<ToolSpec>,
    /// Fixed at load. Never re-read — see `PluginRebuild::build`.
    pub(super) command_specs: Vec<crate::command::CommandSpec>,
    /// Copied off the engine so `execute_tool` can re-arm the deadline
    /// without reaching back for it.
    pub(super) budget_ticks: u64,
    /// Granted ∩ requested, fixed at load — see the comment at the
    /// `list-events` call site in `PluginEngine::load`. Never re-read
    /// from the guest after load; a plugin cannot expand its own grant
    /// mid-session.
    pub(super) event_subscriptions: Vec<String>,
    /// Requested \ granted, kept only for the load-time report.
    pub(super) unsatisfied_event_requests: Vec<String>,
    /// Guest budget for one `handle-event` call, in epoch ticks. Smaller
    /// than `budget_ticks` — see `EVENT_EPOCH_BUDGET_TICKS`.
    pub(super) event_budget_ticks: u64,
    /// Deliveries skipped because the plugin was still busy with a
    /// previous call (`try_lock` returned `WouldBlock`). Never resets
    /// for the life of the bridge.
    pub(super) dropped_events: AtomicU64,
    /// Everything needed to stand a fresh instance back up after a
    /// trap. A trapped component instance cannot be re-entered — every
    /// later call returns "cannot enter component instance" — so
    /// without this one bad call bricks the plugin for the rest of the
    /// session, which is the opposite of what the mutex-poison recovery
    /// below claims to guarantee.
    pub(super) rebuild: PluginRebuild,
    pub(super) inner: Mutex<BridgeInner>,
}

/// The ingredients for re-instantiating a plugin after a trap.
pub(super) struct PluginRebuild {
    pub(super) engine: Engine,
    pub(super) component: Component,
    pub(super) linker: Linker<PluginState>,
    pub(super) url_allowlist: Vec<String>,
    pub(super) cwd: PathBuf,
    pub(super) allow_fs: bool,
    pub(super) allow_network: bool,
    pub(super) allow_store: bool,
    pub(super) allow_context: bool,
    pub(super) allow_tools: Vec<String>,
    pub(super) allow_send_message: bool,
    /// Shared with the live `PluginState`, deliberately. Host-side
    /// plugin state must survive a trap; guest memory must not.
    pub(super) store: Arc<crate::wasm::store::PluginStore>,
    pub(super) plugin_name: Arc<str>,
}

impl PluginRebuild {
    /// Fresh store + instance + export handles, for recovering from a
    /// trap. Similar to the tail of `PluginEngine::load` but
    /// deliberately does LESS: it never re-calls `list-commands`.
    ///
    /// Two reasons. A plugin must not be able to change its command set
    /// mid-session — that would slip past the collision check the
    /// registry already ran — and the recovery path should spend as
    /// little of the guest's epoch budget as possible, since the whole
    /// point is getting back to a usable instance.
    pub(super) fn build(&self, budget_ticks: u64) -> Result<BridgeInner, String> {
        let mut store = Store::new(
            &self.engine,
            PluginState {
                url_allowlist: self.url_allowlist.clone(),
                cwd: self.cwd.clone(),
                allow_fs: self.allow_fs,
                allow_network: self.allow_network,
                // EVERY gate has to be repeated here. Setting one in
                // `PluginEngine::load` and forgetting it here is the
                // failure mode the `execute_command` comment below
                // already warns about: the capability works until the
                // plugin's first trap and then silently dies, because
                // `reset` replaces the whole `PluginState`.
                allow_store: self.allow_store,
                // The contribution itself lives in the process-wide
                // registry and survives regardless; THIS is the half
                // that would go missing — the plugin would keep its
                // contribution but lose the right to change it, which
                // is the silent post-trap death this comment warns
                // about.
                allow_context: self.allow_context,
                // Same trap: the grant is the whole capability, so a
                // rebuild that dropped it would leave the plugin
                // loaded, advertised, and unable to call anything —
                // the silent post-trap death this comment warns about.
                allow_tools: self.allow_tools.clone(),
                // And the sharpest one. The loop-guard state is
                // process-wide and keyed by name, so it survives a trap
                // regardless — including the plugin's spent session
                // budget, which is the point: trapping must not be a
                // way to reset the cap. What would go missing is the
                // GRANT, leaving a plugin that could speak before its
                // first trap and is mute after it, with no diagnosis.
                allow_send_message: self.allow_send_message,
                store: self.store.clone(),
                plugin_name: self.plugin_name.clone(),
            },
        );
        store.set_epoch_deadline(budget_ticks);
        let instance = self
            .linker
            .instantiate(&mut store, &self.component)
            .map_err(|e| format!("re-instantiate failed: {e}"))?;
        let execute = instance
            .get_typed_func::<(String, String), (String,)>(&mut store, "execute-tool")
            .map_err(|e| format!("re-resolve execute-tool failed: {e}"))?;
        // `.ok()`, not `?`: a tool-only component must still recover
        // from a trap. Forgetting this line degrades silently — after
        // any trap every command would report "no longer exports
        // execute-command" while the palette kept advertising it.
        let execute_command = instance
            .get_typed_func::<(String, String), (String,)>(&mut store, "execute-command")
            .ok();
        // `.ok()` again, and NOT re-calling `list-events`, for the same
        // two reasons as `execute_command` above: a plugin must not be
        // able to change its subscription set mid-session, and recovery
        // should spend as little epoch budget as possible.
        let handle_event = instance
            .get_typed_func::<(String, String), (String,)>(&mut store, "handle-event")
            .ok();
        Ok(BridgeInner {
            store,
            execute,
            execute_command,
            handle_event,
        })
    }
}

impl ComponentBridge {
    /// `None` while this bridge is the live instance of its plugin;
    /// `Some(refusal)` once `/reload` has replaced it.
    ///
    /// The refusal is a plain string because every caller turns it into
    /// the in-band `error: …` the house rule requires (invariant 3):
    /// `execute_tool`'s `Err` becomes `plugin error: …` with
    /// `is_error = true`, and the command path renders it the same way.
    /// Refusing rather than executing is the point — a stale bridge
    /// still WORKS, and that is precisely the failure: it would run the
    /// replaced instance and let the result be read as the new
    /// plugin's.
    fn staleness(&self) -> Option<String> {
        if crate::wasm::generation::is_live(&self.plugin_name, self.instance_id) {
            return None;
        }
        Some(format!(
            "plugin {:?} was replaced by /reload — this call was refused rather \
             than run against the instance it was loaded from. Call it again to \
             reach the reloaded plugin.",
            &*self.plugin_name
        ))
    }

    /// The same refusal for a call that had already ENTERED the guest
    /// when the reload landed.
    ///
    /// Separate wording because the honest thing to say is different: it
    /// ran. The result is discarded — attributing it to the plugin now
    /// loaded would be the silent lie this whole mechanism exists to
    /// prevent — but any side effects it had (a written file, an HTTP
    /// request, a store key) already happened, and the user has to be
    /// told that rather than left to assume nothing did.
    fn staleness_after_running(&self) -> Option<String> {
        if crate::wasm::generation::is_live(&self.plugin_name, self.instance_id) {
            return None;
        }
        Some(format!(
            "plugin {:?} was replaced by /reload WHILE this call was running. The \
             result is discarded rather than reported as the reloaded plugin's, \
             but any side effects the call already had stand. Call it again to \
             reach the reloaded plugin.",
            &*self.plugin_name
        ))
    }

    /// Swap in a fresh store + instance after a trap, so the next call
    /// starts clean. On failure the old, unusable instance is left in
    /// place — the next call then reports the original trap style of
    /// error rather than panicking, which is the safe direction.
    fn reset(inner: &mut BridgeInner, rebuild: &PluginRebuild, budget_ticks: u64) {
        match rebuild.build(budget_ticks) {
            Ok(fresh) => *inner = fresh,
            Err(e) => crate::note!("nanopi: could not recover plugin after trap: {e}"),
        }
    }
}

impl WasmExecuteBridge for ComponentBridge {
    fn instance_id(&self) -> u64 {
        self.instance_id
    }

    fn execute_tool(&self, name: &str, args_json: &str) -> Result<ToolOutput, String> {
        // BEFORE the export check and before the lock. A replaced
        // instance has no business answering questions about its tool
        // list either — its answer describes code that is gone — and
        // checking first means a reload never has to wait behind a
        // stale bridge's mutex.
        if let Some(refusal) = self.staleness() {
            return Err(refusal);
        }
        if !self.specs.iter().any(|s| s.name == name) {
            return Err(format!("plugin does not export tool {name:?}"));
        }
        // A panicking plugin call poisons the mutex. Recover rather
        // than propagating — one bad call should not brick every
        // later call to this plugin.
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let inner = &mut *guard;
        // Re-arm the hang breaker. Required per call: the deadline is
        // relative to the epoch at the time it is set, so a store armed
        // once at load would be long past its deadline by the first
        // call. A plugin that blows the budget traps, and the trap is
        // reported to the model as a failed tool call below.
        inner.store.set_epoch_deadline(self.budget_ticks);
        let called = inner.execute.call(
            &mut inner.store,
            (name.to_string(), args_json.to_string()),
        );

        let out_json = match called {
            Ok((out,)) => {
                match inner.execute.post_return(&mut inner.store) {
                    Ok(()) => out,
                    Err(e) => {
                        // The instance is left mid-call and cannot be
                        // re-entered, same as a trap.
                        Self::reset(inner, &self.rebuild, self.budget_ticks);
                        return Err(format!("execute-tool post_return failed: {e}"));
                    }
                }
            }
            Err(e) => {
                // A trapped component instance is permanently
                // un-enterable: every later call returns "cannot enter
                // component instance", in microseconds, with a message
                // neither the user nor the model can act on. Recovering
                // here is what makes the guarantee above true rather
                // than aspirational — and the trigger is not exotic, a
                // tool argument large enough to exhaust the guest's
                // allocator is enough.
                Self::reset(inner, &self.rebuild, self.budget_ticks);
                return Err(format!("execute-tool trapped: {e}"));
            }
        };

        // Checked AGAIN, now that the guest call is over. The first
        // check cannot cover a reload that lands mid-call: this bridge
        // holds the lock for the whole guest call, so the swap happened
        // while we were inside. Without this the pre-check would only
        // narrow the window rather than close it, and the surviving case
        // is the worst-looking one — a `[reloaded]` line on screen and,
        // immediately after it, a successful result from the code that
        // line said was replaced.
        if let Some(refusal) = self.staleness_after_running() {
            return Err(refusal);
        }

        let wire: WireToolOutput = serde_json::from_str(&out_json).map_err(|e| {
            format!("execute-tool returned invalid JSON: {e} (got {out_json:?})")
        })?;
        Ok(ToolOutput {
            content: wire.content,
            is_error: wire.is_error,
            metadata: None,
            images: Vec::new(),
        })
    }

    fn command_specs(&self) -> Vec<crate::command::CommandSpec> {
        self.command_specs.clone()
    }

    fn execute_command(
        &self,
        name: &str,
        args: &str,
    ) -> Result<crate::command::CommandAction, String> {
        // Same first, and for the same reason as `execute_tool`.
        if let Some(refusal) = self.staleness() {
            return Err(refusal);
        }
        // Checked against `command_specs`, never `specs`: the two are
        // separate namespaces, and merging them would let a command
        // name reach `execute-tool` or the reverse.
        if !self.command_specs.iter().any(|s| s.name == name) {
            return Err(format!("plugin does not export command {name:?}"));
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let inner = &mut *guard;
        inner.store.set_epoch_deadline(self.budget_ticks);
        let Some(execute_command) = inner.execute_command.as_ref() else {
            // Only reachable when a post-trap rebuild came back without
            // the export — see `PluginRebuild::build`.
            return Err(
                "plugin no longer exports `execute-command` after trap recovery".to_string(),
            );
        };
        let called = execute_command.call(
            &mut inner.store,
            (name.to_string(), args.to_string()),
        );

        let out_json = match called {
            Ok((out,)) => match execute_command.post_return(&mut inner.store) {
                Ok(()) => out,
                Err(e) => {
                    Self::reset(inner, &self.rebuild, self.budget_ticks);
                    return Err(format!("execute-command post_return failed: {e}"));
                }
            },
            Err(e) => {
                Self::reset(inner, &self.rebuild, self.budget_ticks);
                return Err(format!("execute-command trapped: {e}"));
            }
        };

        // And again after the call, closing the mid-call window — see
        // `execute_tool`. A command is more likely to hit this than a
        // tool call is: `/reload` and a plugin command are both typed
        // at the same prompt, and a slow command is exactly when a user
        // reaches for another key.
        if let Some(refusal) = self.staleness_after_running() {
            return Err(refusal);
        }

        let wire: WireCommandAction = serde_json::from_str(&out_json).map_err(|e| {
            format!("execute-command returned invalid JSON: {e} (got {out_json:?})")
        })?;
        Ok(match wire {
            WireCommandAction::Print(t) => {
                crate::command::CommandAction::Print(truncate_chars(t, MAX_ACTION_PAYLOAD))
            }
            WireCommandAction::SendUserMessage(t) => {
                crate::command::CommandAction::SendUserMessage(truncate_chars(
                    t,
                    MAX_ACTION_PAYLOAD,
                ))
            }
            WireCommandAction::Error(t) => {
                crate::command::CommandAction::Error(truncate_chars(t, MAX_ACTION_PAYLOAD))
            }
        })
    }

    fn event_subscriptions(&self) -> Vec<String> {
        self.event_subscriptions.clone()
    }

    fn unsatisfied_event_requests(&self) -> Vec<String> {
        self.unsatisfied_event_requests.clone()
    }

    fn dropped_events(&self) -> u64 {
        self.dropped_events.load(Ordering::Relaxed)
    }

    fn handle_event(&self, event: &str, payload_json: &str) {
        // A replaced instance is not delivered to. Silently, unlike the
        // tool and command paths: delivery is observe-only (§3) and has
        // no caller waiting on a result, so there is nobody to refuse
        // to — and NOT counted in `dropped_events`, which means "the
        // plugin was busy" and is read as a tuning signal. The live
        // instance's own subscriber entry is what receives this event;
        // the reload replaced the subscriber table too.
        if self.staleness().is_some() {
            return;
        }
        if !self.event_subscriptions.iter().any(|e| e == event) {
            return;
        }
        // Observe-only, non-blocking: a busy plugin must never make the
        // caller (the turn's critical path) wait. `try_lock` rather than
        // `lock` is the entire point of this method existing separately
        // from `execute_tool`'s blocking lock.
        let mut guard = match self.inner.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => {
                self.dropped_events.fetch_add(1, Ordering::Relaxed);
                crate::note!(
                    "nanopi: dropped event delivery, plugin busy [event={event}]"
                );
                return;
            }
            // Poisoned must NOT be treated as busy — that would leave
            // delivery silently stopped forever after one panicking
            // call. Recover exactly like `execute_tool` does.
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
        };
        let inner = &mut *guard;
        let Some(handle_event) = inner.handle_event.as_ref() else {
            // Not reachable in normal operation (`event_subscriptions`
            // is only non-empty when `handle-event` resolved at load),
            // but a post-trap rebuild could in principle come back
            // without it — defensive, not a bug report.
            return;
        };
        // Smaller budget than tool calls — see `EVENT_EPOCH_BUDGET_TICKS`.
        inner.store.set_epoch_deadline(self.event_budget_ticks);
        let called = handle_event.call(
            &mut inner.store,
            (event.to_string(), payload_json.to_string()),
        );
        match called {
            Ok((_out,)) => {
                // Return value is discarded by design (§3) — only
                // `post_return` matters, to release the call frame.
                if let Err(e) = handle_event.post_return(&mut inner.store) {
                    crate::note!(
                        "nanopi: handle-event post_return failed, resetting plugin [event={event}]: {e}"
                    );
                    Self::reset(inner, &self.rebuild, self.budget_ticks);
                }
            }
            Err(e) => {
                crate::note!(
                    "nanopi: handle-event trapped, resetting plugin [event={event}]: {e}"
                );
                Self::reset(inner, &self.rebuild, self.budget_ticks);
            }
        }
    }
}
