//! Shared startup-session open for `-p` and the TUI.
//!
//! [`mode::print::run_print_mode`] and [`mode::tui::run_tui_mode`] used
//! to copy the same job: resolve (or create) the run's transcript, warn
//! on a typo'd `--session-id`, register it as the cwd's active session,
//! run the startup retention GC, then report legacy feedback. One
//! function now does it for both.

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::session::{self, SessionChoice, SessionHeader};

/// Where a startup run's transcript comes from.
pub enum StartupTarget {
    /// `--no-session` (print mode only): a temp-file transcript that is
    /// deleted at end of run, never registered as the cwd's active
    /// session and never GC'd. An explicit `--session-id` is still
    /// honored as the id.
    Ephemeral { exact_id: Option<String> },
    /// `--session-file` (print mode only): the transcript was already
    /// opened/created by the caller at `path`. Never registered/GC'd —
    /// a child's transcript must never become the cwd's active session
    /// (research anti-pattern), and a fan-out of children should not
    /// each rescan the directory.
    PreCreated {
        path: PathBuf,
        header: SessionHeader,
        /// `open_or_create_at` found a non-empty file: resume it.
        resumed: bool,
    },
    /// Normal startup: resolve `--continue` / `--session` / `--fork` /
    /// `--session-id`, or create a new session.
    Flags {
        continue_session: bool,
        session_id: Option<String>,
        fork_id: Option<String>,
        exact_session_id: Option<String>,
    },
}

/// How the startup retention GC runs once the session is known.
pub enum PruneMode {
    /// Print mode: run it inline on the async task.
    Inline,
    /// TUI: `spawn_blocking`, so a directory scan never delays entering
    /// raw mode. A debug line from it still lands on a normal stderr.
    SpawnBlocking,
}

/// The transcript a startup run settled on.
pub struct OpenedStartup {
    pub path: PathBuf,
    pub header: SessionHeader,
    /// An existing session was resumed (hydrate its history, show the
    /// "Resumed session" line).
    pub resumed: bool,
}

/// Resolve/create the startup session, register it as the cwd's active
/// session (unless the target says it must leave no trace), run the
/// startup retention GC in `prune` mode, and report legacy feedback.
/// Never fails on the GC or the feedback; only the session open can.
pub async fn open_startup_session(
    cwd: &Path,
    model: &str,
    base_url: &str,
    target: StartupTarget,
    prune: PruneMode,
) -> Result<OpenedStartup> {
    let (path, header, resumed, register) = match target {
        StartupTarget::Ephemeral { exact_id } => {
            let (p, h) = session::new_ephemeral_session(cwd, model, base_url, exact_id.as_deref())
                .map_err(|e| anyhow::anyhow!("create ephemeral session: {e}"))?;
            (p, h, false, false)
        }
        StartupTarget::PreCreated {
            path,
            header,
            resumed,
        } => {
            if resumed {
                // Reuse the existing session. We trust its recorded
                // model / base_url; if those are wrong the user can
                // pass them again via flags and the next turn picks
                // them up.
                let (h, _entries) = session::read_session(&path)
                    .map_err(|e| anyhow::anyhow!("read resumed session: {e}"))?;
                (path, h, true, false)
            } else {
                // Fresh file already created by the caller.
                (path, header, false, false)
            }
        }
        StartupTarget::Flags {
            continue_session,
            session_id,
            fork_id,
            exact_session_id,
        } => {
            let choice = session::resolve_session(
                cwd,
                continue_session,
                session_id.as_deref(),
                fork_id.as_deref(),
                exact_session_id.as_deref(),
            )
            .map_err(|e| anyhow::anyhow!("resolve session: {e}"))?;
            match choice {
                SessionChoice::Resume(p) => {
                    let (h, _entries) = session::read_session(&p)
                        .map_err(|e| anyhow::anyhow!("read resumed session: {e}"))?;
                    (p, h, true, true)
                }
                SessionChoice::New => {
                    let (p, h) = session::new_session(cwd, model, base_url)
                        .map_err(|e| anyhow::anyhow!("create session: {e}"))?;
                    (p, h, false, true)
                }
                SessionChoice::NewWithId(id) => {
                    // PI warns here too — a typo'd --session-id silently
                    // starting a fresh conversation instead of resuming
                    // is worth a line on stderr (main.ts:390-399).
                    eprintln!(
                        "nanopi: no session found with id '{id}' for this directory; \
                         creating a new one with that id"
                    );
                    let (p, h) = session::new_session_with_id(cwd, model, base_url, Some(&id))
                        .map_err(|e| anyhow::anyhow!("create session: {e}"))?;
                    (p, h, false, true)
                }
            }
        }
    };

    // Register this cwd's active session pointer (used by next
    // --continue). Skipped for ephemeral runs — they must leave no
    // trace — and for `--session-file`: a child's transcript must never
    // become the cwd's active session (research anti-pattern).
    if register {
        let _ = session::set_active_session(cwd, &path);

        // Session retention, best-effort, now that this run's session
        // file is known (and registered in `active`, so it is protected
        // twice). Never fails startup.
        let cfg = crate::config::load_config(cwd)
            .unwrap_or_default()
            .session_config();
        let current = path.clone();
        match prune {
            PruneMode::Inline => {
                let _ = crate::session_gc::startup_prune(cfg, Some(&current));
            }
            PruneMode::SpawnBlocking => {
                let _ = tokio::task::spawn_blocking(move || {
                    crate::session_gc::startup_prune(cfg, Some(&current))
                })
                .await;
            }
        }
    }
    if let Some(home) = crate::paths::nanopi_home() {
        crate::session_gc::report_legacy_feedback(&home);
    }

    Ok(OpenedStartup {
        path,
        header,
        resumed,
    })
}
