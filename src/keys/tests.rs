use super::*;

#[test]
fn keyspec_parse_ctrl_shift_t_roundtrips() {
    let k: KeySpec = "ctrl+shift+t".parse().unwrap();
    assert_eq!(k.code, KeyCode::Char('t'));
    assert!(k.mods.contains(KeyModifiers::CONTROL));
    assert!(k.mods.contains(KeyModifiers::SHIFT));
    assert_eq!(k.to_string(), "ctrl+shift+t");
}

#[test]
fn keyspec_shift_tab_equals_backtab_char() {
    let user: KeySpec = "shift+tab".parse().unwrap();
    assert_eq!(user.code, KeyCode::Tab);
    assert!(user.mods.contains(KeyModifiers::SHIFT));
}

#[test]
fn keyspec_parses_esc_and_special_keys() {
    assert_eq!("esc".parse::<KeySpec>().unwrap().code, KeyCode::Esc);
    assert_eq!("enter".parse::<KeySpec>().unwrap().code, KeyCode::Enter);
    assert_eq!("space".parse::<KeySpec>().unwrap().code, KeyCode::Char(' '));
    assert_eq!("f".parse::<KeySpec>().unwrap().code, KeyCode::Char('f'));
}

#[test]
fn keyspec_rejects_junk() {
    assert!("foobar".parse::<KeySpec>().is_err());
    assert!("".parse::<KeySpec>().is_err());
}

#[test]
fn default_bindings_match_shifttab_for_thinking() {
    let kb = KeyBindings::default();
    assert!(kb.matches(
        ActionId::ThinkingCycle,
        KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE),
    ));
    assert!(kb.matches(
        ActionId::ThinkingCycle,
        KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT),
    ));
    // The spelling an actual terminal produces, and the one this
    // test used to omit. `ESC [ Z` is what xterm & friends send for
    // Shift+Tab; crossterm 0.28's `parse_csi` maps it to
    // `BackTab + SHIFT` (see its `event/sys/unix/parse.rs`, arm
    // `b'Z'`). With only the two spellings above covered, the
    // default binding was unreachable in every real terminal while
    // this test stayed green — Shift+Tab cycled nothing and only a
    // manual rebind could reach the thinking level at all.
    assert!(
        kb.matches(
            ActionId::ThinkingCycle,
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        ),
        "BackTab+SHIFT is what crossterm reports for a real Shift+Tab"
    );
}

/// Shift+Tab equivalence must not swallow a plain Tab. Tab with no
/// modifiers is a different chord (and is bound elsewhere), so
/// widening the BackTab case must not make it match too.
#[test]
fn plain_tab_does_not_trigger_thinking_cycle() {
    let kb = KeyBindings::default();
    assert!(!kb.matches(
        ActionId::ThinkingCycle,
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
    ));
}

#[test]
fn default_bindings_match_ctrl_j_newline() {
    let kb = KeyBindings::default();
    assert!(kb.matches(
        ActionId::NewlineInInput,
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
    ));
    assert!(!kb.matches(
        ActionId::NewlineInInput,
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
    ));
}

#[test]
fn set_returns_prev_owner_on_conflict() {
    let mut kb = KeyBindings::default();
    let prev = kb.set(
        ActionId::ExpandLastTool,
        KeySpec {
            code: KeyCode::BackTab,
            mods: KeyModifiers::NONE,
        },
    );
    assert_eq!(prev, Some(ActionId::ThinkingCycle));
}

#[test]
fn overrides_are_empty_for_default_bindings() {
    assert!(KeyBindings::default().overrides().is_empty());
}

#[test]
fn default_bindings_match_ctrl_g_toggle_agents_strip() {
    let kb = KeyBindings::default();
    assert!(kb.matches(
        ActionId::ToggleAgentsStrip,
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
    ));
    // Ctrl+O still matches only ExpandLastTool, not the new binding.
    assert!(kb.matches(
        ActionId::ExpandLastTool,
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
    ));
    assert!(!kb.matches(
        ActionId::ToggleAgentsStrip,
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
    ));
}

#[test]
fn no_two_default_bindings_share_a_keyspec() {
    let kb = KeyBindings::default();
    let mut seen: Vec<(ActionId, KeySpec)> = Vec::new();
    for action in ActionId::all() {
        if let Some(spec) = kb.get(*action) {
            for (other_action, other_spec) in &seen {
                assert!(
                    spec != *other_spec,
                    "default KeySpec {:?} is shared between {:?} and {:?}",
                    spec,
                    action,
                    other_action
                );
            }
            seen.push((*action, spec));
        }
    }
}

#[test]
fn toggle_agents_strip_rebinds_like_expand_last_tool() {
    let mut overrides = HashMap::new();
    overrides.insert(
        ActionId::ToggleAgentsStrip,
        KeySpec {
            code: KeyCode::Char('g'),
            mods: KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        },
    );
    let kb = KeyBindings::from_overrides(overrides);

    // New binding matches.
    assert!(kb.matches(
        ActionId::ToggleAgentsStrip,
        KeyEvent::new(
            KeyCode::Char('g'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        ),
    ));
    // Old default Ctrl+G no longer matches.
    assert!(!kb.matches(
        ActionId::ToggleAgentsStrip,
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
    ));

    // Persisted-name round trip: overrides() reports the diff, and
    // rebuilding from it reproduces the same bindings.
    let ov = kb.overrides();
    assert_eq!(ov.len(), 1);
    assert!(ov.contains_key(&ActionId::ToggleAgentsStrip));
    let rebuilt = KeyBindings::from_overrides(ov);
    assert!(rebuilt.matches(
        ActionId::ToggleAgentsStrip,
        KeyEvent::new(
            KeyCode::Char('g'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        ),
    ));
}

#[test]
fn overrides_report_only_diffs() {
    let mut kb = KeyBindings::default();
    kb.set(
        ActionId::OpenSettings,
        KeySpec {
            code: KeyCode::Char(','),
            mods: KeyModifiers::CONTROL,
        },
    );
    let ov = kb.overrides();
    assert_eq!(ov.len(), 1);
    assert!(ov.contains_key(&ActionId::OpenSettings));
}

/// T5: f1..f12 parse (case-insensitive), f0/f13 are rejected, and
/// Display round-trips.
#[test]
fn keyspec_function_keys_parse_and_roundtrip() {
    assert_eq!("f2".parse::<KeySpec>().unwrap().code, KeyCode::F(2));
    assert_eq!("F12".parse::<KeySpec>().unwrap().code, KeyCode::F(12));
    assert_eq!("F1".parse::<KeySpec>().unwrap().code, KeyCode::F(1));
    for bad in ["f0", "f13", "f02", "f", "f-1", "f1x", "f99", "f256"] {
        // "f" alone is the plain character key, everything else is junk.
        if bad == "f" {
            assert_eq!("f".parse::<KeySpec>().unwrap().code, KeyCode::Char('f'));
        } else {
            assert!(bad.parse::<KeySpec>().is_err(), "{bad} should be rejected");
        }
    }
    for n in 1..=12u8 {
        let k: KeySpec = format!("F{n}").parse().unwrap();
        assert_eq!(k.to_string(), format!("f{n}"));
        assert_eq!(k.to_string().parse::<KeySpec>().unwrap(), k);
    }
    let k: KeySpec = "ctrl+f5".parse().unwrap();
    assert_eq!(k.to_string(), "ctrl+f5");
}

#[test]
fn focus_switch_defaults_to_f2_and_is_listed() {
    let kb = KeyBindings::default();
    assert!(ActionId::all().contains(&ActionId::FocusSwitch));
    assert_eq!(kb.get(ActionId::FocusSwitch).unwrap().to_string(), "f2");
    assert!(kb.matches(
        ActionId::FocusSwitch,
        KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE)
    ));
    assert_eq!(
        ActionId::FocusSwitch.label(),
        "Switch focus: console / agent panel"
    );
    let j = serde_json::to_string(&ActionId::FocusSwitch).unwrap();
    assert_eq!(j, "\"focus_switch\"");
}
