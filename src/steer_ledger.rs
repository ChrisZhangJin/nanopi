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
        inner.entries.push_back(Entry { id, text });
        id
    }

    /// The running turn's take: remove the entry the marker names and
    /// hand its text over. `None` means the user already took it back
    /// with ↑ — the marker lost the race and the turn must not use
    /// the text (it is back in the editor, and only there).
    pub fn take(&self, id: u64) -> Option<String> {
        let mut inner = self.lock();
        let at = inner.entries.iter().position(|e| e.id == id)?;
        Some(inner.entries.remove(at)?.text)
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
        self.lock().entries.pop_front().map(|e| e.text)
    }

    /// Up to `max` texts for the dock preview, plus the total.
    pub fn preview(&self, max: usize) -> QueuedPreview {
        let inner = self.lock();
        QueuedPreview {
            shown: inner.entries.iter().take(max).map(|e| e.text.clone()).collect(),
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
mod tests {
    use super::SteerLedger;
    use std::sync::{Arc, Mutex};

    /// The exclusivity contract, both race outcomes: whoever takes an
    /// entry first wins it and the loser gets nothing. The pump taking
    /// first leaves nothing for ↑; ↑ taking first makes the pump's
    /// take return `None`, so the turn cannot use a message that is
    /// back in the editor.
    #[test]
    fn take_and_retrieve_each_win_at_most_once() {
        // Pump first, then ↑.
        let ledger = SteerLedger::default();
        let id = ledger.enqueue("check the logs".into());
        assert_eq!(ledger.take(id).as_deref(), Some("check the logs"), "the pump wins the race");
        assert!(ledger.take_all().is_empty(), "nothing left to retrieve");

        // ↑ first, then the pump.
        let ledger = SteerLedger::default();
        let id = ledger.enqueue("check the logs".into());
        assert_eq!(ledger.take_all(), vec!["check the logs".to_string()], "the editor wins the race");
        assert_eq!(ledger.take(id), None, "the marker lost: no delivery, no echo");
        assert!(ledger.take_next().is_none(), "and no other consumer can find it either");
    }

    /// Both consumers pop the front, so neither can reorder the
    /// messages the user typed one after another.
    #[test]
    fn fifo_holds_for_retrieval_and_for_the_next_turn() {
        let ledger = SteerLedger::default();
        for t in ["one", "two", "three"] {
            ledger.enqueue(t.to_string());
        }

        // Retrieval: original order.
        assert_eq!(
            ledger.take_all(),
            vec!["one".to_string(), "two".to_string(), "three".to_string()],
            "↑ must hand the messages back in the order they were typed"
        );

        // Next-turn picks: original order too.
        let ledger = SteerLedger::default();
        for t in ["one", "two", "three"] {
            ledger.enqueue(t.to_string());
        }
        assert_eq!(ledger.take_next().as_deref(), Some("one"));
        assert_eq!(ledger.take_next().as_deref(), Some("two"));
        assert_eq!(ledger.take_next().as_deref(), Some("three"));
        assert_eq!(ledger.take_next(), None);

        // And a take-by-id removes only its own entry, leaving the
        // rest in order.
        let ledger = SteerLedger::default();
        let first = ledger.enqueue("first".into());
        ledger.enqueue("second".into());
        assert_eq!(ledger.take(first).as_deref(), Some("first"));
        assert_eq!(ledger.take_all(), vec!["second".to_string()]);
    }

    /// The real race, with threads: the pump walking its markers and
    /// the editor's `take_all` fighting over the same entries. Every
    /// message must end up with exactly one consumer — no loss (an
    /// entry nobody collected) and no duplication (an entry collected
    /// twice) — no matter how the lock interleaves.
    #[test]
    fn concurrent_take_and_retrieval_deliver_each_message_exactly_once() {
        const N: usize = 256;
        let ledger = Arc::new(SteerLedger::default());
        let ids: Vec<u64> = (0..N).map(|i| ledger.enqueue(format!("m{i}"))).collect();
        let collected: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let pump = {
            let ledger = Arc::clone(&ledger);
            let collected = Arc::clone(&collected);
            std::thread::spawn(move || {
                for id in ids {
                    if let Some(text) = ledger.take(id) {
                        collected.lock().unwrap().push(text);
                    }
                }
            })
        };
        let editor = {
            let ledger = Arc::clone(&ledger);
            let collected = Arc::clone(&collected);
            std::thread::spawn(move || {
                collected.lock().unwrap().extend(ledger.take_all());
            })
        };
        pump.join().expect("pump thread");
        editor.join().expect("editor thread");

        let mut got = std::mem::take(&mut *collected.lock().unwrap());
        assert_eq!(got.len(), N, "each message exactly once — none lost, none duplicated");
        got.sort();
        let mut want: Vec<String> = (0..N).map(|i| format!("m{i}")).collect();
        want.sort();
        assert_eq!(got, want, "and every message is one the user actually typed");
        assert!(ledger.is_empty());
    }

    /// The dock preview is bounded: three rows plus the remainder
    /// count, never the whole queue.
    #[test]
    fn preview_is_bounded_and_counts_the_remainder() {
        let ledger = SteerLedger::default();
        assert_eq!(ledger.preview(3).total, 0, "empty means hidden");

        for i in 0..5 {
            ledger.enqueue(format!("msg{i}"));
        }
        let preview = ledger.preview(3);
        assert_eq!(preview.shown, vec!["msg0".to_string(), "msg1".to_string(), "msg2".to_string()]);
        assert_eq!(preview.total, 5, "the remainder line needs the true total");
    }
}
