//! Cooperative pause handshake for a brief-driven print worker.
//!
//! Only the caller knows when tools are quiescent. There is deliberately no
//! watcher that can acknowledge a request independently of an agent checkpoint.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::event::SteerMessage;

const PAUSE_POLL: Duration = Duration::from_millis(100);
const BRIEF_POLL: Duration = Duration::from_millis(500);

pub(crate) struct WorkerPause {
    brief: PathBuf,
    request: PathBuf,
    ack: PathBuf,
}

impl WorkerPause {
    pub(crate) fn new(brief: &Path) -> Self {
        Self {
            brief: brief.to_path_buf(),
            request: brief.with_file_name("pause.request"),
            ack: brief.with_file_name("pause.ack"),
        }
    }

    pub(crate) fn watch(&self, content: &str) -> mpsc::Receiver<SteerMessage> {
        let last = crate::agent::brief::next_amendment_number(content).saturating_sub(1);
        let (tx, rx) = mpsc::channel(8);
        super::brief_watch::spawn_brief_watcher(self.brief.clone(), last, tx, BRIEF_POLL);
        rx
    }

    /// At a safe boundary, wait until the parent removes the request. Leave
    /// the ack in place on failure: its removal confirms that the brief was
    /// successfully injected, not merely that the worker is no longer waiting.
    ///
    /// `on_ack` runs once, right after `pause.ack` exists: the pause starts
    /// at the ack, not at the parent's request (design §1.2).
    pub(crate) async fn wait_for_resume(
        &self,
        cancel: Option<&CancellationToken>,
        on_ack: impl FnOnce(),
    ) -> io::Result<Option<String>> {
        Self::check_cancel(cancel)?;
        if !self.requested()? {
            return Ok(None);
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.ack)
            .map_err(|e| path_error("create", &self.ack, e))?;
        on_ack();

        while self.requested()? {
            if let Some(cancel) = cancel {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(cancelled()),
                    _ = tokio::time::sleep(PAUSE_POLL) => {}
                }
            } else {
                tokio::time::sleep(PAUSE_POLL).await;
            }
        }
        Self::check_cancel(cancel)?;
        let brief = std::fs::read_to_string(&self.brief)
            .map_err(|e| path_error("reread", &self.brief, e))?;
        Self::check_cancel(cancel)?;
        Ok(Some(brief))
    }

    pub(crate) fn check_cancel(cancel: Option<&CancellationToken>) -> io::Result<()> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            Err(cancelled())
        } else {
            Ok(())
        }
    }

    pub(crate) fn confirm_resume(&self) -> io::Result<()> {
        std::fs::remove_file(&self.ack).map_err(|e| path_error("remove", &self.ack, e))
    }

    pub(crate) fn requested(&self) -> io::Result<bool> {
        match std::fs::symlink_metadata(&self.request) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(path_error("check", &self.request, e)),
        }
    }
}

fn cancelled() -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        "brief worker interrupted by Ctrl-C",
    )
}

fn path_error(action: &str, path: &Path, source: io::Error) -> io::Error {
    io::Error::new(
        source.kind(),
        format!("cannot {action} {}: {source}", path.display()),
    )
}

/// This is a fresh user instruction, not a mutation of the system prompt.
pub(crate) fn resume_prompt(brief: &str) -> String {
    format!(
        "Your worker has resumed. Review the full current brief below, including any \
         amendments, before continuing. Use it in place of any older version of the brief.\n\n\
         ---\n{brief}\n---"
    )
}
