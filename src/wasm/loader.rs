//! WASM plugin instantiation + invocation via wasmtime component model.
//!
//! Phase 3 (v0.11.0). Compiles a `.wasm` component, links host imports,
//! instantiates it, and calls its exported `list-tools` / `execute-tool`
//! functions for real.
//!
//! Design note — why no `wit-bindgen`:
//! The WIT interface here is deliberately narrow (two exports, both
//! `(string, string) -> string`), so hand-rolling the `get_typed_func`
//! calls is less machinery than a build-time codegen step, and keeps
//! `cargo build --features wasm` free of a `build.rs`. If the interface
//! grows records/variants, switch to wit-bindgen.
//!
//! Wire contract with the guest (see `wit/nanopi-extension.wit`):
//!   - `list-tools: func() -> string`
//!       Returns a JSON array of `{name, description, parameters}`.
//!   - `execute-tool: func(name: string, args-json: string) -> string`
//!       Returns a JSON object `{content, is_error}`.
//!   - `list-commands: func() -> string` (optional)
//!       Returns a JSON array of `{name, description}`.
//!   - `execute-command: func(name: string, args: string) -> string` (optional)
//!       Returns a one-key JSON object tagging a `CommandAction` variant.
//!   - `list-events: func() -> string` (optional)
//!       Returns a JSON array of event names this plugin wants delivered.
//!       Delivery also requires the config's `[[extensions]].events` to
//!       grant the same name — the intersection is fixed at load time.
//!   - `handle-event: func(event: string, payload-json: string) -> string` (optional)
//!       Return value is discarded by the host; observe-only.
//! Strings rather than WIT records keep the ABI to one primitive type,
//! which is what makes the hand-rolled binding tractable.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};

use serde::Deserialize;
use wasmtime::component::{Component, Linker};
use wasmtime::{Config, Engine, Store};

use crate::agent::context::ToolSpec;
use crate::tool::ToolOutput;
use crate::wasm::host::WasmExecuteBridge;

mod gates;
mod host_fs;
mod http;
mod bridge;

use self::{gates::*, host_fs::*, http::*, bridge::*};

pub use self::http::allowlist_allows_any_host;
pub use self::bridge::MAX_ACTION_PAYLOAD;

/// Per-plugin host state carried in the wasmtime `Store`. Host
/// functions read their capability gates from here.
pub struct PluginState {
    /// Hosts `host-http-get` may reach, as bare hostnames. Empty
    /// denies everything — the capability is opt-in per host, not just
    /// per plugin. Consulted only after `allow_network` passes.
    url_allowlist: Vec<String>,
    /// Session working directory. `host-fs-read` refuses anything that
    /// resolves outside it.
    cwd: PathBuf,
    /// Whether `host-fs-read` is permitted at all for this plugin.
    allow_fs: bool,
    /// Whether `host-http-get` is permitted at all for this plugin.
    allow_network: bool,
    /// Whether `host-store-get` / `host-store-set` are permitted at
    /// all for this plugin.
    allow_store: bool,
    /// Whether `host-set-context` is permitted at all for this plugin.
    ///
    /// No handle accompanies it, unlike `store`: the contribution
    /// registry is process-wide and keyed by `plugin_name`, so the gate
    /// flag is the entire capability. Which also means this field must
    /// be set in BOTH places `PluginState` is built — see
    /// `PluginRebuild::build`.
    allow_context: bool,
    /// Built-in tool names this plugin may invoke through
    /// `host-call-tool`. Empty denies every tool.
    ///
    /// A `Vec`, not a flag, because the grant is per tool: see
    /// `ExtensionConfig::allow_tools`. Like `allow_context` it carries
    /// no handle — the dispatch is process-wide — so this list IS the
    /// capability, and it must be set in BOTH places `PluginState` is
    /// built. See `PluginRebuild::build`.
    allow_tools: Vec<String>,
    /// Whether `host-send-user-message` is permitted for this plugin.
    ///
    /// Like `allow_context` and `allow_tools`, no handle accompanies
    /// it: the sink and the loop-guard state are process-wide and keyed
    /// by `plugin_name`, so this flag IS the capability — and so it
    /// must be set in BOTH places `PluginState` is built. See
    /// `PluginRebuild::build`; a grant that survives `load` but not the
    /// post-trap rebuild is the shape stage 3's reversion 7 caught.
    allow_send_message: bool,
    /// This plugin's keyed store. Held behind an `Arc` so it can be
    /// shared with `PluginRebuild` and therefore SURVIVE a trap —
    /// `ComponentBridge::reset` throws away the store's `Store` and
    /// every byte of guest memory, and a store that went with it would
    /// defeat the whole point of persistence being host-side
    /// (`plugin-capabilities.md` invariant 14).
    ///
    /// Present even when `allow_store` is false: the gate is the flag,
    /// not the absence of the handle, so there is exactly one place to
    /// get the gate wrong.
    store: Arc<crate::wasm::store::PluginStore>,
    /// The `.wasm` file stem, computed once by `load_all`. Both the
    /// store's directory name and the `host-notify` attribution come
    /// from it — never from anything the guest supplied, which is what
    /// makes impersonation unavailable rather than merely discouraged.
    plugin_name: Arc<str>,
}

/// How often the epoch ticker advances the engine's epoch.
const EPOCH_TICK: std::time::Duration = std::time::Duration::from_secs(1);

/// Guest wall-clock budget per exported-function call, in epoch ticks.
///
/// Coarse on purpose — this is a hang breaker, not a scheduler. It has
/// to sit above the worst legitimate call, and the slowest thing a
/// plugin can legally do is a `host-http-get`, itself capped at 10s.
/// 30s leaves room for a fetch plus real work while still bounding a
/// runaway at half a minute instead of forever.
///
/// Applies to GUEST code only. Epoch interruption is instrumentation
/// compiled into the guest, so it cannot preempt a host function that
/// is already executing — those are bounded by their own limits
/// (`fetch_url`'s request timeout; `resolve_readable`'s regular-file
/// and size checks, which are what keep a FIFO from blocking forever).
/// An earlier version of this comment, and both READMEs, claimed the
/// budget covered time spent inside host functions. It does not, and
/// believing it did is how `host-fs-read` on a FIFO stayed an
/// unbounded hang.
const EPOCH_BUDGET_TICKS: u64 = 30;

/// Guest wall-clock budget for one `handle-event` call, in epoch ticks.
///
/// Deliberately much smaller than `EPOCH_BUDGET_TICKS`: a tool call is
/// user-waited-on and happens once per explicit request, but event
/// delivery fires on every turn's critical path — reusing the 30s tool
/// budget here would add up to 30s of latency to every single turn.
/// `host-http-get`'s own 10s timeout is additive on top of this budget
/// (it bounds host code, this bounds guest code), so a misbehaving
/// handler that fetches is still bounded at roughly 12s worst case, not
/// unboundedly. Event handlers should not fetch at all — see the
/// warning in `wit/nanopi-extension.wit`.
const EVENT_EPOCH_BUDGET_TICKS: u64 = 2;

/// The invariant that makes the two budgets meaningful, checked where
/// the values live. A `const` assertion rather than a `#[test]`: both
/// sides are compile-time constants, so a test would only restate what
/// the compiler already knows and would fail at test time instead of
/// build time. Raising the event budget above the tool budget breaks
/// the build, which is what an invariant should do.
const _: () = assert!(EVENT_EPOCH_BUDGET_TICKS < EPOCH_BUDGET_TICKS);

/// One running wasmtime engine; threadsafe, cheap to clone (internally
/// `Arc`-refcounted).
pub struct PluginEngine {
    engine: Engine,
    /// Guest budget per exported-function call, in epoch ticks. Carried
    /// on the engine so every store armed from it shares one number.
    budget_ticks: u64,
}

impl PluginEngine {
    pub fn new() -> Result<Self, String> {
        Self::with_epoch(EPOCH_TICK, EPOCH_BUDGET_TICKS)
    }

    /// `new()` with the epoch knobs exposed, so tests can exercise the
    /// hang breaker in milliseconds rather than waiting out the real
    /// half-minute budget. Private: the shipped configuration is the
    /// one above, and a caller has no reason to pick a different one.
    fn with_epoch(
        tick: std::time::Duration,
        budget_ticks: u64,
    ) -> Result<Self, String> {
        let mut config = Config::new();
        config.wasm_component_model(true);
        // The component model lowers into reference types, so this is
        // not optional despite reading like a separate feature — a
        // component built by `wasm-tools component new` fails to
        // compile with "reference-types not enabled" without it.
        config.wasm_reference_types(true);
        // Conservative resource caps — a runaway plugin should not
        // allocate gigabytes of linear memory.
        config.max_wasm_stack(512 * 1024); // 512 KiB
        // Epoch interruption is the only thing standing between a
        // plugin containing `loop {}` and a permanently wedged nanopi.
        // `max_wasm_stack` bounds recursion, not iteration, and the
        // guest holds a real OS thread (see `WasmTool::execute`), so
        // there is nothing else to cancel it — Esc cannot reach inside
        // guest code. Instrumentation is inserted at compile time,
        // which is why it belongs on the Config rather than per-call.
        config.epoch_interruption(true);
        // Silence `libunwind: __unw_add_dynamic_fde: bad fde: FDE is
        // really a CIE` on the static musl build.
        //
        // wasmtime registers `.eh_frame` for its JIT code so a
        // *third-party* unwinder (the system one, the `backtrace`
        // crate) can walk through guest frames. LLVM's libunwind, which
        // the musl target links, rejects what Cranelift registers and
        // says so on stderr — once per plugin load, before nanopi has
        // printed anything, so it reads like a crash. Nothing consumes
        // that unwind info here: traps come back through wasmtime's own
        // mechanism, which this option explicitly does not affect
        // (`Config::wasm_backtrace` governs that, and stays on).
        //
        // Not on Windows: there the ABI requires the unwind tables.
        #[cfg(not(windows))]
        config.native_unwind_info(false);
        let engine = Engine::new(&config)
            .map_err(|e| format!("wasmtime engine init failed: {e}"))?;
        let this = Self {
            engine,
            budget_ticks,
        };
        this.spawn_epoch_ticker(tick);
        Ok(this)
    }

    /// Drive the epoch forward on a background thread.
    ///
    /// Holds a `Weak` handle rather than an `Engine`: a strong clone
    /// would keep the engine — and this thread — alive for the life of
    /// the process even after the last plugin is gone. Upgrading
    /// failing is the shutdown signal.
    ///
    /// One wakeup per second is cheap even on the hardware nanopi
    /// targets; the TUI already runs a 120ms ticker.
    fn spawn_epoch_ticker(&self, tick: std::time::Duration) {
        let weak = self.engine.weak();
        std::thread::spawn(move || loop {
            std::thread::sleep(tick);
            match weak.upgrade() {
                Some(engine) => engine.increment_epoch(),
                None => break,
            }
        });
    }

    /// Build the linker with every host import wired.
    ///
    /// Split out of `load` so the trap-recovery path
    /// (`PluginRebuild::build`) and the tests can get an identically
    /// linked linker. A linker missing an import the component
    /// references fails at `instantiate` with "import `x` has the wrong
    /// type", which is an unhelpful way to discover that two code paths
    /// drifted apart.
    ///
    /// Imports are linked UNCONDITIONALLY, gates and all. A capability
    /// is refused by the gate flag inside the closure, never by
    /// declining to link the function: an unlinked import is an
    /// instantiate-time failure for any guest that references it, which
    /// would turn "you did not grant this" into "your plugin is
    /// broken". The in-band `error: ` string is the whole convention
    /// (`plugin-capabilities.md` invariant 3).
    fn build_linker(&self) -> Result<Linker<PluginState>, String> {
        let mut linker: Linker<PluginState> = Linker::new(&self.engine);
        // Always available — logging is not a capability that needs
        // gating. Levels mirror the WIT doc: 0 trace .. 3 error.
        linker
            .root()
            .func_wrap(
                "host-log",
                |_store: wasmtime::StoreContextMut<'_, PluginState>,
                 (level, message): (u8, String)| {
                    let tag = match level {
                        0 => "trace",
                        1 => "info",
                        2 => "warn",
                        _ => "error",
                    };
                    crate::note!("[wasm:{tag}] {message}");
                    Ok(())
                },
            )
            .map_err(|e| format!("link host-log failed: {e}"))?;

        // Host import: `host-fs-read(path: string) -> string`.
        //
        // Returns the file contents, or a string starting with
        // `error: ` on refusal. Errors are returned in-band rather than
        // as a trap so a plugin can handle a missing file without
        // dying — and so a denied capability reads as a normal failure
        // rather than looking like a plugin bug.
        linker
            .root()
            .func_wrap(
                "host-fs-read",
                |store: wasmtime::StoreContextMut<'_, PluginState>,
                 (path,): (String,)| {
                    let state = store.data();
                    if !state.allow_fs {
                        return Ok((
                            "error: filesystem access denied (set allow_fs = true \
                             on this plugin's [[extensions]] entry)"
                                .to_string(),
                        ));
                    }
                    let resolved = match resolve_readable(&state.cwd, &path) {
                        Ok(p) => p,
                        Err(e) => return Ok((format!("error: {e}"),)),
                    };
                    match std::fs::read_to_string(&resolved) {
                        Ok(contents) => Ok((contents,)),
                        Err(e) => Ok((format!("error: cannot read file: {e}"),)),
                    }
                },
            )
            .map_err(|e| format!("link host-fs-read failed: {e}"))?;

        // Host import: `host-http-get(url: string) -> string`.
        //
        // Same in-band error convention as `host-fs-read`: a refusal
        // is an `error: `-prefixed string, never a trap, so a plugin
        // can handle a denied or failing fetch on its own.
        linker
            .root()
            .func_wrap(
                "host-http-get",
                |store: wasmtime::StoreContextMut<'_, PluginState>,
                 (url,): (String,)| {
                    let state = store.data();
                    // GATE ORDER IS LOAD-BEARING. The capability
                    // switch comes first: checking the allowlist
                    // before it would tell a plugin author their
                    // allowlist is wrong when the real problem is
                    // that network access is off entirely.
                    if !state.allow_network {
                        return Ok((
                            "error: network access denied (set allow_network = true \
                             on this plugin's [[extensions]] entry)"
                                .to_string(),
                        ));
                    }
                    // Then the per-host check. The empty-allowlist
                    // case lands here too, which is why the wording
                    // says "does not permit" rather than "is not
                    // listed in".
                    if !url_allowed(&url, &state.url_allowlist) {
                        return Ok((format!(
                            "error: url_allowlist does not permit {url} \
                             (add the host to url_allowlist on this plugin's \
                             [[extensions]] entry — `example.com` covers its \
                             subdomains, `*.example.com` covers only those, \
                             `*` covers any host; an empty allowlist denies \
                             everything)"
                        ),));
                    }
                    // Only now does anything touch the network.
                    match fetch_url(url) {
                        Ok(body) => Ok((body,)),
                        Err(e) => Ok((format!("error: {e}"),)),
                    }
                },
            )
            .map_err(|e| format!("link host-http-get failed: {e}"))?;

        // Host imports: `host-store-get` / `host-store-set`.
        //
        // Gate order matches `host-http-get`: the capability switch
        // first, inside the free functions, so a plugin author is told
        // the grant is missing rather than being handed a quota
        // message about a store that was never going to be written.
        linker
            .root()
            .func_wrap(
                "host-store-get",
                |store: wasmtime::StoreContextMut<'_, PluginState>,
                 (key,): (String,)| {
                    let state = store.data();
                    Ok((store_get_gated(state.allow_store, &state.store, &key),))
                },
            )
            .map_err(|e| format!("link host-store-get failed: {e}"))?;
        linker
            .root()
            .func_wrap(
                "host-store-set",
                |store: wasmtime::StoreContextMut<'_, PluginState>,
                 (key, value): (String, String)| {
                    let state = store.data();
                    Ok((store_set_gated(
                        state.allow_store,
                        &state.store,
                        &key,
                        &value,
                    ),))
                },
            )
            .map_err(|e| format!("link host-store-set failed: {e}"))?;

        // Host import: `host-notify(text: string) -> string`.
        //
        // No gate — output, not access (invariant 4 exempts this and
        // `host-log`). The bound is the rate limit inside
        // `notify::notify`, and the attribution comes from
        // `state.plugin_name`, never from `text`.
        linker
            .root()
            .func_wrap(
                "host-notify",
                |store: wasmtime::StoreContextMut<'_, PluginState>,
                 (text,): (String,)| {
                    let state = store.data();
                    // A suppressed or truncated line reports as an
                    // error. Returning `""` there would tell the plugin
                    // it addressed the user when it did not, which is
                    // invariant 9 exactly.
                    Ok((
                        match crate::wasm::notify::notify(&state.plugin_name, &text) {
                            Ok(()) => String::new(),
                            Err(e) => format!("error: {e}"),
                        },
                    ))
                },
            )
            .map_err(|e| format!("link host-notify failed: {e}"))?;

        // Host import: `host-set-context(text: string) -> string`.
        //
        // Gated on `allow_context`, inside the free function so the
        // gate is testable without wasmtime. Nothing here traps: every
        // branch returns `Ok((String,))`, refusals included
        // (invariant 3).
        linker
            .root()
            .func_wrap(
                "host-set-context",
                |store: wasmtime::StoreContextMut<'_, PluginState>,
                 (text,): (String,)| {
                    let state = store.data();
                    Ok((set_context_gated(
                        state.allow_context,
                        &state.plugin_name,
                        &text,
                    ),))
                },
            )
            .map_err(|e| format!("link host-set-context failed: {e}"))?;

        // Host import: `host-call-tool(name, args-json) -> string`.
        //
        // Gated per tool on `allow_tools`, inside the free function so
        // the gate is testable without wasmtime. Linked HERE, in
        // `build_linker`, which is what makes the post-trap rebuild
        // inherit it. Nothing traps: every branch returns a string.
        linker
            .root()
            .func_wrap(
                "host-call-tool",
                |store: wasmtime::StoreContextMut<'_, PluginState>,
                 (name, args_json): (String, String)| {
                    let state = store.data();
                    Ok((call_tool_gated(
                        &state.allow_tools,
                        &state.plugin_name,
                        crate::plugin_tools::tool_source,
                        &name,
                        &args_json,
                    ),))
                },
            )
            .map_err(|e| format!("link host-call-tool failed: {e}"))?;

        // Host import: `host-send-user-message(text) -> string`.
        //
        // Gated on `allow_send_message`, inside the free function so
        // the gate is testable without wasmtime. Linked HERE in
        // `build_linker` and not at either call site, which is what
        // makes BOTH `PluginEngine::load` and `PluginRebuild::build`
        // carry it — stage 3's reversion 7 exists because the rebuild
        // half was once dropped, and a grant that evaporates after the
        // first trap is worse than one that was never there. Nothing
        // traps: every branch returns a string.
        linker
            .root()
            .func_wrap(
                "host-send-user-message",
                |store: wasmtime::StoreContextMut<'_, PluginState>, (text,): (String,)| {
                    let state = store.data();
                    Ok((send_gated(
                        state.allow_send_message,
                        &state.plugin_name,
                        &text,
                    ),))
                },
            )
            .map_err(|e| format!("link host-send-user-message failed: {e}"))?;
        Ok(linker)
    }

    /// Read a `.wasm` file, compile it, link host imports, instantiate,
    /// and query its exported `list-tools`.
    ///
    /// Returns the bridge (for later `execute-tool` calls) plus the tool
    /// specs the plugin advertises. Callers register those specs into
    /// `ToolRegistry` so the LLM sees them alongside built-in tools.
    pub fn load(
        &self,
        wasm_path: &Path,
        url_allowlist: Vec<String>,
        cwd: PathBuf,
        allow_fs: bool,
        allow_network: bool,
        allow_store: bool,
        allow_context: bool,
        allow_tools: Vec<String>,
        allow_send_message: bool,
        store_root: PathBuf,
        plugin_name: Arc<str>,
        events_granted: Vec<String>,
    ) -> Result<(Arc<dyn WasmExecuteBridge>, Vec<ToolSpec>), String> {
        // Built here rather than in `load_all` so the `Arc` that
        // `PluginState` and `PluginRebuild` share has one origin.
        let plugin_store: Arc<crate::wasm::store::PluginStore> = Arc::new(
            crate::wasm::store::PluginStore::new(store_root, &plugin_name),
        );
        let bytes = std::fs::read(wasm_path)
            .map_err(|e| format!("read {} failed: {e}", wasm_path.display()))?;
        // `{:#}` not `{}`: wasmtime returns an anyhow chain whose outer
        // message is often just "WebAssembly translation error", with
        // the actual cause one level down. Plain `{}` throws that away
        // and leaves the user with nothing to act on.
        let component = Component::from_binary(&self.engine, &bytes)
            .map_err(|e| format!("compile {} failed: {e:#}", wasm_path.display()))?;

        let linker = self.build_linker()?;

        let mut store = Store::new(
            &self.engine,
            PluginState {
                url_allowlist: url_allowlist.clone(),
                cwd: cwd.clone(),
                allow_fs,
                allow_network,
                allow_store,
                allow_context,
                allow_tools: allow_tools.clone(),
                allow_send_message,
                store: plugin_store.clone(),
                plugin_name: plugin_name.clone(),
            },
        );
        // Armed before `instantiate`, not after. A component built as a
        // WASI reactor runs guest code in `_initialize` during
        // instantiation, and with `epoch_interruption` on, a store whose
        // deadline was never set traps immediately — its default of 0
        // has always elapsed. The `#![no_std]` fixtures here happen not
        // to run anything at instantiation, which is why the ordering
        // went unnoticed.
        store.set_epoch_deadline(self.budget_ticks);
        let instance = linker
            .instantiate(&mut store, &component)
            .map_err(|e| format!("instantiate {} failed: {e}", wasm_path.display()))?;

        // Query the plugin's tool list up front. A plugin that doesn't
        // export `list-tools` is not a nanopi extension — reject it
        // loudly at load time rather than silently registering nothing.
        let list_tools = instance
            .get_typed_func::<(), (String,)>(&mut store, "list-tools")
            .map_err(|e| {
                format!(
                    "{} does not export `list-tools`: {e}",
                    wasm_path.display()
                )
            })?;
        // Arm the budget before every guest call. The deadline is
        // relative to the current epoch and is consumed once reached,
        // so it has to be re-armed each time — and with
        // `epoch_interruption` on, a store whose deadline was never set
        // traps immediately, since the default deadline of 0 has
        // already elapsed.
        store.set_epoch_deadline(self.budget_ticks);
        let (specs_json,) = list_tools
            .call(&mut store, ())
            .map_err(|e| format!("list-tools trapped: {e}"))?;
        list_tools
            .post_return(&mut store)
            .map_err(|e| format!("list-tools post_return failed: {e}"))?;

        let specs = parse_tool_specs(&specs_json)?;

        // Resolve `execute-tool` once so per-call dispatch is just a
        // `.call()`. Missing it is only fatal if the plugin actually
        // advertises tools.
        let execute = instance
            .get_typed_func::<(String, String), (String,)>(&mut store, "execute-tool")
            .map_err(|e| {
                format!(
                    "{} exports tools but not `execute-tool`: {e}",
                    wasm_path.display()
                )
            })?;

        // Slash commands are OPTIONAL. Four distinctions here, each
        // easy to invert and each with a different failure mode:
        //
        // 1. Export missing → soft. This `.ok()` is the entire
        //    backward-compatibility guarantee for components built
        //    against the older `extension` world, including both
        //    committed fixtures.
        // 2. `list-commands` traps → hard. A trapped instance is
        //    permanently un-enterable, so swallowing it would leave
        //    `execute-tool` failing forever with "cannot enter
        //    component instance" for reasons unrelated to commands.
        // 3. Malformed JSON → hard, matching `parse_tool_specs`. A
        //    plugin lying about its command list is an authoring bug
        //    and the author has to see it. The cost is real: a typo
        //    here also costs the user that plugin's tools.
        // 4. Commands advertised but no `execute-command` → hard.
        let (command_specs, execute_command) = match instance
            .get_typed_func::<(), (String,)>(&mut store, "list-commands")
            .ok()
        {
            Some(list_commands) => {
                // Re-arm: the `list-tools` call above consumed the
                // deadline, and a store past its deadline traps on
                // entry.
                store.set_epoch_deadline(self.budget_ticks);
                let (json,) = list_commands
                    .call(&mut store, ())
                    .map_err(|e| format!("list-commands trapped: {e}"))?;
                list_commands
                    .post_return(&mut store)
                    .map_err(|e| format!("list-commands post_return failed: {e}"))?;
                let cmds = parse_command_specs(&json)?;
                let exec = if cmds.is_empty() {
                    None
                } else {
                    Some(
                        instance
                            .get_typed_func::<(String, String), (String,)>(
                                &mut store,
                                "execute-command",
                            )
                            .map_err(|e| {
                                format!(
                                    "{} exports commands but not `execute-command`: {e}",
                                    wasm_path.display()
                                )
                            })?,
                    )
                };
                (cmds, exec)
            }
            None => (Vec::new(), None),
        };

        // Lifecycle events are OPTIONAL, same shape as commands, with
        // one deliberate difference: once a plugin advertises ANY event
        // via `list-events`, missing `handle-event` is an authoring bug
        // (case 4 below), not a soft degrade — unlike commands, there is
        // no "just don't dispatch" fallback that makes sense once the
        // plugin has said "deliver me these".
        //
        // 1. Export missing → soft (`.ok()`), same backward-compat
        //    guarantee as `list-commands`.
        // 2. `list-events` traps → hard.
        // 3. Malformed JSON → hard.
        // 4. Events requested but no `handle-event` → hard.
        //
        // The granted ∩ requested intersection is computed HERE, once,
        // at load time — never re-derived later. This is what makes a
        // plugin's `list-events` unable to self-expand its own grant:
        // `events_granted` comes from the config, `requested` from the
        // guest, and only their intersection is ever dispatched to.
        let (event_subscriptions, unsatisfied_event_requests, handle_event) = match instance
            .get_typed_func::<(), (String,)>(&mut store, "list-events")
            .ok()
        {
            Some(list_events) => {
                store.set_epoch_deadline(self.budget_ticks);
                let (json,) = list_events
                    .call(&mut store, ())
                    .map_err(|e| format!("list-events trapped: {e}"))?;
                list_events
                    .post_return(&mut store)
                    .map_err(|e| format!("list-events post_return failed: {e}"))?;
                let requested = parse_event_requests(&json)?;
                let subscriptions: Vec<String> = requested
                    .iter()
                    .filter(|e| events_granted.iter().any(|g| g == *e))
                    .cloned()
                    .collect();
                let unsatisfied: Vec<String> = requested
                    .iter()
                    .filter(|e| !events_granted.iter().any(|g| g == *e))
                    .cloned()
                    .collect();
                let handle = if requested.is_empty() {
                    None
                } else {
                    Some(
                        instance
                            .get_typed_func::<(String, String), (String,)>(
                                &mut store,
                                "handle-event",
                            )
                            .map_err(|e| {
                                format!(
                                    "{} exports events but not `handle-event`: {e}",
                                    wasm_path.display()
                                )
                            })?,
                    )
                };
                (subscriptions, unsatisfied, handle)
            }
            None => (Vec::new(), Vec::new(), None),
        };

        // Claimed here, published at the very bottom of this function.
        // The gap is deliberate: everything between can still fail, and
        // a failed load must leave the PREVIOUS instance live so the
        // reload path can keep it (see `generation::activate`).
        let instance_id = crate::wasm::generation::next_id();
        let activate_as = plugin_name.clone();
        let bridge: Arc<dyn WasmExecuteBridge> = Arc::new(ComponentBridge {
            plugin_name: plugin_name.clone(),
            instance_id,
            specs: specs.clone(),
            command_specs,
            budget_ticks: self.budget_ticks,
            event_subscriptions,
            unsatisfied_event_requests,
            event_budget_ticks: EVENT_EPOCH_BUDGET_TICKS,
            dropped_events: AtomicU64::new(0),
            rebuild: PluginRebuild {
                engine: self.engine.clone(),
                component,
                linker,
                url_allowlist,
                cwd,
                allow_fs,
                allow_network,
                allow_store,
                allow_context,
                allow_tools,
                allow_send_message,
                // The SAME `Arc`, not a fresh `PluginStore`. This is
                // what makes a committed value outlive a trap.
                store: plugin_store,
                plugin_name,
            },
            // The Store is not Sync, and a component instance is
            // single-threaded by construction. nanopi runs tool calls
            // concurrently (`join_all`), so serialize plugin entry
            // behind a Mutex rather than handing out a shared &mut.
            inner: Mutex::new(BridgeInner {
                store,
                execute,
                execute_command,
                handle_event,
            }),
        });
        // LAST, after every fallible step above. This is the line that
        // makes the new instance the live one and the previous one
        // stale, so a load that returned `Err` earlier has, by
        // construction, changed nothing about which bridge answers
        // calls.
        crate::wasm::generation::activate(&activate_as, instance_id);
        Ok((bridge, specs))
    }
}

#[cfg(test)]
mod tests;
