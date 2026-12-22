//! The one integration-test binary. Every suite is a module here, not its
//! own `tests/*.rs`, so cargo links a single executable instead of fifteen
//! (cargo builds `tests/it/main.rs` as target `it` and ignores subdirs).
//!
//! The suites share one process now. Tests that touch process-global state
//! (`NANOPI_HOME`, `NANOPI_BASE`, `profile::switch`) go through
//! `common::env_exclusive()` / `common::env_shared()`; see `common/mod.rs`.

mod common;

mod account_migration;
mod agent_archive;
mod diagnostics_e2e;
mod dream_schedule_e2e;
mod model_discovery;
mod print_mode_e2e;
mod profile_tests;
mod provider_sse_wire;
mod skills_integration;

#[cfg(unix)]
mod agent_runtime;
#[cfg(unix)]
mod agent_spawn;
#[cfg(unix)]
mod mcp_agent_e2e;
#[cfg(unix)]
mod mcp_e2e;
#[cfg(unix)]
mod tui_signal_e2e;

// Needs the wasmtime host (`--features wasm`).
#[cfg(feature = "wasm")]
mod wasm_plugin_integration;
