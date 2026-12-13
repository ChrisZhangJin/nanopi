use super::*;

fn items() -> Vec<MenuItem<&'static str>> {
    vec![
        MenuItem::new("compact", "Force context compaction", "/compact"),
        MenuItem::new("exit", "Leave the session", "/exit"),
        MenuItem::new("quit", "Leave the session", "/quit"),
        MenuItem::new("model", "Change model", "/model"),
    ]
}

#[test]
fn filter_by_label_substring() {
    let mut m = MenuState::new(items());
    m.set_filter("q");
    let vis = m.visible();
    assert_eq!(vis.len(), 1);
    assert_eq!(vis[0].label, "quit");
}

#[test]
fn filter_matches_description() {
    let mut m = MenuState::new(items());
    m.set_filter("Leave");
    // Both exit + quit have "Leave" in description
    assert_eq!(m.visible().len(), 2);
}

#[test]
fn empty_filter_shows_all() {
    let m = MenuState::new(items());
    assert_eq!(m.visible().len(), 4);
}

/// Regression: an exact label hit must outrank another item that
/// merely mentions the query in its description, no matter which
/// one was declared first. This is the `/settings` bug — typing it
/// preselected `/reload`, because "Reload skills, config, settings"
/// contains "settings" and `/reload` is declared earlier.
#[test]
fn exact_label_outranks_description_mention() {
    let m = |f: &str| {
        let mut m = MenuState::new(vec![
            MenuItem::new("/reload", "Reload skills, config, settings", "r"),
            MenuItem::new("/settings", "Show interaction settings", "s"),
        ]);
        m.set_filter(f);
        m.selected().unwrap().label
    };
    assert_eq!(m("settings"), "/settings");
    // Still finds the description-only match when nothing else does.
    assert_eq!(m("config"), "/reload");
}

/// A prefix hit beats a mid-string hit, which beats a description
/// hit — regardless of declaration order.
#[test]
fn ranks_prefix_above_substring_above_description() {
    let mut m = MenuState::new(vec![
        MenuItem::new("/unrelated", "mentions new in passing", "d"),
        MenuItem::new("/renew", "mid-string hit", "s"),
        MenuItem::new("/new", "exact hit", "e"),
        MenuItem::new("/newer", "prefix hit", "p"),
    ]);
    m.set_filter("new");
    let order: Vec<&str> = m.visible().iter().map(|i| i.label.as_str()).collect();
    assert_eq!(order, ["/new", "/newer", "/renew", "/unrelated"]);
}

#[test]
fn nav_wraps() {
    let mut m = MenuState::new(items());
    assert_eq!(m.cursor(), 0);
    m.move_up();
    // wrapped to last
    assert_eq!(m.cursor(), 3);
    m.move_down();
    // wrapped to 0
    assert_eq!(m.cursor(), 0);
}

#[test]
fn enter_selects() {
    let mut m = MenuState::new(items());
    let k = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    match m.handle_key(k) {
        MenuAction::Chosen(p) => assert_eq!(p, "/compact"),
        _ => panic!(),
    }
}

#[test]
fn tab_fills_without_committing() {
    let mut m = MenuState::new(items());
    let k = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
    match m.handle_key(k) {
        MenuAction::Filled(label) => assert_eq!(label, "compact"),
        other => panic!("expected Filled, got {other:?}"),
    }
}

#[test]
fn esc_cancels() {
    let mut m = MenuState::new(items());
    let k = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(m.handle_key(k), MenuAction::Cancel));
}

#[test]
fn cursor_clamps_after_filter_shrinks() {
    let mut m = MenuState::new(items());
    m.move_down();
    m.move_down();
    m.move_down();
    assert_eq!(m.cursor(), 3);
    // Filter down to 1
    m.set_filter("compact");
    assert_eq!(m.visible().len(), 1);
    assert_eq!(m.cursor(), 0);
}

#[test]
fn empty_visible_no_selection() {
    let mut m = MenuState::new(items());
    m.set_filter("zzz-nonexistent");
    assert!(m.is_empty());
    assert!(m.selected().is_none());
}

// ─── free-text menus (the /model picker) ────────────────────────

/// A normal menu must ignore typed characters — the slash palette's
/// filter is driven externally, and swallowing keystrokes here would
/// desync it from the input buffer.
#[test]
fn typing_only_edits_the_filter_in_free_text_mode() {
    let press = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

    let mut plain = MenuState::new(items());
    plain.handle_key(press('q'));
    assert_eq!(plain.filter(), "", "plain menu must not capture typing");
    assert_eq!(plain.visible().len(), 4);

    let mut free = MenuState::new(items()).with_free_text();
    free.handle_key(press('q'));
    assert_eq!(free.filter(), "q");
    assert_eq!(free.visible().len(), 1);
    assert_eq!(free.visible()[0].label, "quit");

    free.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    assert_eq!(free.filter(), "");
    assert_eq!(free.visible().len(), 4);
}

/// `j`/`k` are navigation keys on a plain menu and ordinary letters on
/// a free-text one, where they must reach the filter.
#[test]
fn jk_navigate_plain_menus_but_type_into_free_text_ones() {
    let press = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    let mut plain = MenuState::new(items());
    plain.handle_key(press('j'));
    assert_eq!(plain.cursor(), 1);
    plain.handle_key(press('k'));
    assert_eq!(plain.cursor(), 0);

    let mut free = MenuState::new(vec![
        MenuItem::new("kimi-k2", "", 1),
        MenuItem::new("claude", "", 2),
    ])
    .with_free_text();
    free.handle_key(press('k'));
    free.handle_key(press('i'));
    assert_eq!(free.filter(), "ki");
    assert_eq!(free.visible().len(), 1);
    // Arrow keys still move.
    free.set_filter("");
    free.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(free.cursor(), 1);
}

/// Enter on a filter that matches nothing yields the raw text, so an
/// id missing from the catalogue is still reachable. This is the
/// escape hatch the old closed-set picker lacked.
#[test]
fn enter_with_no_match_returns_raw_filter() {
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

    let mut free = MenuState::new(items()).with_free_text();
    for c in "MiniMax-M9".chars() {
        free.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    assert!(free.visible().is_empty());
    match free.handle_key(enter) {
        MenuAction::ChosenRaw(s) => assert_eq!(s, "MiniMax-M9"),
        other => panic!("expected ChosenRaw, got {other:?}"),
    }

    // A match still wins over the raw filter.
    let mut free = MenuState::new(items()).with_free_text();
    free.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
    match free.handle_key(enter) {
        MenuAction::Chosen(p) => assert_eq!(p, "/quit"),
        other => panic!("expected Chosen, got {other:?}"),
    }

    // Without free-text, Enter on no match stays a no-op.
    let mut plain = MenuState::new(items());
    plain.set_filter("zzz");
    assert!(matches!(plain.handle_key(enter), MenuAction::Nothing));
}

/// A filter-only menu filters as you type but never invents a value:
/// Enter on no match is a no-op, and the filter is still shown.
#[test]
fn filter_only_menu_filters_but_never_returns_raw_text() {
    let press = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let mut m = MenuState::new(items()).with_filter_only();
    assert!(m.owns_filter() && !m.is_free_text());
    m.handle_key(press('q'));
    assert_eq!(m.visible().len(), 1);
    assert!(matches!(m.handle_key(enter), MenuAction::Chosen("/quit")));
    m.handle_key(press('z'));
    assert!(m.visible().is_empty());
    assert!(matches!(m.handle_key(enter), MenuAction::Nothing));
    assert_eq!(m.filter(), "qz");
}
