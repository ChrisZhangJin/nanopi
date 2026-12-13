use super::*;

#[test]
fn load_missing_file_returns_default() {
    let _tmp = crate::TempNanopiHome::new();
    let f = load();
    assert!(f.thinking_level.is_none());
    assert!(f.hide_thinking.is_none());
    assert!(f.keybindings.is_empty());
}

#[test]
fn save_and_load_roundtrip_scalars() {
    let _tmp = crate::TempNanopiHome::new();

    let mut f = SettingsFile::default();
    f.thinking_level = Some(ThinkingLevel::High);
    f.hide_thinking = Some(true);
    f.auto_compact = Some(false);
    f.default_project_trust = Some(TrustLevelSer::Trusted);
    save(&f).unwrap();

    let loaded = load();
    assert_eq!(loaded.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(loaded.hide_thinking, Some(true));
    assert_eq!(loaded.auto_compact, Some(false));
    assert_eq!(loaded.default_project_trust, Some(TrustLevelSer::Trusted));
}

#[test]
fn tips_settings_roundtrip() {
    let _tmp = crate::TempNanopiHome::new();
    let mut f = SettingsFile::default();
    f.show_tips = Some(false);
    f.tips_lang = Some("zh".into());
    save(&f).unwrap();
    let loaded = load();
    assert_eq!(loaded.show_tips, Some(false));
    assert_eq!(loaded.tips_lang.as_deref(), Some("zh"));
}

#[test]
fn tips_settings_default_none() {
    let _tmp = crate::TempNanopiHome::new();
    let f = load();
    assert!(f.show_tips.is_none());
    assert!(f.tips_lang.is_none());
}

#[test]
fn unknown_tips_lang_does_not_break_file() {
    let _tmp = crate::TempNanopiHome::new();
    let path = settings_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "tips_lang = \"cn\"\nhide_thinking = true\n").unwrap();
    let f = load();
    assert_eq!(f.tips_lang.as_deref(), Some("cn"));
    assert_eq!(f.hide_thinking, Some(true));
}

#[test]
fn save_preserves_user_comment_and_unknown_section() {
    let _tmp = crate::TempNanopiHome::new();

    // Pre-seed the file with a comment + legacy [hooks] block that
    // the interaction loader must NOT touch.
    let path = settings_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "\
# User's preferred defaults — DO NOT delete this comment.
thinking_level = \"medium\"

[[hooks.tool_execution_start]]
matcher = \"Bash\"
command = \"echo hello\"
",
    )
    .unwrap();

    // Mutate a field via save().
    let mut f = load();
    f.thinking_level = Some(ThinkingLevel::High);
    save(&f).unwrap();

    let after = std::fs::read_to_string(&path).unwrap();
    assert!(
        after.contains("# User's preferred defaults"),
        "comment lost:\n{}",
        after
    );
    assert!(
        after.contains("[[hooks.tool_execution_start]]"),
        "hooks section lost:\n{}",
        after
    );
    assert!(
        after.contains("thinking_level = \"high\""),
        "new value not written:\n{}",
        after
    );
}

#[test]
fn keybindings_roundtrip() {
    let _tmp = crate::TempNanopiHome::new();

    let mut kb = HashMap::new();
    kb.insert(
        ActionId::OpenSettings,
        KeySpec {
            code: crossterm::event::KeyCode::Char(','),
            mods: crossterm::event::KeyModifiers::CONTROL,
        },
    );
    let f = SettingsFile {
        keybindings: kb,
        ..Default::default()
    };
    save(&f).unwrap();

    let loaded = load();
    assert_eq!(loaded.keybindings.len(), 1);
    assert_eq!(
        loaded
            .keybindings
            .get(&ActionId::OpenSettings)
            .unwrap()
            .to_string(),
        "ctrl+,"
    );
}

/// An old settings.toml still loads: the retired `[feedback]` table is
/// ignored, other settings still apply, and saving keeps the user's
/// table and comments as they were.
#[test]
fn legacy_feedback_section_is_ignored() {
    let _tmp = crate::TempNanopiHome::new();
    let path = settings_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "# top comment\nhide_thinking = true\n\n[feedback]\n# how I like it\nmode = \"ask\"\nmin_duration_secs = 300\nreviewer = \"acme/big-model\"\n",
    )
    .unwrap();
    let mut f = load();
    assert_eq!(
        f.hide_thinking,
        Some(true),
        "a legacy [feedback] table must not reset the file to defaults"
    );
    f.auto_compact = Some(false);
    save(&f).unwrap();
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(
        after.contains("# top comment") && after.contains("mode = \"ask\""),
        "{after}"
    );
    assert_eq!(load().auto_compact, Some(false));
}

#[test]
fn bindings_from_uses_defaults_when_empty() {
    let bindings = bindings_from(&SettingsFile::default());
    assert!(bindings.matches(
        ActionId::ThinkingCycle,
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::BackTab,
            crossterm::event::KeyModifiers::NONE,
        ),
    ));
}
