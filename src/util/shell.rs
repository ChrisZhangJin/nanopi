//! Which shell the `bash` tool and the hook runner spawn.
//!
//! Both used to hardcode `Command::new("bash")`. That is fine on a normal
//! Linux distro and on Termux, but there are two environments where it
//! leaves the agent with no working `bash` tool and no working hooks:
//!
//!   - a bare Android system shell (`adb shell`), which ships mksh as
//!     `/system/bin/sh` and no bash at all;
//!   - minimal containers (alpine, distroless, busybox-based images),
//!     which is squarely the "old and low-resource" target in the crate
//!     description.
//!
//! Spawn failed with ENOENT in both, and the model saw an opaque
//! "failed to spawn bash" on every single tool call.
//!
//! Resolution order: `$NANOPI_SHELL` if set, then `bash`, then `sh`. The
//! env var is the escape hatch for someone who pushed a static busybox
//! onto a device and wants it used explicitly.
//!
//! Resolved once per process. A PATH scan is cheap but this runs on every
//! bash tool call and every hook, and the answer cannot change under us
//! in any way we care about.

use std::sync::OnceLock;

use crate::util::which::find_in;

/// Tried in order when `$NANOPI_SHELL` is unset.
///
/// `sh` last, not first: it is the one guaranteed to exist, so probing it
/// first would mean never finding bash. Nothing beyond these two is worth
/// probing — `dash`/`mksh`/busybox all install themselves as `sh`.
const CANDIDATES: &[&str] = &["bash", "sh"];

/// The shell to pass `-c` to.
///
/// Never fails: falls back to `sh` when nothing is found on PATH, so the
/// spawn error the caller reports is about a missing `sh` rather than
/// about this function having no answer.
pub fn shell() -> &'static str {
    static RESOLVED: OnceLock<String> = OnceLock::new();
    RESOLVED
        .get_or_init(|| resolve(std::env::var_os("NANOPI_SHELL"), &std::env::var_os("PATH")))
        .as_str()
}

/// The resolution itself, with both inputs injected.
///
/// Split out from `shell()` because `shell()` memoizes in a process-wide
/// `OnceLock`: a test that mutated `$PATH` and called it would either see
/// a value cached by an earlier test or poison the cache for a later one.
/// The whole point of this module is the bashless case, and that case is
/// untestable through the memoized entry point.
fn resolve(env_shell: Option<std::ffi::OsString>, path: &Option<std::ffi::OsString>) -> String {
    if let Some(explicit) = env_shell {
        let explicit = explicit.to_string_lossy().to_string();
        if !explicit.trim().is_empty() {
            return explicit;
        }
    }
    for candidate in CANDIDATES {
        // The absolute path, not the bare name. Two reasons, both real:
        //
        //   - `run_hook` calls `env_clear()`, so a bare name would be
        //     resolved against the CHILD's PATH. It happens to work today
        //     because `extract_env` re-adds all of `std::env::vars()`, but
        //     that is a coincidence one edit away from breaking.
        //   - it makes "found on PATH" distinguishable from "fell through
        //     to the default below", which is what lets the bashless test
        //     actually fail when the candidate list is wrong.
        if let Some(found) = find_in(candidate, path) {
            return found.to_string_lossy().to_string();
        }
    }
    // Nothing found. Hand back a bare `sh` anyway so the caller's spawn
    // produces a real ENOENT naming `sh`, rather than this returning an
    // Option every call site has to unwrap into the same message.
    "sh".to_string()
}

/// Just the shell's file name, for text shown to the model. The full
/// path is right for spawning and noise in a tool description.
pub fn shell_display() -> &'static str {
    let s = shell();
    match s.rsplit_once('/') {
        Some((_, name)) if !name.is_empty() => name,
        _ => s,
    }
}

/// True when the resolved shell is not bash, i.e. the caller is running
/// under a POSIX shell that will reject bashisms. Used to tell the model
/// so it stops emitting `[[ ]]` and arrays into a shell that cannot parse
/// them — a silent syntax error is worse than a missing feature.
pub fn is_posix_fallback() -> bool {
    !shell_display().starts_with("bash")
}

/// Worker-archive variables a worker sets for ITSELF. A command the model
/// runs (bash, background jobs, MCP servers) must not inherit them: a
/// `cargo test` of nanopi under a worker would otherwise write its mocked
/// retries and timeouts into the real agent archive (`events.jsonl`,
/// `timeline.live`). `NANOPI_AGENT_ID`, `NANOPI_ROLE`, `NANOPI_PARENT_PID`,
/// `NANOPI_MCP_SOCKET` and `NANOPI_PROFILE` are deliberately kept: they
/// identify the agent and its channels but select no archive to write into.
/// A nested worker spawned via the agent tool gets these set explicitly
/// (`tool::agent::run`, `routing`), so scrubbing them here loses nothing.
pub const WORKER_ARCHIVE_ENV: &[&str] = &[
    crate::agent::worker_events::DIR_ENV,
    crate::agent::worker_timeline::PROC_ENV,
    crate::agent::worker_timeline::DISPATCH_ENV,
];

/// Remove [`WORKER_ARCHIVE_ENV`] from a child about to be spawned.
pub fn scrub_worker_archive_env(command: &mut tokio::process::Command) {
    for name in WORKER_ARCHIVE_ENV {
        command.env_remove(name);
    }
}

#[cfg(test)]
mod tests;
