use super::*;

// ── T4.7: where the line goes ───────────────────────────────────

/// The defect: while the TUI is up, a `note!` went to stderr,
/// which is inside the region ratatui manages, so the next redraw
/// wiped it. It must be queued for the loop to put in scrollback
/// instead — and NOT also written to stderr, or the user sees the
/// same line twice for one frame.
#[test]
fn a_notice_in_raw_mode_is_queued_not_written() {
    let _g = crate::test_lock();
    let before = is_raw_mode();
    let _ = drain();

    set_raw_mode(true);
    note("[wasm:trace] observed input");
    note("[wasm:trace] observed turn_start");
    let got = drain();
    set_raw_mode(before);

    assert_eq!(
        got,
        vec![
            "[wasm:trace] observed input".to_string(),
            "[wasm:trace] observed turn_start".to_string(),
        ],
        "raw-mode notices must be waiting for the TUI loop, in order"
    );
    assert!(drain().is_empty(), "a drain must take them");
}

/// One destination, never two. This asserts the decision rather
/// than the write, because a stderr write from inside the process
/// is not observable from a test — see [`Destination`].
#[test]
fn a_notice_has_exactly_one_destination() {
    assert_eq!(destination(true), Destination::Queue);
    assert_eq!(destination(false), Destination::Stderr);
}

/// Outside the TUI there is nobody to drain, so stderr stays the
/// destination — print mode must not silently swallow diagnostics.
#[test]
fn a_notice_outside_raw_mode_is_not_queued() {
    let _g = crate::test_lock();
    let before = is_raw_mode();
    let _ = drain();

    set_raw_mode(false);
    note("printed straight to stderr");
    let got = drain();
    set_raw_mode(before);

    assert!(got.is_empty(), "nothing should be queued: {got:?}");
}

/// One entry per scrollback row: the drainer inserts each entry as
/// a row, so an embedded `\n` would land in ratatui's buffer as a
/// control character rather than a line break.
#[test]
fn a_multiline_notice_is_split_into_rows() {
    let _g = crate::test_lock();
    let before = is_raw_mode();
    let _ = drain();

    set_raw_mode(true);
    note("hook warning:\nsecond line\r\nthird");
    let got = drain();
    set_raw_mode(before);

    assert_eq!(got, vec!["hook warning:", "second line", "third"]);
}

/// A loop that stops ticking must not let a chatty plugin grow the
/// queue without bound — and what survives is the NEWEST, since
/// that is what describes what is happening now.
#[test]
fn the_queue_is_capped_and_drops_the_oldest() {
    let _g = crate::test_lock();
    let before = is_raw_mode();
    let _ = drain();

    set_raw_mode(true);
    for i in 0..(MAX_PENDING + 10) {
        note(&format!("line {i}"));
    }
    let got = drain();
    set_raw_mode(before);

    assert_eq!(got.len(), MAX_PENDING);
    assert_eq!(got[0], format!("line {}", 10));
    assert_eq!(got[MAX_PENDING - 1], format!("line {}", MAX_PENDING + 9));
}

/// Notices written before the first tick or after the loop exits
/// have no drainer. Teardown flushes them rather than dropping the
/// last diagnostic before an exit.
#[test]
fn teardown_flushes_what_never_got_drained() {
    let _g = crate::test_lock();
    let before = is_raw_mode();
    let _ = drain();

    set_raw_mode(true);
    note("the loop already stopped");
    set_raw_mode(false);
    // Cannot capture stderr here, so this asserts the queue is
    // emptied — the write itself is `write_stderr`, exercised by
    // every non-raw-mode note.
    flush_pending_to_stderr();

    assert!(drain().is_empty(), "teardown must not leave a line queued");
    set_raw_mode(before);
}

/// The state is global, so these run as one test rather than
/// racing each other through `cargo test`'s thread pool.
#[test]
fn raw_mode_flag_round_trips() {
    let _g = crate::test_lock();
    let before = is_raw_mode();
    set_raw_mode(true);
    assert!(is_raw_mode());
    set_raw_mode(false);
    assert!(!is_raw_mode());
    set_raw_mode(before);
}

/// The translation itself, tested on the string rather than on
/// stderr — the point is that every line break carries a `\r`,
/// including ones inside the message.
#[test]
fn every_newline_gains_a_carriage_return() {
    assert_eq!(crlf("first\nsecond\nthird"), "first\r\nsecond\r\nthird");
}

/// A caller that already hand-wrote CRLF must not end up with
/// `\r\r\n`, which some terminals render as an extra blank row.
#[test]
fn an_existing_crlf_is_not_doubled() {
    assert_eq!(crlf("a\r\nb"), "a\r\nb");
    assert_eq!(crlf("a\r\nb\nc"), "a\r\nb\r\nc");
}

/// Nothing to translate is the common case — a single-line notice.
#[test]
fn a_single_line_message_is_untouched() {
    assert_eq!(crlf("plain"), "plain");
    assert_eq!(crlf(""), "");
}
