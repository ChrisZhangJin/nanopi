//! Shared fixtures for integration tests.
//!
//! `with_contract` fills in a valid `goals` + `plan` wherever a dispatch
//! item (top level with `task`, or each `tasks`/`chain` entry) lacks one —
//! the minimal dispatch contract the goal/step rules require (see
//! `parse_item` in src/tool/agent.rs). Kept here, out of production code,
//! so a fixture that drops the contract fails with a clear panic in the
//! test instead of the tool's "`goals` is required" in-band error.
//!
//! `nanopi_bin` / `nanopi_cmd` spawn the binary under test. The one
//! integration binary compiles this module and uses only part of it.
#![allow(dead_code)]

/// Fill in a valid `goals` + `plan` wherever a dispatch item lacks one.
pub fn with_contract(mut v: serde_json::Value) -> serde_json::Value {
    fn fill(it: &mut serde_json::Value) {
        if let Some(o) = it.as_object_mut() {
            o.entry("goals").or_insert_with(
                || serde_json::json!([{"goal": "do the task", "acceptance": "it is done"}]),
            );
            o.entry("plan").or_insert_with(|| {
                serde_json::json!({
                    "assessment": {
                        "open_design": false, "open_cause": false, "concurrency": false,
                        "data_safety": false, "cross_module": false, "large_context": false,
                        "no_pattern": false, "no_single_check": false, "new_tests": false,
                        "remote_access": false, "deploy": false, "algorithm_or_refactor": false,
                        "real_env_check": false, "external_tool_check": false, "files_changed": 1,
                        "reason": "fixture"
                    },
                    "steps": [{"do": "do it", "how": "h", "verify": "v", "goal": 1}]
                })
            });
        }
    }
    if v.get("task").is_some() {
        fill(&mut v);
    }
    if let Some(arr) = v.as_array_mut() {
        arr.iter_mut().for_each(fill);
    }
    if let Some(o) = v.as_object_mut() {
        for key in ["tasks", "chain"] {
            if let Some(arr) = o.get_mut(key).and_then(serde_json::Value::as_array_mut) {
                arr.iter_mut().for_each(fill);
            }
        }
    }
    v
}

/// `NANOPI_*` variables a parent nanopi (an agent, a worker, an MCP
/// bridge) exports to its children. A test binary spawned from inside an
/// agent inherits them, and the nanopi under test would then think it is
/// a child; [`nanopi_cmd`] removes them all.
pub const INHERITED_NANOPI_VARS: &[&str] = &[
    "NANOPI_AGENT_ID",
    "NANOPI_ROLE",
    "NANOPI_PROFILE",
    "NANOPI_PARENT_PID",
    "NANOPI_MCP_SOCKET",
    "NANOPI_WORKER_DIR",
    "NANOPI_TIMELINE_PROC",
    "NANOPI_TIMELINE_DISPATCH",
];

/// Path of the `nanopi` binary under test.
pub fn nanopi_bin() -> &'static str {
    env!("CARGO_BIN_EXE_nanopi")
}

/// A `Command` for the binary under test with `NANOPI_HOME` set to
/// `home` and every [`INHERITED_NANOPI_VARS`] removed, so the run is the
/// same whether the suite is started from a shell or from an agent.
pub fn nanopi_cmd(home: impl AsRef<std::path::Path>) -> std::process::Command {
    let mut cmd = std::process::Command::new(nanopi_bin());
    cmd.env("NANOPI_HOME", home.as_ref());
    for var in INHERITED_NANOPI_VARS {
        cmd.env_remove(var);
    }
    cmd
}

/// Process-wide env/profile lock. All suites now share one process, so a
/// test that mutates `NANOPI_HOME` / `NANOPI_BASE` / `profile::switch`
/// state must not overlap one that depends on them. Writers take
/// [`env_exclusive`]; in-process readers that rely on the isolated home
/// (agent_spawn's `isolate_parent_home`) take [`env_shared`] and run in
/// parallel with each other. Never poisoned (tokio's lock).
static ENV_LOCK: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Exclusive hold for sync tests that set/remove process env. Must not be
/// called from inside an async runtime.
pub fn env_exclusive() -> tokio::sync::RwLockWriteGuard<'static, ()> {
    ENV_LOCK.blocking_write()
}

/// Shared hold for async tests that read the process env.
pub async fn env_shared() -> tokio::sync::RwLockReadGuard<'static, ()> {
    ENV_LOCK.read().await
}

/// [`env_shared`] for sync tests (not inside an async runtime).
pub fn env_shared_blocking() -> tokio::sync::RwLockReadGuard<'static, ()> {
    ENV_LOCK.blocking_read()
}
