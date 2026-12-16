use super::*;
use crate::tool::ask_user::parse_questions;
use serde_json::json;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn press(v: &mut AskView, codes: &[KeyCode]) -> AskEvent {
    let mut last = AskEvent::None;
    for c in codes {
        last = v.handle_key(key(*c));
    }
    last
}

pub(crate) fn view() -> AskView {
    let qs = parse_questions(&json!({"questions": [
        {"id": "db", "title": "Database", "question": "Which database?", "multi_select": false,
         "options": [
            {"id": "pg", "label": "Postgres", "description": "Relational", "preview": "CREATE TABLE t (id int);"},
            {"id": "sq", "label": "SQLite"}
         ], "recommended": "sq", "allow_other": true},
        {"id": "feat", "title": "Features", "question": "Which features?", "multi_select": true,
         "options": [{"id": "a", "label": "Auth"}, {"id": "b", "label": "Billing"}, {"id": "c", "label": "Chat"}],
         "allow_other": true}
    ]}))
    .unwrap();
    AskView::new(qs)
}

pub(crate) fn render(v: &AskView, w: u16, h: u16) -> String {
    let area = Rect::new(0, 0, w, h);
    let mut buf = Buffer::empty(area);
    v.draw(&mut buf, area);
    (0..h)
        .map(|y| {
            (0..w)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn single_and_multi_select_through_review_to_submit() {
    let mut v = view();
    // Cursor starts on the recommended option; nothing is picked.
    assert_eq!(v.states[0].cursor, 1);
    assert!(!v.answered(0));
    // Enter picks SQLite and moves on.
    assert_eq!(press(&mut v, &[KeyCode::Enter]), AskEvent::None);
    assert_eq!(v.page, 1);
    // Multi: toggle Auth and Chat, untoggle Auth, toggle Billing.
    press(
        &mut v,
        &[
            KeyCode::Char(' '),
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Char(' '),
            KeyCode::Up,
            KeyCode::Up,
            KeyCode::Char(' '),
            KeyCode::Char('2'),
        ],
    );
    assert_eq!(v.states[1].picked, vec![false, true, true]);
    // Enter continues to the review; Submit has focus.
    press(&mut v, &[KeyCode::Enter]);
    assert!(v.on_review());
    assert_eq!(v.focus, ReviewButton::Submit);
    let out = render(&v, 100, 20);
    assert!(
        out.contains("→ SQLite") && out.contains("→ Billing") && out.contains("→ Chat"),
        "{out}"
    );
    assert!(out.contains("[ Submit ]"), "{out}");
    match press(&mut v, &[KeyCode::Enter]) {
        AskEvent::Submit(a) => {
            assert_eq!(
                a["db"],
                Answer {
                    selected: vec!["sq".into()],
                    other: None
                }
            );
            assert_eq!(
                a["feat"],
                Answer {
                    selected: vec!["b".into(), "c".into()],
                    other: None
                }
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn other_text_input_single_and_multi() {
    let mut v = view();
    // Single: digit 3 is the Other row; typing goes into it.
    press(&mut v, &[KeyCode::Char('1'), KeyCode::Char('3')]);
    assert!(v.editing());
    assert!(
        !v.states[0].picked[0],
        "Other replaces a single-select pick"
    );
    for c in "Mongo\u{1b}DB".chars() {
        v.handle_key(key(KeyCode::Char(c)));
    }
    v.paste("\u{1b}[31m x\ny");
    press(&mut v, &[KeyCode::Backspace]);
    // Enter finishes and moves on (a single-select is answered).
    press(&mut v, &[KeyCode::Enter]);
    assert_eq!(v.page, 1);
    assert_eq!(
        v.answers()["db"],
        Answer {
            selected: vec![],
            other: Some("MongoDB[31m x".into())
        }
    );
    // Multi: Other alongside a pick; an empty Other is dropped.
    press(&mut v, &[KeyCode::Char('1'), KeyCode::Char('4')]);
    press(&mut v, &[KeyCode::Esc]);
    assert!(!v.states[1].other_on, "empty Other is not an answer");
    assert!(
        v.confirm_cancel.is_none(),
        "Esc in the text field only stops editing"
    );
    press(
        &mut v,
        &[KeyCode::Char('4'), KeyCode::Char('z'), KeyCode::Enter],
    );
    assert_eq!(v.page, 1, "multi-select stays on its page after editing");
    assert_eq!(
        v.answers()["feat"],
        Answer {
            selected: vec!["a".into()],
            other: Some("z".into())
        }
    );
}

#[test]
fn review_requires_every_answer_and_back_returns() {
    let mut v = view();
    press(&mut v, &[KeyCode::Tab, KeyCode::Tab]);
    assert!(v.on_review());
    assert_eq!(
        v.focus,
        ReviewButton::Back,
        "incomplete: focus starts on Back"
    );
    let out = render(&v, 100, 20);
    assert!(out.contains("not answered"), "{out}");
    // Submit with gaps jumps to the first unanswered question.
    press(&mut v, &[KeyCode::Right, KeyCode::Right]);
    assert_eq!(press(&mut v, &[KeyCode::Enter]), AskEvent::None);
    assert_eq!(v.page, 0);
    assert!(render(&v, 100, 20).contains("needs an answer"));
    // Back from the review returns to the last question.
    press(&mut v, &[KeyCode::Char('1'), KeyCode::Tab, KeyCode::Tab]);
    assert!(v.on_review());
    press(&mut v, &[KeyCode::Left, KeyCode::Left, KeyCode::Enter]);
    assert_eq!(v.page, 1);
}

#[test]
fn esc_cancels_immediately_when_untouched_and_confirms_when_changed() {
    let mut v = view();
    assert_eq!(press(&mut v, &[KeyCode::Esc]), AskEvent::Cancel);
    let mut v = view();
    press(&mut v, &[KeyCode::Char('1')]);
    assert_eq!(press(&mut v, &[KeyCode::Esc]), AskEvent::None);
    assert_eq!(v.confirm_cancel, Some(false));
    assert!(render(&v, 100, 20).contains("Discard your answers"));
    // Enter on "Keep editing" returns to the page with answers kept.
    press(&mut v, &[KeyCode::Enter]);
    assert!(v.confirm_cancel.is_none() && v.answered(0));
    press(&mut v, &[KeyCode::Esc, KeyCode::Right]);
    assert_eq!(press(&mut v, &[KeyCode::Enter]), AskEvent::Cancel);
    // Review's Cancel button asks too; Ctrl-C never asks.
    let mut v = view();
    press(&mut v, &[KeyCode::Char('1')]);
    assert_eq!(
        v.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        AskEvent::Cancel
    );
    // A held Enter never walks through the pages.
    let mut v = view();
    let mut held = key(KeyCode::Enter);
    held.kind = KeyEventKind::Repeat;
    v.handle_key(held);
    assert_eq!(v.page, 0);
}

#[test]
fn preview_and_recommended_marker_render_beside_or_below() {
    let mut v = view();
    press(&mut v, &[KeyCode::Up]);
    let wide = render(&v, 120, 20);
    assert!(wide.contains("★ recommended"), "{wide}");
    assert!(
        wide.contains("│ Preview") && wide.contains("CREATE TABLE t (id int);"),
        "{wide}"
    );
    let narrow = render(&v, 60, 24);
    assert!(
        narrow.contains("── Preview ──") && narrow.contains("CREATE TABLE"),
        "{narrow}"
    );
    press(&mut v, &[KeyCode::Down]);
    assert!(render(&v, 120, 20).contains("no preview for this option"));
    // Tiny areas never panic.
    for (w, h) in [(1, 1), (5, 2), (20, 3), (30, 5)] {
        render(&v, w, h);
    }
}

#[test]
fn hostile_text_renders_inert() {
    let qs = parse_questions(&json!({"questions": [{
        "id": "x", "title": "T\u{1b}[2J", "question": "Q\u{1b}]0;pwned\u{7} **bold** <b>", "multi_select": false,
        "options": [
            {"id": "a", "label": "A\u{1b}[31m", "preview": "\u{1b}[1;1H\u{9b}6n# heading\n```rust\nfn x() {}\n```"},
            {"id": "b", "label": "B"}
        ]}]}))
    .unwrap();
    let v = AskView::new(qs);
    let area = Rect::new(0, 0, 120, 20);
    let mut buf = Buffer::empty(area);
    v.draw(&mut buf, area);
    for y in 0..20 {
        for x in 0..120 {
            let sym = buf[(x, y)].symbol();
            assert!(
                !sym.chars().any(|c| c.is_control()),
                "control char at {x},{y}: {sym:?}"
            );
        }
    }
    let out = render(&v, 120, 20);
    // Markdown stays literal text.
    assert!(
        out.contains("**bold** <b>") && out.contains("# heading") && out.contains("```rust"),
        "{out}"
    );
}

#[test]
fn wrap_plain_keeps_newlines_and_splits_long_words() {
    assert_eq!(wrap_plain("a b c", 3), vec!["a b", "c"]);
    assert_eq!(wrap_plain("x\ny", 10), vec!["x", "y"]);
    assert_eq!(wrap_plain("abcdef", 4), vec!["abcd", "ef"]);
}

// ── T5-4: "Other" is offered by default, and free text round-trips ──

fn view_no_allow_other() -> AskView {
    // No `allow_other` key anywhere: the schema default must still
    // offer "Other" so the user is never forced into preset options.
    let qs = parse_questions(&json!({"questions": [
        {"id": "db", "title": "Database", "question": "Which database?", "multi_select": false,
         "options": [{"id": "pg", "label": "Postgres"}, {"id": "sq", "label": "SQLite"}]}
    ]}))
    .unwrap();
    assert!(
        qs[0].allow_other,
        "omitted allow_other defaults to true: 'Other' is always offered"
    );
    AskView::new(qs)
}

#[test]
fn t5_4_other_appears_without_allow_other_and_text_round_trips_verbatim() {
    let mut v = view_no_allow_other();
    let out = render(&v, 100, 20);
    assert!(out.contains("Other"), "'Other' row is drawn: {out}");
    assert!(out.contains("(type your own answer)"), "{out}");
    // Pick "Other" (digit 3) and type; the text is kept verbatim —
    // pasted content too, minus terminal-hostile control bytes.
    press(&mut v, &[KeyCode::Char('3')]);
    assert!(v.editing());
    for c in "custom«chinese»答案 · plain".chars() {
        v.handle_key(key(KeyCode::Char(c)));
    }
    v.paste(" PASTED");
    press(&mut v, &[KeyCode::Enter]);
    press(&mut v, &[KeyCode::Tab, KeyCode::Tab]);
    match press(&mut v, &[KeyCode::Enter]) {
        AskEvent::Submit(a) => assert_eq!(
            a["db"],
            Answer {
                selected: vec![],
                other: Some("custom«chinese»答案 · plain PASTED".into())
            }
        ),
        other => panic!("{other:?}"),
    }
}

#[test]
fn t5_4_preset_options_still_work_alongside_the_default_other() {
    let mut v = view_no_allow_other();
    // Digit 1 picks Postgres and moves to the review; the preset path
    // is exactly as before the default changed.
    press(&mut v, &[KeyCode::Char('1')]);
    press(&mut v, &[KeyCode::Tab]);
    let out = render(&v, 100, 20);
    assert!(out.contains("→ Postgres"), "{out}");
    match press(&mut v, &[KeyCode::Enter]) {
        AskEvent::Submit(a) => assert_eq!(
            a["db"],
            Answer {
                selected: vec!["pg".into()],
                other: None
            }
        ),
        other => panic!("{other:?}"),
    }
    // An explicit false still hides it.
    let qs = parse_questions(&json!({"questions": [
        {"id": "x", "title": "T", "question": "Q?", "multi_select": false,
         "options": [{"id": "a", "label": "A"}, {"id": "b", "label": "B"}], "allow_other": false}
    ]}))
    .unwrap();
    let v2 = AskView::new(qs);
    assert!(
        !render(&v2, 100, 20).contains("Other"),
        "explicit false: no Other row"
    );
}
