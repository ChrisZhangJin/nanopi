use super::*;
use crate::mode::agent_panel::Focus;
use crate::mode::tui::tests::{mkapp, seed_input};

/// todo-0.19.1 #2: a terminal that speaks the kitty keyboard protocol
/// reports Command+↑/↓ as crossterm `SUPER`. Under Panel focus it pages
/// the agent panel exactly like Shift+↑/↓; under Console focus nothing
/// is claimed (the input keeps its keys); plain ↑/↓ still scroll one
/// row under Panel focus.
#[test]
fn super_arrows_page_the_panel_and_console_focus_is_never_hijacked() {
    let sup = |code| KeyEvent::new(code, KeyModifiers::SUPER);
    let shift = |code| KeyEvent::new(code, KeyModifiers::SHIFT);
    let plain = |code| KeyEvent::new(code, KeyModifiers::NONE);

    let mut app = mkapp();
    app.agent_panel_id = Some("a1".into());
    app.agent_focus = Focus::Panel;
    assert!(matches!(
        interpret_key(&mut app, sup(KeyCode::Up)),
        KeyAction::ScrollAgentPanel(1)
    ));
    assert!(matches!(
        interpret_key(&mut app, sup(KeyCode::Down)),
        KeyAction::ScrollAgentPanel(-1)
    ));
    // The portable alternative keeps working.
    assert!(matches!(
        interpret_key(&mut app, shift(KeyCode::Up)),
        KeyAction::ScrollAgentPanel(1)
    ));
    // Plain arrows scroll one row at a time, not page.
    assert!(matches!(
        interpret_key(&mut app, plain(KeyCode::Up)),
        KeyAction::ScrollAgentPanelLines(1)
    ));

    // Console focus: the keys belong to the input again.
    app.agent_focus = Focus::Console;
    for k in [
        sup(KeyCode::Up),
        sup(KeyCode::Down),
        shift(KeyCode::Up),
        shift(KeyCode::Down),
    ] {
        let got = interpret_key(&mut app, k);
        assert!(
            !matches!(got, KeyAction::ScrollAgentPanel(_)),
            "Console focus must not scroll the panel on {k:?}: {got:?}"
        );
    }
}

/// todo-0.19.1 #2: `d` toggles the Timeline detail only while the
/// panel has the keyboard; under Console focus it is typed as usual.
#[test]
fn d_toggles_panel_detail_only_under_panel_focus() {
    let d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE);
    let mut app = mkapp();
    app.agent_panel_id = Some("a1".into());
    app.agent_focus = Focus::Panel;
    assert!(matches!(
        interpret_key(&mut app, d),
        KeyAction::ToggleAgentPanelDetail
    ));
    assert_eq!(app.input.as_string(), "");

    app.agent_focus = Focus::Console;
    let got = interpret_key(&mut app, d);
    assert!(
        !matches!(got, KeyAction::ToggleAgentPanelDetail),
        "Console focus keeps `d`: {got:?}"
    );
    assert_eq!(app.input.as_string(), "d");
}

/// Alt+D discards the newest unsent prompt when the editor is empty;
/// with text in the editor the key is not intercepted at all and
/// falls through to the buffer (nothing is dropped).
#[test]
fn alt_d_discards_the_newest_unsent_prompt_only_from_an_empty_editor() {
    let alt_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT);

    // Empty editor: newest (back of the deque) is dropped first.
    let mut app = mkapp();
    app.recovered_chats.push_back("older".into());
    app.recovered_chats.push_back("newest".into());
    assert!(matches!(interpret_key(&mut app, alt_d), KeyAction::Nothing));
    assert_eq!(app.recovered_chats.len(), 1);
    assert_eq!(
        app.recovered_chats.back().map(String::as_str),
        Some("older")
    );
    assert_eq!(app.input.as_string(), "");
    interpret_key(&mut app, alt_d);
    assert!(app.recovered_chats.is_empty());
    // All dropped: the hint has nothing to show and the key is inert.
    assert!(matches!(interpret_key(&mut app, alt_d), KeyAction::Nothing));

    // Nothing saved: not intercepted — the editor keeps handling it.
    let mut app = mkapp();
    let _ = interpret_key(&mut app, alt_d);
    assert_eq!(
        app.input.as_string(),
        "d",
        "Alt+D with nothing saved is typed as usual"
    );

    // Non-empty editor: not intercepted either, and nothing dropped.
    let mut app = mkapp();
    app.recovered_chats.push_back("keep me".into());
    seed_input(&mut app, "mid-sentence");
    let _ = interpret_key(&mut app, alt_d);
    assert_eq!(app.recovered_chats.len(), 1);
    assert_eq!(app.input.as_string(), "mid-sentenced");
}

/// Alt+R keeps working next to Alt+D: restore takes the newest draft
/// out of the stack into the editor.
#[test]
fn alt_r_still_restores_after_alt_d_was_added() {
    let alt_r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT);
    let mut app = mkapp();
    app.recovered_chats.push_back("first".into());
    app.recovered_chats.push_back("second".into());
    assert!(matches!(interpret_key(&mut app, alt_r), KeyAction::Nothing));
    assert_eq!(app.input.as_string(), "second");
    assert_eq!(app.recovered_chats.len(), 1);
}
