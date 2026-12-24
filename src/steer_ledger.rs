//! The withdrawable waiting room for the user's own mid-stream messages.
//!
//! While a turn runs, Enter hands the line to the running turn as a
//! steer. Until this module existed the TUI echoed it into scrollback
//! the moment it was sent — `[steer] …` — and the text was gone from
//! the user's hands: nothing on screen to re-read, nothing to take
//! back, and a send that raced the turn's end could vanish after the
//! echo had already promised it landed.
//!
//! The ledger keeps every manual message that has been sent but not
//! yet consumed, so the dock can show it (`Queued`) and the editor can
//! take it back (↑ on the first line). Two consumers race for the
//! same entries — the running turn's steer pump at a model-call
//! boundary, and the user's ↑ — and both go through the same mutex,
//! so each message is taken by exactly one of them: the loser (the
//! pump after a retrieval, the ↑ after a take) gets `None` and does
//! nothing. Sending the marker through the steer channel is NOT
//! consumption: the channel carries only the id plus this handle; the
//! text leaves the ledger only when someone actually takes it.
//!
//! FIFO: entries leave in the order they were typed, whichever side
//! takes them — a single `VecDeque` with every consumer popping the
//! front. That ordering is what makes "按序取回" true for ↑ and what
//! makes the next turn start the oldest waiting message first.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};

/// Messages the user typed while a turn was running that have not
/// reached the model yet. Shared by value (`Arc`) between the TUI —
/// which enqueues, draws and retrieves — and the running turn, which
/// takes from it at a model-call boundary.
#[derive(Debug, Default)]
pub struct SteerLedger {
    inner: Mutex<LedgerInner>,
}

#[derive(Debug, Default)]
struct LedgerInner {
    next_id: u64,
    entries: VecDeque<Entry>,
}

#[derive(Debug)]
struct Entry {
    id: u64,
    text: String,
    /// When the user sent it (ISO-8601 UTC), however long it waits.
    sent_at: String,
}

/// What the dock draws: up to `max` message texts plus the true total,
/// so the renderer can show "… and N more" without keeping its own
/// count in step with the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedPreview {
    pub shown: Vec<String>,
    pub total: usize,
}

impl SteerLedger {
    /// Park `text` in the waiting room and return the claim id the
    /// steer channel marker carries. The entry stays until a consumer
    /// takes it — enqueueing alone changes nothing the model sees.
    pub fn enqueue(&self, text: String) -> u64 {
        let mut inner = self.lock();
        let id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1);
        inner.entries.push_back(Entry {
            id,
            text,
            sent_at: crate::util::time::now_iso8601(),
        });
        id
    }

    /// The running turn's take: remove the entry the marker names and
    /// hand its text over. `None` means the user already took it back
    /// with ↑ — the marker lost the race and the turn must not use
    /// the text (it is back in the editor, and only there).
    pub fn take(&self, id: u64) -> Option<String> {
        self.take_sent(id).map(|(text, _)| text)
    }

    /// [`take`](Self::take) as `(text, sent_at)`.
    pub fn take_sent(&self, id: u64) -> Option<(String, String)> {
        let mut inner = self.lock();
        let at = inner.entries.iter().position(|e| e.id == id)?;
        inner.entries.remove(at).map(|e| (e.text, e.sent_at))
    }

    /// The editor's take (↑ on the first line): every waiting message,
    /// oldest first, removed in one atomic step. After this the pump
    /// can only get `None` for those ids — consumption and retrieval
    /// can never both succeed for the same message.
    pub fn take_all(&self) -> Vec<String> {
        let mut inner = self.lock();
        inner.entries.drain(..).map(|e| e.text).collect()
    }

    /// The next turn's take: the oldest message still waiting, so a
    /// steer that never reached the model starts as the following
    /// turn instead of idling in the dock forever.
    pub fn take_next(&self) -> Option<String> {
        self.take_next_sent().map(|(text, _)| text)
    }

    /// [`take_next`](Self::take_next) as `(text, sent_at)`.
    pub fn take_next_sent(&self) -> Option<(String, String)> {
        self.lock().entries.pop_front().map(|e| (e.text, e.sent_at))
    }

    /// Up to `max` texts for the dock preview, plus the total.
    pub fn preview(&self, max: usize) -> QueuedPreview {
        let inner = self.lock();
        QueuedPreview {
            shown: inner
                .entries
                .iter()
                .take(max)
                .map(|e| e.text.clone())
                .collect(),
            total: inner.entries.len(),
        }
    }

    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().entries.is_empty()
    }

    /// Recover from poisoning rather than panicking: a panic while
    /// holding this lock must not wedge every later take (the same
    /// reasoning as `crate::test_lock`).
    fn lock(&self) -> MutexGuard<'_, LedgerInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests;
