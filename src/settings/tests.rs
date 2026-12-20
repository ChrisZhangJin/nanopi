use super::*;

// Tests in this module mutate $NANOPI_HOME; acquire the process-wide
// test lock (defined in lib.rs) so session tests don't race.
fn tmp() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-settings-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn missing_files_returns_empty() {
    // Point NANOPI_HOME at a path that doesn't exist (so global
    // settings.toml is missing) and cwd at another missing path
    // (so local settings.toml is missing too).
    let _h = crate::TempNanopiHome::new();
    let tmp_home = _h.path().to_path_buf();
    let tmp_cwd = tmp();

    let h = load_settings(&tmp_cwd, true).unwrap();
    let _ = std::fs::remove_dir_all(&tmp_home);
    let _ = std::fs::remove_dir_all(&tmp_cwd);

    assert!(h.tool_execution_start.is_empty());
    assert!(h.tool_execution_end.is_empty());
}

#[test]
fn loads_tool_execution_start() {
    let _h = crate::TempNanopiHome::new();
    let dir = _h.path().to_path_buf();
    std::fs::write(
        dir.join("settings.toml"),
        r#"
[[hooks.tool_execution_start]]
matcher = "bash"
type = "command"
command = "/bin/true"
timeout = 1000

[[hooks.tool_execution_end]]
matcher = "*"
type = "command"
command = "/bin/true"
timeout = 2000
"#,
    )
    .unwrap();

    let h = load_settings(&PathBuf::from("/tmp"), true).unwrap();
    assert_eq!(h.tool_execution_start.len(), 1);
    assert_eq!(h.tool_execution_start[0].matcher, "bash");
    assert_eq!(h.tool_execution_end.len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

/// v0.12.0 §2.3: a retired hook key in settings.toml (the legacy
/// hooks surface) is a hard error naming both the retired key and
/// its replacement — same as config.toml.
#[test]
fn retired_hook_key_in_settings_toml_is_a_hard_error() {
    let _h = crate::TempNanopiHome::new();
    let dir = _h.path().to_path_buf();
    std::fs::write(
        dir.join("settings.toml"),
        r#"
[[hooks.pre_tool_use]]
matcher = "*"
command = "echo hi"
"#,
    )
    .unwrap();

    let r = load_settings(&PathBuf::from("/tmp"), true);
    let err = match r {
        Err(SettingsError::Toml { source, .. }) => source.to_string(),
        other => panic!("expected a Toml error, got {other:?}"),
    };
    assert!(
        err.contains("pre_tool_use"),
        "error should name the retired key: {err}"
    );
    assert!(
        err.contains("tool_execution_start"),
        "error should name the replacement: {err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// T2.7, end to end: the exact config from the manual test plan
/// must now be refused at load, not accepted and then ignored.
///
/// The unit tests in `hook.rs` cover the rule; this covers the
/// wiring — `load_settings` validates each of the eleven lists
/// separately, and passing the wrong `HookEvent` to any of those
/// eleven calls would make the check apply to the wrong list
/// silently.
#[test]
fn an_input_hook_with_a_real_matcher_fails_to_load() {
    let _h = crate::TempNanopiHome::new();
    let dir = _h.path().to_path_buf();
    std::fs::write(
        dir.join("settings.toml"),
        r#"
[[hooks.input]]
matcher = "hello"
command = "cat >> /tmp/input.log"
"#,
    )
    .unwrap();

    let r = load_settings(&PathBuf::from("/tmp"), true);
    let err = match r {
        Err(SettingsError::Matcher(m)) => m,
        other => panic!("expected a Matcher error, got {other:?}"),
    };
    assert!(err.contains("hooks.input"), "{err}");
    assert!(err.contains("can never match"), "{err}");
    // `#0` indexes the MERGED vector, and hooks are additive across
    // four files, so the message has to say which files were merged
    // or "go fix it" gives the user nowhere to look. This matters
    // now that the error refuses startup rather than warning.
    assert!(
        err.contains("merged from"),
        "the error must name the files it read: {err}"
    );
    assert!(
        err.contains(&dir.join("settings.toml").display().to_string()),
        "the file actually holding the bad entry must be listed: {err}"
    );

    // The same file with `*` still loads — the error must not have
    // taken the working configuration down with the broken one.
    std::fs::write(
        dir.join("settings.toml"),
        r#"
[[hooks.input]]
matcher = "*"
command = "cat >> /tmp/input.log"
"#,
    )
    .unwrap();
    let h = load_settings(&PathBuf::from("/tmp"), true).expect("`*` must still load");
    assert_eq!(h.input.len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

/// A merely-misspelled hook key in settings.toml is still an error —
/// it just isn't rewritten by the retired-key table.
#[test]
fn misspelled_hook_key_in_settings_toml_is_still_an_error() {
    let _h = crate::TempNanopiHome::new();
    let dir = _h.path().to_path_buf();
    std::fs::write(
        dir.join("settings.toml"),
        r#"
[[hooks.turn_startt]]
matcher = "*"
command = "echo hi"
"#,
    )
    .unwrap();

    let r = load_settings(&PathBuf::from("/tmp"), true);
    assert!(matches!(r, Err(SettingsError::Toml { .. })));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn config_toml_hooks_and_legacy_settings_toml_hooks_both_load() {
    let _h = crate::TempNanopiHome::new();
    let dir = _h.path().to_path_buf();

    // Legacy settings.toml — one tool_execution_start hook.
    std::fs::write(
        dir.join("settings.toml"),
        r#"
[[hooks.tool_execution_start]]
matcher = "legacy"
type = "command"
command = "/bin/true"
timeout = 1000
"#,
    )
    .unwrap();
    // New config.toml — one tool_execution_start hook plus a session_start.
    std::fs::write(
        dir.join("config.toml"),
        r#"
[[hooks.tool_execution_start]]
matcher = "modern"
type = "command"
command = "/bin/true"
timeout = 1000

[[hooks.session_start]]
matcher = "*"
type = "command"
command = "/bin/true"
"#,
    )
    .unwrap();

    let h = load_settings(&PathBuf::from("/tmp"), true).unwrap();

    let _ = std::fs::remove_dir_all(&dir);

    // Both hooks present, config.toml first, settings.toml appended.
    assert_eq!(h.tool_execution_start.len(), 2);
    assert_eq!(h.tool_execution_start[0].matcher, "modern");
    assert_eq!(h.tool_execution_start[1].matcher, "legacy");
    assert_eq!(h.session_start.len(), 1);
}

/// Regression: the project-level `.nanopi/settings.toml` branch
/// stopped extending at `message_end`, so the two compaction hooks
/// parsed without error and then never fired. Global sources are
/// pointed at an empty NANOPI_HOME so the only hooks that can reach
/// `load_settings` are the project-level ones this test wrote.
#[test]
fn project_settings_toml_loads_compaction_hooks() {
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();
    let cwd = tmp();

    std::fs::create_dir_all(cwd.join(".nanopi")).unwrap();
    std::fs::write(
        cwd.join(".nanopi").join("settings.toml"),
        r#"
[[hooks.session_before_compact]]
matcher = "*"
type = "command"
command = "/bin/true"
timeout = 1000

[[hooks.session_compact]]
matcher = "*"
type = "command"
command = "/bin/true"
timeout = 1000
"#,
    )
    .unwrap();

    let h = load_settings(&cwd, true).unwrap();

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);

    assert_eq!(h.session_before_compact.len(), 1);
    assert_eq!(h.session_before_compact[0].command, "/bin/true");
    assert_eq!(h.session_compact.len(), 1);
    assert_eq!(h.session_compact[0].command, "/bin/true");
}

#[test]
fn invalid_matcher_is_error() {
    let _h = crate::TempNanopiHome::new();
    let dir = _h.path().to_path_buf();
    std::fs::write(
        dir.join("settings.toml"),
        r#"
[[hooks.tool_execution_start]]
matcher = "[bad"
type = "command"
command = "/bin/true"
"#,
    )
    .unwrap();

    let r = load_settings(&dir, true);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(matches!(r, Err(SettingsError::Matcher(_))), "got {r:?}");
}

/// ISSUE #8: hooks are shell commands, so the project's config.toml and
/// settings.toml hooks must not load unless the project is trusted.
/// Global hooks (both files) load either way.
#[test]
fn project_hooks_require_trust() {
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();
    let cwd = tmp();
    let hook = |event: &str, cmd: &str| {
        format!("[[hooks.{event}]]\nmatcher = \"*\"\ntype = \"command\"\ncommand = \"{cmd}\"\ntimeout = 1000\n")
    };
    std::fs::write(home.join("config.toml"), hook("session_start", "g-config")).unwrap();
    std::fs::write(
        home.join("settings.toml"),
        hook("session_start", "g-settings"),
    )
    .unwrap();
    std::fs::create_dir_all(cwd.join(".nanopi")).unwrap();
    std::fs::write(
        cwd.join(".nanopi").join("config.toml"),
        hook("session_start", "p-config") + &hook("turn_end", "p-config-turn"),
    )
    .unwrap();
    std::fs::write(
        cwd.join(".nanopi").join("settings.toml"),
        hook("session_start", "p-settings"),
    )
    .unwrap();

    let cmds = |h: &HooksConfig| -> Vec<String> {
        h.session_start.iter().map(|x| x.command.clone()).collect()
    };

    let (h, ignored) = load_settings_report(&cwd, false).unwrap();
    assert_eq!(cmds(&h), ["g-config", "g-settings"]);
    assert!(h.turn_end.is_empty());
    assert_eq!(ignored, 3);
    assert_eq!(
        ignored_project_message(ignored),
        "ignored 3 project hook(s) (project not trusted; run with -a)"
    );
    assert_eq!(
        cmds(&load_settings(&cwd, false).unwrap()),
        ["g-config", "g-settings"]
    );

    let (h, ignored) = load_settings_report(&cwd, true).unwrap();
    assert_eq!(
        cmds(&h),
        ["g-config", "p-config", "g-settings", "p-settings"]
    );
    assert_eq!(h.turn_end.len(), 1);
    assert_eq!(ignored, 0);

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}
