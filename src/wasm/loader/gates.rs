/// `host-store-get`, minus wasmtime. This free function is the test
/// seam: the `func_wrap` closure below is three lines of plumbing over
/// it, and closure bodies are not directly callable from a test.
pub(super) fn store_get_gated(
    allow_store: bool,
    store: &crate::wasm::store::PluginStore,
    key: &str,
) -> String {
    if !allow_store {
        return STORE_DENIED.to_string();
    }
    store.get(key)
}

/// `host-store-set`, minus wasmtime. Returns the WIT-level string:
/// `""` for success, `error: …` for any refusal.
///
/// The `error: ` prefix is added HERE, exactly once. `PluginStore::set`
/// returns a bare message body for the same reason `resolve_readable`
/// does — so the prefix has one owner and `error: error: …` is not
/// reachable.
pub(super) fn store_set_gated(
    allow_store: bool,
    store: &crate::wasm::store::PluginStore,
    key: &str,
    value: &str,
) -> String {
    if !allow_store {
        return STORE_DENIED.to_string();
    }
    match store.set(key, value) {
        Ok(()) => String::new(),
        Err(e) => format!("error: {e}"),
    }
}

/// The refusal both store imports return without the grant. Names the
/// grant and where to set it, matching `host-fs-read`'s wording — a
/// plugin author who sees only "denied" has nothing to act on.
pub(super) const STORE_DENIED: &str = "error: store access denied (set allow_store = true \
                            on this plugin's [[extensions]] entry)";

/// The refusal `host-set-context` returns without the grant. Same shape
/// as `STORE_DENIED`: name the grant and where to set it.
pub(super) const CONTEXT_DENIED: &str = "error: context contribution denied (set \
                              allow_context = true on this plugin's \
                              [[extensions]] entry)";

/// `host-set-context`, minus wasmtime. Returns the WIT-level string:
/// `""` for success, `error: …` for any refusal.
///
/// Gate first, then the operation — the same order `host-http-get`
/// uses, so a plugin author is told the grant is missing rather than
/// being handed a size complaint about a contribution that was never
/// going to be stored. On refusal NOTHING enters the registry, which
/// the denial test asserts directly rather than inferring from the
/// return value.
///
/// The `error: ` prefix is added HERE, exactly once, over the bare
/// message body `plugin_context::set` hands back — the same division of
/// labour as `PluginStore::set` and `resolve_readable`, which is what
/// makes `error: error: …` unreachable.
///
/// ON A CHANGE, THE HOST DISCLOSES IT. A context contribution is
/// invisible by nature: the user never sees the system prompt, so a
/// plugin quietly rewriting the agent's instructions is precisely the
/// thing `docs/claims-and-races.md` exists to prevent. Stage 1's
/// `host-notify` machinery already owns the user's scrollback, so the
/// line goes through it.
///
/// Three properties of that disclosure are load-bearing:
///
/// It announces on CHANGE, not per call and not per turn — hence
/// `plugin_context::set` returning whether the value actually changed.
/// A line that repeated every turn would train the user to ignore the
/// one line that makes this capability visible.
///
/// It goes through `notify::disclose`, which has its OWN per-turn
/// budget rather than spending the plugin's `MAX_NOTIFY_PER_TURN`. That
/// is not tidiness: `notify` drops lines once the plugin's allowance is
/// gone, so a shared budget would let a plugin call `host-notify` ten
/// times and THEN rewrite the agent's instructions undisclosed, with
/// the user seeing only "N more suppressed". A mechanism an adversary
/// can switch off by making noise is not a mechanism.
///
/// A REFUSED call discloses nothing, because nothing changed, and
/// announcing a change that did not happen would be a false claim.
/// `host-call-tool`, minus wasmtime. Returns §2.5's string: the JSON
/// frame when a tool ran, a bare `error: …` when it did not.
///
/// A free function beside `store_set_gated` / `set_context_gated`, for
/// the same test-seam reason: the gate is callable with no wasmtime, no
/// runtime, and no installed dispatch.
///
/// THE ORDER OF THESE CHECKS IS LOAD-BEARING, and it matches
/// `host-http-get`'s (capability switch first, target validity after):
///
/// 1. `allow_tools` does not name the tool → refuse, naming the grant.
///    FIRST, so a plugin author is told the grant is missing rather
///    than being handed a "not a built-in" complaint about a tool that
///    was never going to run either way.
/// 2. the target does not resolve → `error: unknown tool "x"`.
/// 3. the target is another extension's tool → refuse, naming the
///    extension. ONE MATCH ARM, and the real reason is a deadlock, not
///    tidiness: `ComponentBridge::execute_tool` takes a BLOCKING
///    `self.inner.lock()`, unlike `handle_event`'s `try_lock`. Two
///    plugins each granted the other's tool would hang — A's guest call
///    holds A's lock and invokes B's tool, B's guest invokes A's tool,
///    and A's `execute_tool` waits on the lock A's own in-flight call
///    is holding. `try_lock` guards EVENT delivery but not the tool
///    path, which is supposed to wait, because the caller wants the
///    result. Built-ins-only removes the cycle by construction. Do NOT
///    add cycle detection and do NOT touch either lock.
/// 4. only now the call itself.
/// 5. and ON A RESULT (never on a refusal) the host discloses it.
///
/// THE DISCLOSURE IS HERE, IN ONE PLACE, so a refusal cannot reach it:
/// a plugin acting with nothing on screen is the repudiation threat
/// `docs/claims-and-races.md` exists for. It goes through
/// `notify::disclose`, which has its own per-turn budget, for stage 2's
/// reason — a disclosure an adversary can suppress by flooding
/// `host-notify` is not a disclosure. `MAX_NOTIFY_PER_TURN` is NOT
/// widened.
///
/// The line names the plugin and the tool and says whether it errored;
/// it does NOT carry the tool's OUTPUT. An unbounded body in the user's
/// scrollback is a different failure, and `read` on a large file would
/// be exactly that.
pub(super) fn call_tool_gated(
    allow_tools: &[String],
    plugin_name: &str,
    registry_source: impl Fn(&str) -> Option<crate::tool::ToolSource>,
    name: &str,
    args_json: &str,
) -> String {
    if !allow_tools.iter().any(|t| t == name) {
        return format!(
            "error: tool {name:?} is not in this plugin's allow_tools ({}) \
             — add it to allow_tools on this plugin's [[extensions]] entry",
            if allow_tools.is_empty() {
                "empty, so every tool is denied".to_string()
            } else {
                allow_tools.join(", ")
            }
        );
    }
    // Resolved through the INSTALLED DISPATCH's registry rather than a
    // second registry handle: one source of truth for "what is a tool
    // right now", and that registry is the one the model sees.
    // Checked BEFORE resolution, not after: `registry_source` reads the
    // installed dispatch, so with none installed every name resolves to
    // `None` and the author would be told their tool does not exist
    // when what actually happened is that tool calls are not available
    // yet. Two different problems must not share one message.
    if !crate::plugin_tools::is_installed() {
        return crate::plugin_tools::call_blocking(plugin_name, name, args_json);
    }
    match registry_source(name) {
        None => format!("error: unknown tool {name:?}"),
        Some(crate::tool::ToolSource::Plugin { name: owner, .. }) => format!(
            "error: tool {name:?} is supplied by extension {owner:?} — \
             host-call-tool reaches built-in tools only"
        ),
        // Refused for the same reason a plugin tool is, and then some: a
        // stdio MCP server is an unsandboxed subprocess, so letting a
        // sandboxed plugin reach one through this door would hand it the
        // user's full privileges by proxy.
        Some(crate::tool::ToolSource::Mcp { server, .. }) => format!(
            "error: tool {name:?} is supplied by MCP server {server:?} — \
             host-call-tool reaches built-in tools only"
        ),
        Some(crate::tool::ToolSource::Builtin) => {
            let out = crate::plugin_tools::call_blocking(plugin_name, name, args_json);
            // A refusal is not a call. `call_blocking` returns the bare
            // `error: ` form for anything that did not run, and the
            // JSON frame for anything that did — including a tool that
            // ran and failed, which DID happen and is disclosed.
            if !out.starts_with("error: ") {
                let errored = out.contains("\"is_error\":true");
                crate::wasm::notify::disclose(
                    plugin_name,
                    &format!(
                        "called the {name:?} tool{}",
                        if errored { " — it failed" } else { "" }
                    ),
                );
            }
            out
        }
    }
}

/// The refusal `host-send-user-message` returns without the grant. Same
/// shape as `STORE_DENIED` and `CONTEXT_DENIED`: name the grant and
/// where to set it, because "denied" alone leaves a plugin author with
/// nothing to act on.
pub(super) const SEND_DENIED: &str = "error: sending a user message denied (set \
                           allow_send_message = true on this plugin's \
                           [[extensions]] entry)";

/// `host-send-user-message`, minus wasmtime. Returns the WIT-level
/// string: `""` for success, `error: …` for any refusal, never a trap.
///
/// **Order: grant → installed → guard → route → echo → disclose.** The
/// grant is checked first, before anything can observe that the call
/// happened, so an ungranted plugin cannot use refusal wording to probe
/// whether a turn is running or how much of the session cap another
/// plugin has spent. `plugin_send::send` owns the middle four as one
/// locked step — the routing decision and the echo obligation are taken
/// together, which is Q3's biconditional.
///
/// The `error: ` prefix is added HERE, exactly once, the same division
/// of labour `set_context_gated` uses: `plugin_send::send` returns a
/// bare reason body so its own tests can assert §2.4's mandated
/// sentences verbatim without a prefix in the way.
///
/// Disclosure goes through `notify::disclose` — the HOST budget, not
/// the plugin's `MAX_NOTIFY_PER_TURN`. Stage 2 established why and
/// stage 3's reversion 9 is the proof: `notify()` DROPS lines once the
/// plugin's own budget is gone, so a plugin could emit ten lines of
/// noise and then spend the user's money undisclosed. A disclosure an
/// adversary can suppress by flooding is not a disclosure.
///
/// A REFUSED message discloses nothing. There is nothing to attribute,
/// and a refusal the plugin can trigger at will would otherwise be a
/// free channel for writing arbitrary attributed lines into the user's
/// scrollback.
pub(super) fn send_gated(allow_send_message: bool, plugin_name: &str, text: &str) -> String {
    if !allow_send_message {
        return SEND_DENIED.to_string();
    }
    match crate::plugin_send::send(plugin_name, text) {
        Ok(()) => {
            // The ATTRIBUTION, separate from and additional to the
            // verbatim echo the TUI renders. The echo is the text; this
            // line says who is spending the turn and that it will cost
            // one.
            crate::wasm::notify::disclose(
                plugin_name,
                &format!("sent a message to the agent ({} bytes) — this starts or steers a turn", text.len()),
            );
            String::new()
        }
        Err(e) => format!("error: {e}"),
    }
}

pub(super) fn set_context_gated(allow_context: bool, plugin_name: &str, text: &str) -> String {
    if !allow_context {
        return CONTEXT_DENIED.to_string();
    }
    match crate::plugin_context::set(plugin_name, text) {
        Ok(true) => {
            if text.is_empty() {
                crate::wasm::notify::disclose(
                    plugin_name,
                    "cleared its context contribution",
                );
            } else {
                crate::wasm::notify::disclose(
                    plugin_name,
                    &format!(
                        "set its context contribution ({} bytes) — this text is \
                         in the model's system prompt",
                        text.len()
                    ),
                );
            }
            String::new()
        }
        // Unchanged: the value was already exactly this. Success, and
        // silence.
        Ok(false) => String::new(),
        Err(e) => format!("error: {e}"),
    }
}
