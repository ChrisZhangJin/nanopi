use super::*;

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}
fn press_c(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::CONTROL)
}
fn press_a(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::ALT)
}

fn type_str(b: &mut TextBuffer, s: &str) {
    for c in s.chars() {
        b.handle_key(press(KeyCode::Char(c)));
    }
}

#[test]
fn typing_appends() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "hello");
    assert_eq!(b.as_string(), "hello");
    assert_eq!(b.cursor(), (0, 5));
}

#[test]
fn enter_submits() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "hi");
    match b.handle_key(press(KeyCode::Enter)) {
        Action::Submit(s) => assert_eq!(s, "hi"),
        _ => panic!(),
    }
    // buffer cleared post-submit
    assert!(b.is_empty());
}

#[test]
fn shift_enter_inserts_newline() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "line1");
    let k = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
    b.handle_key(k);
    type_str(&mut b, "line2");
    assert_eq!(b.as_string(), "line1\nline2");
}

#[test]
fn ctrl_j_inserts_newline() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "line1");
    let k = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL);
    b.handle_key(k);
    type_str(&mut b, "line2");
    assert_eq!(b.as_string(), "line1\nline2");
}

#[test]
fn backspace_deletes() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "abc");
    b.handle_key(press(KeyCode::Backspace));
    assert_eq!(b.as_string(), "ab");
}

/// Some terminals send Ctrl-H (0x08) as the Backspace key. We must
/// treat that as a backspace, NOT insert an 'h'.
#[test]
fn ctrl_h_is_backspace() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "abc");
    b.handle_key(press_c(KeyCode::Char('h')));
    assert_eq!(b.as_string(), "ab");
}

#[test]
fn ctrl_a_e() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "hello");
    b.handle_key(press_c(KeyCode::Char('a')));
    assert_eq!(b.cursor(), (0, 0));
    b.handle_key(press_c(KeyCode::Char('e')));
    assert_eq!(b.cursor(), (0, 5));
}

#[test]
fn ctrl_k_kills_to_line_end() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "hello world");
    // Move to after "hello "
    for _ in 0..5 {
        b.handle_key(press(KeyCode::Left));
    }
    b.handle_key(press_c(KeyCode::Char('k')));
    assert_eq!(b.as_string(), "hello ");
    // Then yank it back at end
    b.handle_key(press_c(KeyCode::Char('e')));
    b.handle_key(press_c(KeyCode::Char('y')));
    assert_eq!(b.as_string(), "hello world");
}

#[test]
fn ctrl_u_kills_to_line_start() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "hello world");
    for _ in 0..5 {
        b.handle_key(press(KeyCode::Left));
    }
    b.handle_key(press_c(KeyCode::Char('u')));
    assert_eq!(b.as_string(), "world");
}

#[test]
fn ctrl_w_kills_prev_word() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "hello world");
    b.handle_key(press_c(KeyCode::Char('w')));
    assert_eq!(b.as_string(), "hello ");
}

#[test]
fn alt_bf_moves_by_word() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "foo bar baz");
    b.handle_key(press_c(KeyCode::Char('a')));
    b.handle_key(press_a(KeyCode::Char('f')));
    // Should be at column 4 (start of "bar")
    assert!(b.cursor().1 >= 3, "cursor {:?}", b.cursor());
    b.handle_key(press_a(KeyCode::Char('b')));
    assert!(b.cursor().1 <= 4);
}

#[test]
fn ctrl_d_on_empty_exits() {
    let mut b = TextBuffer::new();
    assert!(matches!(
        b.handle_key(press_c(KeyCode::Char('d'))),
        Action::Exit
    ));
}

#[test]
fn ctrl_d_on_nonempty_deletes_forward() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "ab");
    b.handle_key(press_c(KeyCode::Char('a'))); // cursor to 0
    b.handle_key(press_c(KeyCode::Char('d')));
    assert_eq!(b.as_string(), "b");
}

#[test]
fn ctrl_c_returns_cancel() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "x");
    assert!(matches!(
        b.handle_key(press_c(KeyCode::Char('c'))),
        Action::Cancel
    ));
}

/// Fish-style: a run of word chars is one undo unit. Typing "abc"
/// then undo goes straight back to empty.
#[test]
fn undo_coalesces_word_run() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "abc");
    b.handle_key(press_c(KeyCode::Char('z')));
    assert_eq!(b.as_string(), "");
}

/// Typing "hello world" — 2 undo units per PI's rule (each space
/// snapshots before itself and the following word coalesces with it).
#[test]
fn undo_hello_world_two_units() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "hello world");
    b.handle_key(press_c(KeyCode::Char('z')));
    assert_eq!(b.as_string(), "hello");
    b.handle_key(press_c(KeyCode::Char('z')));
    assert_eq!(b.as_string(), "");
}

/// Ctrl+- and Ctrl+_ are aliases for undo (PI + Emacs conventions).
#[test]
fn undo_ctrl_minus_and_underscore() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "abc def");
    b.handle_key(press_c(KeyCode::Char('-')));
    assert_eq!(b.as_string(), "abc");
    b.handle_key(press_c(KeyCode::Char('_')));
    assert_eq!(b.as_string(), "");
}

/// Cursor motion resets coalescing — typing after moving should
/// start a new undo unit, not merge with what came before.
#[test]
fn cursor_motion_breaks_coalesce() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "abc");
    b.handle_key(press_c(KeyCode::Char('a'))); // home
    type_str(&mut b, "X");
    // Now: "Xabc". Undo should remove just "X", not "Xabc".
    b.handle_key(press_c(KeyCode::Char('z')));
    assert_eq!(b.as_string(), "abc");
}

/// Backspace is always its own snapshot — undoing after backspace
/// restores the deleted char, not the whole preceding word run.
#[test]
fn backspace_is_own_undo_unit() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "abc");
    b.handle_key(press(KeyCode::Backspace));
    // "ab" now. Undo restores "abc".
    b.handle_key(press_c(KeyCode::Char('z')));
    assert_eq!(b.as_string(), "abc");
}

fn submit(b: &mut TextBuffer, s: &str) {
    type_str(b, s);
    b.handle_key(press(KeyCode::Enter));
}

#[test]
fn history_up_on_empty_buffer_loads_last() {
    let mut b = TextBuffer::new();
    submit(&mut b, "hello");
    submit(&mut b, "world");
    // Buffer empty now — Up brings back "world".
    b.handle_key(press(KeyCode::Up));
    assert_eq!(b.as_string(), "world");
    // Up again → "hello"
    b.handle_key(press(KeyCode::Up));
    assert_eq!(b.as_string(), "hello");
    // Up at oldest → no-op
    b.handle_key(press(KeyCode::Up));
    assert_eq!(b.as_string(), "hello");
}

#[test]
fn history_down_walks_forward_and_restores_draft() {
    let mut b = TextBuffer::new();
    submit(&mut b, "one");
    submit(&mut b, "two");
    // Start typing something, then recall + go back forward.
    type_str(&mut b, "draft");
    // On the first (only) line, Up opens history wherever the cursor is.
    b.handle_key(press(KeyCode::Up));
    assert_eq!(b.as_string(), "two");
    b.handle_key(press(KeyCode::Down));
    // Past the newest → draft restored.
    assert_eq!(b.as_string(), "draft");
}

#[test]
fn history_dedups_consecutive_submits() {
    let mut b = TextBuffer::new();
    submit(&mut b, "same");
    submit(&mut b, "same");
    submit(&mut b, "different");
    // History should be ["same", "different"] — the duplicate dropped.
    b.handle_key(press(KeyCode::Up));
    assert_eq!(b.as_string(), "different");
    b.handle_key(press(KeyCode::Up));
    assert_eq!(b.as_string(), "same");
}

#[test]
fn typing_while_in_history_exits_history_mode() {
    let mut b = TextBuffer::new();
    submit(&mut b, "first");
    submit(&mut b, "second");
    b.handle_key(press(KeyCode::Up));
    assert_eq!(b.as_string(), "second");
    // Edit the recalled text — should exit history so Down doesn't
    // wipe the edits.
    type_str(&mut b, "-edit");
    assert_eq!(b.as_string(), "second-edit");
    b.handle_key(press(KeyCode::Down));
    // No effect (history_index is None) — edits stay.
    assert_eq!(b.as_string(), "second-edit");
}

#[test]
fn history_caps_at_100() {
    let mut b = TextBuffer::new();
    for i in 0..120 {
        submit(&mut b, &format!("cmd-{i}"));
    }
    // History holds the newest 100. Up 100 times reaches cmd-20.
    for _ in 0..100 {
        b.handle_key(press(KeyCode::Up));
    }
    assert_eq!(b.as_string(), "cmd-20");
}

#[test]
fn slash_reports_action() {
    let mut b = TextBuffer::new();
    let a = b.handle_key(press(KeyCode::Char('/')));
    assert!(matches!(a, Action::SlashChanged(ref s) if s == "/"));
    let a = b.handle_key(press(KeyCode::Char('c')));
    assert!(matches!(a, Action::SlashChanged(ref s) if s == "/c"));
}

#[test]
fn history_persists_to_disk() {
    let dir = std::env::temp_dir().join("nanopi-textbuffer-test");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("test-history.txt");
    let _ = std::fs::remove_file(&path);

    // Submit entries — should persist to disk.
    let mut b = TextBuffer::with_history(path.clone());
    submit(&mut b, "alpha");
    submit(&mut b, "beta");
    submit(&mut b, "gamma");

    // Verify the file was written: one JSON string per line.
    let contents = std::fs::read_to_string(&path).expect("history file should exist");
    let lines: Vec<&str> = contents.lines().collect();
    assert_eq!(lines, vec!["\"alpha\"", "\"beta\"", "\"gamma\""]);

    // Load a fresh buffer from the same path — should recall history.
    let mut b2 = TextBuffer::with_history(path.clone());
    b2.handle_key(press(KeyCode::Up));
    assert_eq!(b2.as_string(), "gamma");
    b2.handle_key(press(KeyCode::Up));
    assert_eq!(b2.as_string(), "beta");
    b2.handle_key(press(KeyCode::Up));
    assert_eq!(b2.as_string(), "alpha");

    // Cleanup.
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
}

/// A multi-line prompt comes back as ONE entry with its newlines,
/// and two buffers sharing a file (two nanopi windows) both add to
/// it rather than the later one overwriting the earlier.
#[test]
fn shared_history_keeps_multiline_entries_and_concurrent_writers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.jsonl");
    let mut a = TextBuffer::with_history(path.clone());
    let mut b = TextBuffer::with_history(path.clone());
    a.insert_str("line one\nline two");
    a.handle_key(press(KeyCode::Enter));
    submit(&mut b, "from window b");
    submit(&mut a, "from window a");

    let mut fresh = TextBuffer::with_history(path.clone());
    fresh.handle_key(press(KeyCode::Up));
    assert_eq!(fresh.as_string(), "from window a");
    fresh.handle_key(press(KeyCode::Up));
    assert_eq!(fresh.as_string(), "from window b");
    fresh.handle_key(press(KeyCode::Up));
    assert_eq!(fresh.as_string(), "line one\nline two");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

/// The file only ever grows by appends; loading trims it back to the
/// cap once it is well past it, keeping the newest entries.
/// Up/Down move between the lines of multi-line input; history only
/// takes over at the first / last line.
#[test]
fn arrows_move_between_lines_before_reaching_history() {
    let mut b = TextBuffer::new();
    submit(&mut b, "older");
    b.insert_str("first line\nsecond\nthird line");
    assert_eq!(b.cursor(), (2, 10));
    b.handle_key(press(KeyCode::Up));
    assert_eq!(b.cursor(), (1, 6), "column clamped to the shorter line");
    b.handle_key(press(KeyCode::Up));
    assert_eq!(b.cursor(), (0, 6), "column kept where the line allows");
    b.handle_key(press(KeyCode::Down));
    b.handle_key(press(KeyCode::Down));
    assert_eq!(b.cursor(), (2, 6));
    b.handle_key(press(KeyCode::Down));
    assert_eq!(b.cursor(), (2, 10), "last line: to its end");
    assert_eq!(b.history_position(), None, "Down never opens history");
    // On the first line, Up opens history at once, from any column.
    b.handle_key(press(KeyCode::Up));
    b.handle_key(press(KeyCode::Up));
    assert_eq!(b.cursor().0, 0);
    assert_eq!(
        b.as_string(),
        "first line\nsecond\nthird line",
        "still the draft"
    );
    b.handle_key(press(KeyCode::Up));
    assert_eq!(b.as_string(), "older");
    assert_eq!(b.history_position(), Some((1, 1)));
    b.handle_key(press(KeyCode::Down));
    assert_eq!(
        b.as_string(),
        "first line\nsecond\nthird line",
        "draft restored"
    );
    assert_eq!(b.history_position(), None);
}

/// A recalled multi-line entry can be walked line by line, and the
/// position reads oldest-first.
#[test]
fn recalled_multiline_entries_are_navigable() {
    let mut b = TextBuffer::new();
    submit(&mut b, "one");
    b.insert_str("a\nb\nc");
    b.handle_key(press(KeyCode::Enter));
    submit(&mut b, "three");
    b.handle_key(press(KeyCode::Up));
    assert_eq!(b.history_position(), Some((3, 3)));
    b.handle_key(press(KeyCode::Up));
    assert_eq!(
        (b.as_string().as_str(), b.history_position()),
        ("a\nb\nc", Some((2, 3)))
    );
    b.handle_key(press(KeyCode::Up));
    assert_eq!(b.cursor().0, 1, "inside the recalled entry");
    b.handle_key(press(KeyCode::Up));
    assert_eq!(b.cursor().0, 0, "its first line");
    b.handle_key(press(KeyCode::Up));
    assert_eq!(
        (b.as_string().as_str(), b.history_position()),
        ("one", Some((1, 3)))
    );
}

/// The file never grows past the cap: every submit past it rolls the
/// oldest entry off.
#[test]
fn history_file_never_exceeds_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.jsonl");
    let mut w = TextBuffer::with_history(path.clone());
    for i in 0..(HISTORY_CAP + 7) {
        submit(&mut w, &format!("p{i}"));
        let lines = std::fs::read_to_string(&path).unwrap().lines().count();
        assert!(lines <= HISTORY_CAP, "{lines} lines after {i}");
    }
    let fresh = TextBuffer::with_history(path.clone());
    assert_eq!(fresh.history.first().unwrap(), "p7");
    assert_eq!(
        fresh.history.last().unwrap(),
        &format!("p{}", HISTORY_CAP + 6)
    );
}

#[test]
fn history_file_is_trimmed_to_the_cap_on_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.jsonl");
    let mut w = TextBuffer::with_history(path.clone());
    for i in 0..(2 * HISTORY_CAP + 5) {
        submit(&mut w, &format!("p{i}"));
    }
    let loaded = TextBuffer::with_history(path.clone());
    assert_eq!(loaded.history.len(), HISTORY_CAP);
    assert_eq!(
        loaded.history.last().unwrap(),
        &format!("p{}", 2 * HISTORY_CAP + 4)
    );
    let lines = std::fs::read_to_string(&path).unwrap().lines().count();
    assert_eq!(lines, HISTORY_CAP, "file rewritten down to the cap");
}

/// Regression: a bracketed paste arrives with the terminal's own
/// line endings, and in raw mode that means bare CR. All three
/// encodings must produce the same rows, with no stray control
/// characters left behind.
#[test]
fn paste_normalizes_line_endings_and_tabs() {
    for src in ["a\nb\nc", "a\r\nb\r\nc", "a\rb\rc", "a\r\nb\rc"] {
        let mut b = TextBuffer::new();
        b.insert_str(src);
        assert_eq!(
            b.lines(),
            &["a".to_string(), "b".into(), "c".into()],
            "paste of {src:?} produced wrong rows"
        );
    }

    // Tabs expand to four spaces, matching PI's normalizeText.
    let mut b = TextBuffer::new();
    b.insert_str("a\tb");
    assert_eq!(b.as_string(), "a    b");

    // Cursor lands after the last inserted char, not mid-CR.
    let mut b = TextBuffer::new();
    b.insert_str("ab\rcd");
    assert_eq!(b.cursor(), (1, 2));
}

/// Pins the paste path against prefix loss: `insert_str` — the only
/// thing crossterm's `Event::Paste` feeds (`app.input.insert_str(&s)`
/// in the TUI event loop) — must carry every byte of the payload
/// into the buffer verbatim, whatever it starts with. The reported
/// bug (`␣/tmp/…` rendering as `p/…`) was a display bug plus a
/// palette misfire, NOT buffer mutation; this test fails the day
/// anything on the insert path starts eating characters.
#[test]
fn paste_preserves_payload_bytes_verbatim() {
    let cases = [
        // The reported shape: leading space + clipboard image path.
        " /tmp/nexusterm-paste-3ce42b5f-9d1a-4c07-b1e2-8a6f5d3c11aa.png",
        "  /tmp/nexusterm-paste-x.png",
        "/tmp/nexusterm-paste-x.png",
        // Slash-command-shaped and prose payloads must not be
        // rewritten either: paste is not the place to decide intent.
        "/compact",
        "//escaped",
        "one two three",
        // Only CR/CR-LF/TAB normalization is allowed to rewrite
        // bytes; the single-line payload below must survive as-is.
        " leading and trailing  ",
    ];
    for src in cases {
        let mut b = TextBuffer::new();
        b.insert_str(src);
        assert_eq!(
            b.as_string(),
            src,
            "paste payload was mutated in the buffer: {src:?} -> {:?}",
            b.as_string()
        );
    }
    // Mid-line insert (cursor after typing) must not drop bytes
    // either — the user's report is a LOST PREFIX, so pin the
    // prefix around an insertion point too.
    let mut b = TextBuffer::new();
    type_str(&mut b, "abc ");
    b.insert_str("/tmp/nexusterm-paste-x.png");
    assert_eq!(b.as_string(), "abc /tmp/nexusterm-paste-x.png");
    // And a paste typed "before" existing text keeps both sides.
    let mut b = TextBuffer::new();
    type_str(&mut b, "tail");
    for _ in 0..4 {
        b.handle_key(press(KeyCode::Left));
    }
    b.insert_str("/tmp/head ");
    assert_eq!(b.as_string(), "/tmp/head tail");
}

/// ↑ on the first line pulls waiting steering messages out of the
/// pending ledger and puts them, in order, in front of whatever
/// was already in the editor — the draft stays, the cursor lands
/// at the end of the retrieved text (that is what gets edited),
/// and history mode is left behind because the buffer is being
/// edited now, not recalled.
#[test]
fn prepend_text_puts_retrieved_lines_before_the_draft() {
    let mut b = TextBuffer::new();
    type_str(&mut b, "draft");
    b.prepend_text("first\nsecond");
    assert_eq!(
        b.as_string(),
        "first\nsecond\ndraft",
        "original order, draft untouched behind"
    );
    assert_eq!(
        b.cursor(),
        (1, "second".len()),
        "cursor at the end of the retrieved text, on the line above the draft"
    );

    // Into an empty editor: exactly the retrieved text, no
    // trailing empty line to submit by accident.
    let mut fresh = TextBuffer::new();
    fresh.prepend_text("only one");
    assert_eq!(fresh.as_string(), "only one");
    assert_eq!(fresh.cursor(), (0, "only one".len()));

    // Prepending while a recalled history entry is showing exits
    // history mode — Down must not clobber the retrieved text.
    let mut browsing = TextBuffer::new();
    browsing.push_history("older prompt");
    browsing.handle_key(press(KeyCode::Up));
    assert!(
        browsing.history_position().is_some(),
        "precondition: browsing history"
    );
    browsing.prepend_text("taken back");
    assert_eq!(
        browsing.history_position(),
        None,
        "editing exits history mode"
    );
    assert_eq!(browsing.as_string(), "taken back\nolder prompt");
}

// ─── Paste chips ───────────────────────────────────────────────

fn long_text() -> String {
    (1..=6)
        .map(|i| format!("line {i}\twith tab"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn short_paste_stays_plain_text() {
    let mut b = TextBuffer::new();
    b.paste("one\ntwo\nthree\nfour"); // 4 lines, under both thresholds
    assert!(!b.has_chips());
    assert_eq!(b.lines().len(), 4);
    // Same as insert_str: tabs still expand for plain pastes.
    let mut c = TextBuffer::new();
    c.paste("a\tb");
    assert_eq!(c.as_string(), "a    b");
}

#[test]
fn long_paste_shows_a_chip_and_submits_the_original_bytes() {
    let raw = long_text();
    let mut b = TextBuffer::new();
    type_str(&mut b, "see: ");
    b.paste(&raw);
    type_str(&mut b, " ok");
    let (shown, cur) = b.display();
    assert_eq!(shown, vec!["see: [paste#1 · 6 lines] ok".to_string()]);
    assert_eq!(
        cur,
        (0, shown[0].len()),
        "cursor at the end of the shown text"
    );
    // Enter submits the exact original, tabs and all.
    match b.handle_key(press(KeyCode::Enter)) {
        Action::Submit(s) => assert_eq!(s, format!("see: {raw} ok")),
        other => panic!("{other:?}"),
    }
    assert!(b.is_empty() && !b.has_chips());
}

#[test]
fn char_threshold_makes_a_chip_and_crlf_is_normalized() {
    let one_line = "x".repeat(PASTE_CHIP_MIN_CHARS);
    let mut b = TextBuffer::new();
    b.paste(&one_line);
    assert_eq!(b.display().0, vec!["[paste#1 · 1 line]".to_string()]);
    assert_eq!(b.as_string(), one_line);
    let mut b = TextBuffer::new();
    b.paste(&"x".repeat(PASTE_CHIP_MIN_CHARS - 1));
    assert!(!b.has_chips(), "one char under the threshold stays text");
    let mut b = TextBuffer::new();
    b.paste("a\r\nb\rc\nd\ne");
    assert_eq!(
        b.as_string(),
        "a\nb\nc\nd\ne",
        "CR/CRLF normalized inside a chip too"
    );
    assert_eq!(b.display().0, vec!["[paste#1 · 5 lines]".to_string()]);
}

#[test]
fn chips_are_numbered_per_kind_and_reset_on_clear() {
    let mut b = TextBuffer::new();
    b.paste(&long_text());
    b.paste_image("/tmp/a.png");
    b.paste(&long_text());
    b.paste_image("/tmp/b.png");
    assert_eq!(
        b.display().0,
        vec!["[paste#1 · 6 lines][image#1][paste#2 · 6 lines][image#2]".to_string()]
    );
    assert_eq!(
        b.as_string(),
        format!("{}/tmp/a.png{}/tmp/b.png", long_text(), long_text())
    );
    b.clear();
    b.paste_image("/tmp/c.png");
    assert_eq!(b.display().0, vec!["[image#1]".to_string()]);
}

#[test]
fn cursor_moves_over_and_deletes_a_chip_as_one_unit() {
    let raw = long_text();
    let mut b = TextBuffer::new();
    type_str(&mut b, "a");
    b.paste(&raw);
    type_str(&mut b, "b");
    // Left x2 puts the cursor before the chip: one Left per unit.
    b.handle_key(press(KeyCode::Left));
    b.handle_key(press(KeyCode::Left));
    let (shown, cur) = b.display();
    assert_eq!(&shown[0][..cur.1], "a", "cursor sits at the chip's start");
    // Right steps over the WHOLE chip.
    b.handle_key(press(KeyCode::Right));
    let (shown, cur) = b.display();
    assert_eq!(&shown[0][cur.1..], "b");
    // Backspace removes the entire chip, nothing of the original left.
    b.handle_key(press(KeyCode::Backspace));
    assert_eq!(b.as_string(), "ab");
    assert!(b.display().0[0] == "ab");

    // Delete at the chip removes it whole too.
    let mut b = TextBuffer::new();
    b.paste(&raw);
    type_str(&mut b, "z");
    b.handle_key(press(KeyCode::Home));
    b.handle_key(press(KeyCode::Delete));
    assert_eq!(b.as_string(), "z");
}

#[test]
fn undo_restores_a_deleted_chip_with_its_original() {
    let raw = long_text();
    let mut b = TextBuffer::new();
    b.paste(&raw);
    b.handle_key(press(KeyCode::Backspace));
    assert!(b.is_empty());
    b.handle_key(press_c(KeyCode::Char('z')));
    assert_eq!(b.as_string(), raw);
    assert_eq!(b.display().0, vec!["[paste#1 · 6 lines]".to_string()]);
}

#[test]
fn kill_and_yank_carry_the_original_text() {
    let raw = long_text();
    let mut b = TextBuffer::new();
    b.paste(&raw);
    b.handle_key(press_c(KeyCode::Char('u'))); // kill to line start: takes the chip
    assert!(b.is_empty());
    b.handle_key(press_c(KeyCode::Char('y')));
    assert_eq!(
        b.as_string(),
        raw,
        "yank restores the exact text (as plain lines)"
    );
    assert_eq!(b.lines().len(), 6);
}

#[test]
fn outside_text_cannot_forge_a_chip() {
    let forged = format!("a{}b", char::from_u32(CHIP_BASE).unwrap());
    let mut b = TextBuffer::new();
    b.insert_str(&forged);
    b.paste(&forged);
    b.prepend_text(&forged);
    type_str(&mut b, &forged);
    assert!(!b.has_chips());
    assert!(!b.as_string().chars().any(is_chip_char));
}

#[test]
fn history_recall_and_retrieval_keep_the_original() {
    let raw = long_text();
    let mut b = TextBuffer::new();
    b.paste(&raw);
    match b.handle_key(press(KeyCode::Enter)) {
        Action::Submit(s) => assert_eq!(s, raw),
        other => panic!("{other:?}"),
    }
    // Recorded verbatim; Up brings the original back as plain text.
    b.handle_key(press(KeyCode::Up));
    assert_eq!(b.as_string(), raw);

    // ↑ retrieval prepends plain text in front of a chip-bearing draft
    // without losing either.
    let mut b = TextBuffer::new();
    b.paste(&raw);
    b.prepend_text("taken back");
    assert_eq!(b.as_string(), format!("taken back\n{raw}"));
    assert_eq!(b.cursor(), (0, "taken back".len()));
    assert!(b.has_chips(), "the draft's chip survives the prepend");
    assert_eq!(
        b.display().0,
        vec!["taken back".to_string(), "[paste#1 · 6 lines]".to_string()]
    );
}

#[test]
fn a_chip_first_buffer_is_not_a_slash_command() {
    let mut b = TextBuffer::new();
    b.paste(&format!("/compact\n{}", long_text()));
    assert!(b.starts_with_chip());
    // Typing before it makes the buffer start with text again.
    let mut c = TextBuffer::new();
    type_str(&mut c, "x");
    c.paste(&long_text());
    assert!(!c.starts_with_chip());
}
