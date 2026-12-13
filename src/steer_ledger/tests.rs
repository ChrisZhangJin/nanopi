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
    assert_eq!(
        ledger.take(id).as_deref(),
        Some("check the logs"),
        "the pump wins the race"
    );
    assert!(ledger.take_all().is_empty(), "nothing left to retrieve");

    // ↑ first, then the pump.
    let ledger = SteerLedger::default();
    let id = ledger.enqueue("check the logs".into());
    assert_eq!(
        ledger.take_all(),
        vec!["check the logs".to_string()],
        "the editor wins the race"
    );
    assert_eq!(
        ledger.take(id),
        None,
        "the marker lost: no delivery, no echo"
    );
    assert!(
        ledger.take_next().is_none(),
        "and no other consumer can find it either"
    );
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
    assert_eq!(
        got.len(),
        N,
        "each message exactly once — none lost, none duplicated"
    );
    got.sort();
    let mut want: Vec<String> = (0..N).map(|i| format!("m{i}")).collect();
    want.sort();
    assert_eq!(
        got, want,
        "and every message is one the user actually typed"
    );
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
    assert_eq!(
        preview.shown,
        vec!["msg0".to_string(), "msg1".to_string(), "msg2".to_string()]
    );
    assert_eq!(preview.total, 5, "the remainder line needs the true total");
}
