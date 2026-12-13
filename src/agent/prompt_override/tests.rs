use super::*;
use std::path::PathBuf;

fn tmpdir() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-promptoverride-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Point `NANOPI_HOME` at a fresh empty temp dir for the duration of
/// `f`, restoring the previous value afterward. Takes `TEST_LOCK` so
/// concurrent tests don't race on the shared env var — mirrors
/// `build.rs::compose_injects_cwd_context_file`.
fn with_empty_global_home<T>(f: impl FnOnce(&Path) -> T) -> T {
    let h = crate::TempNanopiHome::new();
    let home = h.path().to_path_buf();

    let result = f(&home);
    std::fs::remove_dir_all(&home).ok();
    result
}

#[test]
fn resolve_prompt_input_literal_text_when_no_such_path() {
    assert_eq!(resolve_prompt_input("You are Bob"), "You are Bob");
}

#[test]
fn resolve_prompt_input_reads_existing_file() {
    let dir = tmpdir();
    let p = dir.join("p.md");
    std::fs::write(&p, "from file").unwrap();
    assert_eq!(resolve_prompt_input(p.to_str().unwrap()), "from file");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn resolve_prompt_input_falls_back_when_existing_path_unreadable_as_text() {
    // A directory named p.md exists but can't be read_to_string'd.
    let dir = tmpdir();
    let p = dir.join("p.md");
    std::fs::create_dir_all(&p).unwrap();
    let raw = p.to_str().unwrap();
    assert_eq!(resolve_prompt_input(raw), raw);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn default_resolve_with_empty_home_and_no_project_files_is_none() {
    with_empty_global_home(|_home| {
        let cwd = tmpdir();
        let resolved = PromptOverrides::default().resolve(&cwd);
        assert!(resolved.custom.is_none());
        assert!(resolved.append.is_none());
        std::fs::remove_dir_all(&cwd).ok();
    });
}

#[test]
fn global_only_system_md_is_discovered() {
    with_empty_global_home(|home| {
        std::fs::write(home.join(SYSTEM_FILE), "global sys").unwrap();
        let cwd = tmpdir();
        let resolved = PromptOverrides::default().resolve(&cwd);
        assert_eq!(resolved.custom, Some("global sys".to_string()));
        std::fs::remove_dir_all(&cwd).ok();
    });
}

#[test]
fn project_system_md_beats_global_when_trusted() {
    with_empty_global_home(|home| {
        std::fs::write(home.join(SYSTEM_FILE), "global sys").unwrap();
        let cwd = tmpdir();
        let project_dir = cwd.join(".nanopi");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(project_dir.join(SYSTEM_FILE), "proj sys").unwrap();

        let overrides = PromptOverrides::from_cli(None, vec![], true);
        let resolved = overrides.resolve(&cwd);
        assert_eq!(resolved.custom, Some("proj sys".to_string()));
        std::fs::remove_dir_all(&cwd).ok();
    });
}

#[test]
fn untrusted_project_system_md_is_never_read_falls_back_to_global() {
    with_empty_global_home(|home| {
        std::fs::write(home.join(SYSTEM_FILE), "global sys").unwrap();
        let cwd = tmpdir();
        let project_dir = cwd.join(".nanopi");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(project_dir.join(SYSTEM_FILE), "proj sys").unwrap();

        let overrides = PromptOverrides::from_cli(None, vec![], false);
        let resolved = overrides.resolve(&cwd);
        assert_eq!(
            resolved.custom,
            Some("global sys".to_string()),
            "untrusted project file must never be read"
        );
        std::fs::remove_dir_all(&cwd).ok();
    });
}

#[test]
fn global_file_needs_no_trust_gate() {
    with_empty_global_home(|home| {
        std::fs::write(home.join(SYSTEM_FILE), "global sys").unwrap();
        let cwd = tmpdir();
        // No project .nanopi dir at all.
        let overrides = PromptOverrides::from_cli(None, vec![], false);
        let resolved = overrides.resolve(&cwd);
        assert_eq!(resolved.custom, Some("global sys".to_string()));
        std::fs::remove_dir_all(&cwd).ok();
    });
}

#[test]
fn append_discovery_follows_same_two_scope_rule() {
    with_empty_global_home(|home| {
        std::fs::write(home.join(APPEND_FILE), "global append").unwrap();
        let cwd = tmpdir();
        let project_dir = cwd.join(".nanopi");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(project_dir.join(APPEND_FILE), "proj append").unwrap();

        let trusted = PromptOverrides::from_cli(None, vec![], true).resolve(&cwd);
        assert_eq!(trusted.append, Some("proj append".to_string()));

        let untrusted = PromptOverrides::from_cli(None, vec![], false).resolve(&cwd);
        assert_eq!(untrusted.append, Some("global append".to_string()));

        std::fs::remove_dir_all(&cwd).ok();
    });
}

#[test]
fn cli_flag_wins_over_files_and_file_not_consulted() {
    with_empty_global_home(|_home| {
        let cwd = tmpdir();
        let project_dir = cwd.join(".nanopi");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(project_dir.join(SYSTEM_FILE), "proj sys").unwrap();

        let overrides = PromptOverrides::from_cli(Some("flag text".to_string()), vec![], true);
        let resolved = overrides.resolve(&cwd);
        assert_eq!(resolved.custom, Some("flag text".to_string()));
        std::fs::remove_dir_all(&cwd).ok();
    });
}

#[test]
fn repeatable_append_joins_with_blank_line() {
    with_empty_global_home(|_home| {
        let cwd = tmpdir();
        let overrides =
            PromptOverrides::from_cli(None, vec!["A".to_string(), "B".to_string()], false);
        let resolved = overrides.resolve(&cwd);
        assert_eq!(resolved.append, Some("A\n\nB".to_string()));
        std::fs::remove_dir_all(&cwd).ok();
    });
}

#[test]
fn cli_append_flag_suppresses_append_file_discovery() {
    with_empty_global_home(|home| {
        std::fs::write(home.join(APPEND_FILE), "global append").unwrap();
        let cwd = tmpdir();
        let overrides = PromptOverrides::from_cli(None, vec!["flag append".to_string()], false);
        let resolved = overrides.resolve(&cwd);
        assert_eq!(resolved.append, Some("flag append".to_string()));
        std::fs::remove_dir_all(&cwd).ok();
    });
}

#[test]
fn empty_whitespace_only_resolved_text_becomes_none() {
    with_empty_global_home(|home| {
        std::fs::write(home.join(SYSTEM_FILE), "   \n\t  ").unwrap();
        let cwd = tmpdir();
        let resolved = PromptOverrides::default().resolve(&cwd);
        assert!(resolved.custom.is_none());
        std::fs::remove_dir_all(&cwd).ok();
    });
}
