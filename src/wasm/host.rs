//! Bridge between a loaded WASM plugin and nanopi's `Tool` trait.
//!
//! Phase 2 (v0.11.0). Phase 1's `PluginHost::resolve_paths` is in
//! `super::mod`; this file adds the per-tool adapter so the LLM can
//! call into the plugin like any other tool.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::agent::context::ToolSpec;
use crate::tool::{Tool, ToolContext, ToolOutput};

/// Dispatches `execute()` calls to the plugin's `execute-tool` WASM
/// import. Holds an `Arc<tokio::sync::Mutex<...>>` over the plugin
/// bridge so concurrent `execute_tool_calls` (always-parallel in
/// nanopi's loop) doesn't race the plugin instance.
pub struct WasmTool {
    spec: ToolSpec,
    plugin_name: Arc<str>,
    /// The `.wasm` this tool came from. Carried alongside the display
    /// name because `/tools` shows the path — a stem like `my-plugin`
    /// does not tell you which file on disk to go edit.
    plugin_path: Arc<str>,
    /// Synchronous handle the WASM plugin uses to satisfy execute
    /// requests. `Arc` so the registry can hand out clones cheaply.
    /// The actual call uses wasmtime's blocking API.
    bridge: Arc<dyn WasmExecuteBridge>,
}

impl WasmTool {
    pub fn new(
        spec: ToolSpec,
        plugin_name: Arc<str>,
        plugin_path: Arc<str>,
        bridge: Arc<dyn WasmExecuteBridge>,
    ) -> Self {
        Self {
            spec,
            plugin_name,
            plugin_path,
            bridge,
        }
    }

    pub fn plugin_name(&self) -> &str {
        &self.plugin_name
    }
}

/// Dispatches one plugin slash command to the plugin's
/// `execute-command` export.
///
/// Mirrors [`WasmTool`], minus the async. `WasmTool::execute` owns the
/// `spawn_blocking` hop because `Tool` is an async trait driven by the
/// agent loop; for a command the hop belongs to the TUI, which needs
/// the `JoinHandle` anyway to keep drawing while the guest runs. Being
/// sync also keeps `async_trait` out of the non-gated
/// [`crate::command`] module.
pub struct WasmCommandHandler {
    bridge: Arc<dyn WasmExecuteBridge>,
}

impl WasmCommandHandler {
    pub fn new(bridge: Arc<dyn WasmExecuteBridge>) -> Self {
        Self { bridge }
    }
}

impl crate::command::CommandHandler for WasmCommandHandler {
    fn run(&self, name: &str, args: &str) -> Result<crate::command::CommandAction, String> {
        self.bridge.execute_command(name, args)
    }
}

/// Dispatches one lifecycle event to the plugin's `handle-event` export.
///
/// Mirrors [`WasmCommandHandler`] exactly: sync, no `async_trait`, so
/// `crate::subscriber` — which defines [`crate::subscriber::EventHandler`]
/// — stays free of `cfg(feature = "wasm")`. The bridge itself owns the
/// `try_lock`-drops-rather-than-waits behavior (`docs/v0.12-events.md`
/// §5.2); this type is just the seam between the non-gated subscriber
/// table and the gated bridge.
pub struct WasmEventHandler {
    bridge: Arc<dyn WasmExecuteBridge>,
}

impl WasmEventHandler {
    pub fn new(bridge: Arc<dyn WasmExecuteBridge>) -> Self {
        Self { bridge }
    }
}

impl crate::subscriber::EventHandler for WasmEventHandler {
    fn handle_event(&self, event: &str, payload_json: &str) {
        self.bridge.handle_event(event, payload_json);
    }
}

#[async_trait]
impl Tool for WasmTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn source(&self) -> crate::tool::ToolSource {
        crate::tool::ToolSource::Plugin {
            name: self.plugin_name.to_string(),
            path: self.plugin_path.to_string(),
        }
    }

    async fn execute(
        &self,
        args: Value,
        _ctx: &ToolContext,
    ) -> Result<ToolOutput, crate::tool::ToolError> {
        let args_json = serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string());

        // `execute_tool` is wasmtime's synchronous API — it runs guest
        // code to completion on the calling thread. Awaiting it inline
        // would block a tokio worker for the whole plugin call, and
        // nanopi targets machines where the runtime has one or two
        // workers total: a single plugin call could stall the TUI
        // ticker, the SSE stream, and key handling at once. The
        // blocking pool exists for exactly this, and keeps the workers
        // free to keep the UI alive while the plugin computes.
        //
        // This is also what makes the `std::sync::Mutex` inside
        // ComponentBridge correct rather than merely lucky — the lock
        // is never held across an `.await`, because there is no await
        // inside the closure.
        let bridge = self.bridge.clone();
        let name = self.spec.name.clone();
        let outcome =
            tokio::task::spawn_blocking(move || bridge.execute_tool(&name, &args_json)).await;

        let err = match outcome {
            Ok(Ok(out)) => return Ok(out),
            Ok(Err(e)) => e,
            // The blocking task panicked or was aborted. Report it as a
            // failed tool call like any other plugin failure — the
            // model gets something it can react to, and the turn
            // survives.
            Err(join_err) => format!("plugin call did not complete: {join_err}"),
        };
        Ok(ToolOutput {
            content: format!("plugin error: {err}"),
            is_error: true,
            metadata: None,
            images: Vec::new(),
        })
    }
}

/// Plugin-side bridge surface: everything the rest of nanopi is allowed
/// to ask a loaded component to do.
///
/// The command half carries default bodies so an implementor that only
/// deals in tools — `NoopBridge` below, the fakes in tests — stays
/// untouched, and so a component with no `list-commands` needs no
/// special case at the call site.
pub trait WasmExecuteBridge: Send + Sync {
    /// Synchronously invoke a plugin tool and return its output.
    /// Plugin errors surface as `Err(...)` so `WasmTool::execute`
    /// can mark `is_error=true` for the renderer.
    fn execute_tool(&self, name: &str, args_json: &str) -> Result<ToolOutput, String>;

    /// Which generation of its plugin this bridge is, per
    /// `crate::wasm::generation`. `0` is "not tracked", which is right
    /// for the test doubles — they are never replaced.
    ///
    /// On the trait rather than the concrete bridge because `load`
    /// hands back an `Arc<dyn WasmExecuteBridge>`, and the only caller
    /// is a test that has to put a replaced instance back on the live
    /// row to ask its GUEST what it saw. Nothing in `src/` calls it.
    fn instance_id(&self) -> u64 {
        0
    }

    /// Slash commands this plugin advertised at load time. Empty for a
    /// component that does not export `list-commands`, which is the
    /// common case and the reason this has a default.
    ///
    /// Read off the bridge rather than returned from `load` because the
    /// bridge is also what dispatches them — keeping name and dispatch
    /// together is what makes `execute_command`'s name check
    /// trustworthy. Tool specs go the other way because they must reach
    /// `ToolRegistry` at load time and are fatal if malformed.
    fn command_specs(&self) -> Vec<crate::command::CommandSpec> {
        Vec::new()
    }

    /// Synchronously run one of `command_specs()`. `args` is raw text.
    ///
    /// `Err` is a plugin-side failure — a trap, a malformed payload. An
    /// in-band `CommandAction::Error` is the plugin reporting a
    /// user-level problem, which is a normal outcome, not a fault.
    fn execute_command(
        &self,
        name: &str,
        _args: &str,
    ) -> Result<crate::command::CommandAction, String> {
        Err(format!("plugin exports no command {name:?}"))
    }

    /// Lifecycle events this plugin will actually receive: the
    /// intersection of its `list-events` export and the config's
    /// `[[extensions]].events` grant, fixed at load time (never
    /// re-derived — a plugin cannot expand its own grant mid-session).
    /// Empty for a component with no `list-events`, which is the
    /// default and the common case.
    fn event_subscriptions(&self) -> Vec<String> {
        Vec::new()
    }

    /// Events this plugin's `list-events` requested but the config did
    /// not grant. Purely for the load-time report (`docs/v0.12-events.md`
    /// §6) — nothing dispatches against this list.
    fn unsatisfied_event_requests(&self) -> Vec<String> {
        Vec::new()
    }

    /// Deliver one lifecycle event. Observe-only: the return value (if
    /// any) is discarded (§3). Must never block the caller waiting on a
    /// busy plugin — implementations use `try_lock` and drop rather than
    /// wait.
    fn handle_event(&self, _event: &str, _payload_json: &str) {}

    /// How many deliveries were dropped because the plugin was still
    /// busy with a previous call. Monotonically increasing for the life
    /// of the bridge.
    fn dropped_events(&self) -> u64 {
        0
    }
}

/// A no-op bridge used in tests and as the default when no plugin is
/// loaded. Returns "not implemented" so the LLM sees a clean error
/// rather than a panic.
pub struct NoopBridge;

impl WasmExecuteBridge for NoopBridge {
    fn execute_tool(&self, _name: &str, _args_json: &str) -> Result<ToolOutput, String> {
        Err("no wasm plugin loaded".to_string())
    }
}

#[cfg(test)]
mod tests;
