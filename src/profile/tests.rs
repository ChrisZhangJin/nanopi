use super::*;
use crate::account::AccountStore;
use crate::config::{load_config_from, load_profile_config};

/// `create_in` writes the profile config in one atomic step at
/// 0o600 and still refuses to clobber an existing file.
#[test]
fn write_private_is_atomic_owner_only_and_never_clobbers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let body = "model = \"m\"\napi_key = \"secret\"\n";
    write_private(&path, body).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let err = write_private(&path, "other").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["config.toml".to_string()], "no temp files left");
}

fn no_env(_: &str) -> Option<String> {
    None
}

/// A home with the legacy config.toml plus two profiles that differ
/// in every connection setting and in an `[agent]` limit.
fn home_with_two_profiles() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    std::fs::write(
        h.join("config.toml"),
        "model = \"legacy-model\"\nbase_url = \"https://legacy.example/v1\"\napi_key = \"k-legacy\"\n",
    )
    .unwrap();
    let work = create_in(h, "work", None).unwrap();
    std::fs::write(
        &work,
        "model = \"work-model\"\nbase_url = \"https://work.example/v1\"\napi_key = \"k-work\"\n\
             [agent]\nmax_turns = 7\n",
    )
    .unwrap();
    let local = create_in(h, "local", None).unwrap();
    std::fs::write(
        &local,
        "model = \"local-model\"\nbase_url = \"http://localhost:11434/v1\"\napi_key = \"k-local\"\n\
             api_kind = \"openai\"\n",
    )
    .unwrap();
    home
}

/// Load the active profile's config the way `load_config` does,
/// against an empty project directory.
fn load_active(home: &Path, cwd: &Path) -> Config {
    let name = resolve_startup(home, None, None).unwrap().0;
    load_config_from(Some(&config_path_in(home, &name)), cwd).unwrap()
}

#[test]
fn names_are_validated() {
    for ok in ["work", "a", "my-profile_2", &"x".repeat(64)] {
        assert!(validate_name(ok).is_ok(), "{ok}");
    }
    for bad in [
        "",
        "../etc",
        "a/b",
        "a b",
        "a.toml",
        "émoji",
        &"x".repeat(65),
    ] {
        assert!(validate_name(bad).is_err(), "{bad}");
    }
}

#[test]
fn create_list_and_refusals() {
    let home = home_with_two_profiles();
    let h = home.path();
    assert_eq!(list_in(h), vec!["default", "local", "work"]);
    assert!(create_in(h, "work", None)
        .unwrap_err()
        .contains("already exists"));
    assert!(create_in(h, DEFAULT, None).is_err());
    assert!(create_in(h, "../x", None).is_err());
    // Stray files, invalid names and folders without a config.toml
    // (a cancelled wizard) are not profiles.
    std::fs::write(profiles_dir(h).join("notes.txt"), "").unwrap();
    std::fs::create_dir_all(profiles_dir(h).join("bad name")).unwrap();
    std::fs::write(profiles_dir(h).join("bad name/config.toml"), "").unwrap();
    let half = prepare_dir_in(h, "half").unwrap();
    assert_eq!(list_in(h), vec!["default", "local", "work"]);
    assert!(!exists_in(h, "half"));
    // ...and the wizard can reuse that folder.
    assert_eq!(prepare_dir_in(h, "half").unwrap(), half);
    assert!(prepare_dir_in(h, "work")
        .unwrap_err()
        .contains("already exists"));
}

#[test]
fn delete_removes_nested_and_flat_profiles_without_touching_shared_accounts() {
    let home = home_with_two_profiles();
    let h = home.path();
    let accounts = h.join("accounts.toml");
    std::fs::write(&accounts, "shared").unwrap();
    std::fs::write(dir_in(h, "work").join("api_key"), "private").unwrap();
    let shadowed = profiles_dir(h).join("work.toml");
    let flat = profiles_dir(h).join("old.toml");
    std::fs::write(&shadowed, "legacy").unwrap();
    std::fs::write(&flat, "legacy").unwrap();
    persist_in(h, "work").unwrap();

    delete_in(h, "old").unwrap();
    assert!(!flat.exists());
    assert_eq!(read_persisted_in(h).as_deref(), Some("work"));
    delete_in(h, "work").unwrap();
    assert!(!dir_in(h, "work").exists());
    assert!(!shadowed.exists());
    assert!(!active_file(h).exists());
    assert_eq!(list_in(h), [DEFAULT, "local"]);
    assert_eq!(std::fs::read_to_string(accounts).unwrap(), "shared");
}

#[test]
fn delete_rejects_default_traversal_and_missing_names() {
    let home = home_with_two_profiles();
    let h = home.path();
    for bad in [
        DEFAULT,
        "../work",
        "work/../../config.toml",
        "no-such-profile",
    ] {
        assert!(delete_in(h, bad).is_err(), "{bad:?}");
    }
    assert_eq!(list_in(h), [DEFAULT, "local", "work"]);
    assert!(config_path_in(h, DEFAULT).is_file());
}

#[cfg(unix)]
#[test]
fn delete_does_not_follow_symlinks() {
    use std::os::unix::fs::symlink;
    let home = home_with_two_profiles();
    let h = home.path();
    let outside = tempfile::tempdir().unwrap();
    let config = outside.path().join("config.toml");
    std::fs::write(&config, "outside").unwrap();
    symlink(outside.path(), dir_in(h, "linked")).unwrap();
    symlink(&config, profiles_dir(h).join("linkedfile.toml")).unwrap();
    let nested_config = prepare_dir_in(h, "linkedconfig")
        .unwrap()
        .join("config.toml");
    symlink(&config, &nested_config).unwrap();
    assert!(validate_delete_in(h, "linkedconfig")
        .unwrap_err()
        .contains("symlink"));
    assert!(delete_in(h, "linkedconfig")
        .unwrap_err()
        .contains("symlink"));
    assert!(nested_config.is_symlink());
    symlink(outside.path(), dir_in(h, "work").join("link")).unwrap();
    assert!(delete_in(h, "linked").is_err());
    assert!(delete_in(h, "linkedfile").is_err());
    delete_in(h, "work").unwrap();
    let other_home = tempfile::tempdir().unwrap();
    symlink(profiles_dir(h), profiles_dir(other_home.path())).unwrap();
    assert!(delete_in(other_home.path(), "local").is_err());
    assert!(exists_in(h, "local"));
    assert_eq!(std::fs::read_to_string(config).unwrap(), "outside");
}

#[test]
fn each_profile_is_a_folder() {
    let home = home_with_two_profiles();
    let h = home.path();
    assert_eq!(dir_in(h, "work"), h.join("profiles/work"));
    assert_eq!(
        config_path_in(h, "work"),
        h.join("profiles/work/config.toml")
    );
    assert!(h.join("profiles/work/config.toml").is_file());
    assert_eq!(dir_in(h, DEFAULT), h);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir_in(h, "work"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "the folder holds a key file");
    }
}

#[test]
fn flat_profiles_work_even_without_migration() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    std::fs::create_dir_all(profiles_dir(h)).unwrap();
    let flat = profiles_dir(h).join("office.toml");
    std::fs::write(&flat, "model = \"office-m\"\n").unwrap();
    assert_eq!(list_in(h), vec!["default", "office"]);
    assert_eq!(
        resolve_startup(h, Some("office"), None).unwrap().0,
        "office"
    );
    assert_eq!(config_path_in(h, "office"), flat);
    let c = load_config_from(Some(&flat), h).unwrap();
    assert_eq!(c.model.as_deref(), Some("office-m"));
}

#[test]
fn named_copy_keeps_saved_bytes_and_references_without_activating() {
    let home = home_with_two_profiles();
    let h = home.path();
    let source = profiles_dir(h).join("old.toml");
    let body = "api_key_file = 'keys/from-cwd'\ndisabled_models = ['a/no']\n[orchestrator]\nmodel = 'a/main'\npreference = 'auto'\n[workers]\npool = ['a/work']\n";
    std::fs::write(&source, body).unwrap();
    persist_in(h, "work").unwrap();
    let dest = copy_as_new_in(h, "old", "new").unwrap();
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), body);
    assert_eq!(std::fs::read_to_string(&source).unwrap(), body);
    assert_eq!(read_persisted_in(h).as_deref(), Some("work"));
    assert!(!dest.with_file_name("api_key").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(dest.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    for (src, dst) in [
        ("old", "new"),
        ("old", "old"),
        ("old", "default"),
        ("missing", "fresh"),
        ("../old", "fresh"),
    ] {
        assert!(copy_as_new_in(h, src, dst).is_err(), "{src} -> {dst}");
    }
    std::fs::write(source, "api_key = [ 'do-not-print-me' ]").unwrap();
    let error = copy_as_new_in(h, "old", "fresh").unwrap_err();
    assert!(!error.contains("do-not-print-me"));
    std::fs::remove_file(h.join("config.toml")).unwrap();
    assert!(copy_as_new_in(h, DEFAULT, "fresh").is_err());
    assert!(!dir_in(h, "fresh").exists());
}

#[test]
fn rename_moves_a_nested_profile_with_its_private_files() {
    let home = home_with_two_profiles();
    let h = home.path();
    std::fs::write(dir_in(h, "work").join("api_key"), "private").unwrap();
    persist_in(h, "local").unwrap();
    let path = rename_in(h, "work", "office").unwrap();
    assert_eq!(path, h.join("profiles/office/config.toml"));
    assert!(!dir_in(h, "work").exists());
    assert_eq!(
        std::fs::read_to_string(dir_in(h, "office").join("api_key")).unwrap(),
        "private"
    );
    let cfg = load_config_from(Some(&path), h).unwrap();
    assert_eq!(cfg.model.as_deref(), Some("work-model"));
    assert_eq!(list_in(h), [DEFAULT, "local", "office"]);
    assert_eq!(
        read_persisted_in(h).as_deref(),
        Some("local"),
        "an unrelated active file stays"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(dir_in(h, "office"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
}

#[test]
fn rename_moves_a_legacy_flat_profile_into_a_private_folder() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    std::fs::create_dir_all(profiles_dir(h)).unwrap();
    let flat = profiles_dir(h).join("old.toml");
    let body = "# keep me\nmodel = \"m\"\napi_key_file = 'keys/rel'\n";
    std::fs::write(&flat, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&flat, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    let path = rename_in(h, "old", "new").unwrap();
    assert_eq!(path, h.join("profiles/new/config.toml"));
    assert!(!flat.exists() && !dir_in(h, "old").exists());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        body,
        "relative key paths are not rewritten"
    );
    assert_eq!(list_in(h), [DEFAULT, "new"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
}

#[test]
fn rename_refuses_collisions_default_missing_and_shadowed_legacy_files() {
    let home = home_with_two_profiles();
    let h = home.path();
    std::fs::write(profiles_dir(h).join("flat.toml"), "model = 'f'\n").unwrap();
    for (old, new, reason) in [
        ("work", "local", "already exists"),
        ("work", "flat", "already exists"),
        ("flat", "work", "already exists"),
        ("work", DEFAULT, "default"),
        (DEFAULT, "fresh", "default"),
        ("work", "work", "already has that name"),
        ("missing", "fresh", "no profile `missing`"),
        ("../work", "fresh", "invalid profile name"),
        ("work", "a/b", "invalid profile name"),
    ] {
        let e = rename_in(h, old, new).unwrap_err();
        assert!(e.contains(reason), "{old} -> {new}: {e}");
    }
    // A cancelled wizard's empty folder still blocks the new name.
    prepare_dir_in(h, "half").unwrap();
    assert!(rename_in(h, "work", "half")
        .unwrap_err()
        .contains("already exists"));
    // A shadowed legacy file would resurrect `work`: refuse, touch nothing.
    let shadowed = profiles_dir(h).join("work.toml");
    std::fs::write(&shadowed, "model = 'legacy'\n").unwrap();
    assert!(rename_in(h, "work", "fresh")
        .unwrap_err()
        .contains("shadowed"));
    assert!(shadowed.is_file() && config_path_in(h, "work").ends_with("work/config.toml"));
    assert!(!dir_in(h, "fresh").exists());
    assert_eq!(list_in(h), [DEFAULT, "flat", "local", "work"]);
    // Inline keys never leak through an error.
    std::fs::remove_file(&shadowed).unwrap();
    std::fs::write(
        dir_in(h, "work").join("config.toml"),
        "api_key = [ 'do-not-print-me'",
    )
    .unwrap();
    let e = rename_in(h, "work", "fresh").unwrap_err();
    assert!(!e.contains("do-not-print-me"), "{e}");
    assert!(dir_in(h, "work").is_dir());
}

#[cfg(unix)]
#[test]
fn rename_does_not_follow_symlinks() {
    use std::os::unix::fs::symlink;
    let home = home_with_two_profiles();
    let h = home.path();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("config.toml"), "outside").unwrap();
    symlink(outside.path(), dir_in(h, "linked")).unwrap();
    symlink(
        outside.path().join("config.toml"),
        profiles_dir(h).join("linkedfile.toml"),
    )
    .unwrap();
    let nested_config = prepare_dir_in(h, "linkedconfig")
        .unwrap()
        .join("config.toml");
    symlink(outside.path().join("config.toml"), &nested_config).unwrap();
    for name in ["linked", "linkedfile", "linkedconfig"] {
        assert!(
            rename_in(h, name, "fresh").unwrap_err().contains("symlink"),
            "{name}"
        );
    }
    symlink(outside.path(), dir_in(h, "target")).unwrap();
    assert!(rename_in(h, "work", "target")
        .unwrap_err()
        .contains("symlink"));
    let other_home = tempfile::tempdir().unwrap();
    symlink(profiles_dir(h), profiles_dir(other_home.path())).unwrap();
    assert!(rename_in(other_home.path(), "local", "fresh").is_err());
    assert!(exists_in(h, "local") && exists_in(h, "work"));
    assert_eq!(
        std::fs::read_to_string(outside.path().join("config.toml")).unwrap(),
        "outside"
    );
}

#[test]
fn rename_updates_the_active_profile_file() {
    let home = home_with_two_profiles();
    let h = home.path();
    persist_in(h, "work").unwrap();
    rename_in(h, "work", "office").unwrap();
    assert_eq!(read_persisted_in(h).as_deref(), Some("office"));
    assert_eq!(
        resolve_startup(h, None, None).unwrap(),
        ("office".to_string(), None)
    );
}

#[test]
fn rename_repoints_an_api_key_file_inside_the_profile_folder() {
    let home = home_with_two_profiles();
    let h = home.path();
    let old_key = dir_in(h, "work").join("api_key");
    std::fs::write(&old_key, "secret-key\n").unwrap();
    let outside = h.join("shared_key");
    for (written, expected) in [
        (
            old_key.display().to_string(),
            dir_in(h, "office").join("api_key").display().to_string(),
        ),
        (
            "~/.nanopi/profiles/work/api_key".into(),
            "~/.nanopi/profiles/office/api_key".into(),
        ),
        (
            "$HOME/.nanopi/profiles/work/api_key".into(),
            "$HOME/.nanopi/profiles/office/api_key".into(),
        ),
        (outside.display().to_string(), outside.display().to_string()),
        ("keys/work/api_key".into(), "keys/work/api_key".into()),
    ] {
        let body = format!(
            "# header comment\nmodel = \"work-model\"\napi_key_file   =   \"{written}\"   # where the key lives\n\n[agent]\nmax_turns = 7\n"
        );
        std::fs::write(config_path_in(h, "work"), &body).unwrap();
        // `~/.nanopi` expands to the nanopi home given to rename_in.
        let path = rename_in(h, "work", "office").unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, body.replace(&written, &expected), "{written}");
        assert!(!after.contains("secret-key"));
        assert_eq!(
            std::fs::read_to_string(dir_in(h, "office").join("api_key")).unwrap(),
            "secret-key\n"
        );
        rename_in(h, "office", "work").unwrap();
    }
    // The same for a flat profile whose key lives in a leftover folder.
    let flat_key = prepare_dir_in(h, "flat").unwrap().join("api_key");
    std::fs::write(&flat_key, "flat-key").unwrap();
    std::fs::write(
        profiles_dir(h).join("flat.toml"),
        format!("model = 'f'\napi_key_file = \"{}\"\n", flat_key.display()),
    )
    .unwrap();
    let path = rename_in(h, "flat", "renamed").unwrap();
    let cfg = load_config_from(Some(&path), h).unwrap();
    let key = dir_in(h, "renamed").join("api_key");
    assert_eq!(cfg.api_key_file.as_deref(), Some(key.as_path()));
    assert_eq!(std::fs::read_to_string(key).unwrap(), "flat-key");
}

#[test]
fn create_copies_the_source_config() {
    let home = home_with_two_profiles();
    let h = home.path();
    let p = create_in(h, "copy", Some(&config_path_in(h, "work"))).unwrap();
    let cfg = load_config_from(Some(&p), home.path()).unwrap();
    assert_eq!(cfg.model.as_deref(), Some("work-model"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "a profile can hold an api key");
    }
}

/// Two profiles, switched back and forth: each switch loads exactly
/// that profile's settings, and nothing carries over from the other
/// (a key only `work` sets is gone after switching to `local`).
#[test]
fn switching_back_and_forth_keeps_profiles_isolated() {
    let home = home_with_two_profiles();
    let h = home.path();
    let cwd = tempfile::tempdir().unwrap();

    for _ in 0..2 {
        persist_in(h, "work").unwrap();
        let c = load_active(h, cwd.path());
        assert_eq!(c.model.as_deref(), Some("work-model"));
        assert_eq!(c.agent_config().max_turns, 7);
        assert_eq!(c.api_kind, None);
        let e = resolve_endpoint(&c, no_env).unwrap();
        assert_eq!(
            (e.base_url.as_str(), e.api_key.as_str()),
            ("https://work.example/v1", "k-work")
        );

        persist_in(h, "local").unwrap();
        let c = load_active(h, cwd.path());
        assert_eq!(c.model.as_deref(), Some("local-model"));
        assert_eq!(c.api_kind.as_deref(), Some("openai"));
        assert_eq!(
            c.agent_config().max_turns,
            crate::config::AgentConfig::default().max_turns,
            "work's [agent] max_turns must not leak into local"
        );
        let e = resolve_endpoint(&c, no_env).unwrap();
        assert_eq!(
            (e.base_url.as_str(), e.api_key.as_str()),
            ("http://localhost:11434/v1", "k-local")
        );
    }

    // Editing one profile leaves the other untouched.
    std::fs::write(config_path_in(h, "work"), "model = \"work-v2\"\n").unwrap();
    persist_in(h, "local").unwrap();
    assert_eq!(
        load_active(h, cwd.path()).model.as_deref(),
        Some("local-model")
    );
    persist_in(h, "work").unwrap();
    assert_eq!(load_active(h, cwd.path()).model.as_deref(), Some("work-v2"));
}

/// The persisted choice survives a "restart" (a fresh resolve from
/// disk with no in-process state), `--profile` overrides it without
/// changing it, and choosing `default` removes the file.
#[test]
fn active_profile_persists_across_reload() {
    let home = home_with_two_profiles();
    let h = home.path();
    assert_eq!(resolve_startup(h, None, None).unwrap().0, DEFAULT);

    persist_in(h, "work").unwrap();
    assert_eq!(resolve_startup(h, None, None).unwrap().0, "work");
    assert_eq!(resolve_startup(h, Some("local"), None).unwrap().0, "local");
    assert_eq!(resolve_startup(h, None, Some("local")).unwrap().0, "local");
    assert_eq!(
        resolve_startup(h, Some("work"), Some("local")).unwrap().0,
        "work"
    );
    assert_eq!(
        read_persisted_in(h).as_deref(),
        Some("work"),
        "--profile is not persisted"
    );

    persist_in(h, DEFAULT).unwrap();
    assert!(!h.join("active_profile").exists());
    assert_eq!(resolve_startup(h, None, None).unwrap().0, DEFAULT);
}

#[test]
fn missing_profiles_error_or_fall_back() {
    let home = home_with_two_profiles();
    let h = home.path();
    let e = resolve_startup(h, Some("nope"), None).unwrap_err();
    assert!(e.contains("nope") && e.contains("work"), "{e}");
    assert!(resolve_startup(h, Some("../x"), None).is_err());
    // A persisted profile that was deleted warns and uses default.
    persist_in(h, "work").unwrap();
    std::fs::remove_file(config_path_in(h, "work")).unwrap();
    let (name, warn) = resolve_startup(h, None, None).unwrap();
    assert_eq!(name, DEFAULT);
    assert!(warn.unwrap().contains("work"));
}

/// With no profiles at all the legacy file is the global config,
/// byte for byte the pre-profiles behaviour, and the project file is
/// still merged over whichever profile is active.
#[test]
fn legacy_config_is_the_default_profile() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    std::fs::write(h.join("config.toml"), "model = \"legacy-model\"\n").unwrap();
    assert_eq!(list_in(h), vec![DEFAULT]);
    assert_eq!(config_path_in(h, DEFAULT), h.join("config.toml"));
    let cwd = tempfile::tempdir().unwrap();
    assert_eq!(
        load_active(h, cwd.path()).model.as_deref(),
        Some("legacy-model")
    );

    // Project-local config still layers on top of a profile.
    std::fs::create_dir_all(cwd.path().join(".nanopi")).unwrap();
    std::fs::write(
        cwd.path().join(".nanopi/config.toml"),
        "base_url = \"https://proj/v1\"\n",
    )
    .unwrap();
    create_in(h, "work", Some(&h.join("config.toml"))).unwrap();
    persist_in(h, "work").unwrap();
    let c = load_active(h, cwd.path());
    assert_eq!(c.model.as_deref(), Some("legacy-model"));
    assert_eq!(c.base_url.as_deref(), Some("https://proj/v1"));
}

#[test]
fn endpoint_prefers_the_profile_and_falls_back_to_env() {
    let env = |k: &str| match k {
        "OPENAI_MODEL" => Some("env-model".to_string()),
        "OPENAI_API_KEY" => Some("env-key".to_string()),
        _ => None,
    };
    let cfg: Config = toml::from_str("model = \"p-model\"\napi_key = \"p-key\"").unwrap();
    let e = resolve_endpoint(&cfg, env).unwrap();
    assert_eq!((e.model.as_str(), e.api_key.as_str()), ("p-model", "p-key"));
    assert_eq!(e.base_url, "https://api.openai.com/v1");

    let empty: Config = toml::from_str("").unwrap();
    let e = resolve_endpoint(&empty, env).unwrap();
    assert_eq!(
        (e.model.as_str(), e.api_key.as_str()),
        ("env-model", "env-key")
    );
    assert!(resolve_endpoint(&empty, no_env)
        .unwrap_err()
        .contains("model"));

    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    std::fs::write(&key, "file-key\n").unwrap();
    let cfg: Config = toml::from_str(&format!(
        "model = \"m\"\napi_key_file = \"{}\"",
        key.display()
    ))
    .unwrap();
    assert_eq!(resolve_endpoint(&cfg, no_env).unwrap().api_key, "file-key");
}

/// The process-wide wiring: `switch` persists and selects, and
/// `global_config_path` (which every loader uses) follows it.
#[test]
fn switch_moves_the_global_config_path() {
    let g = crate::TempNanopiHome::new();
    let h = g.path().to_path_buf();
    create_in(&h, "work", None).unwrap();
    assert_eq!(
        crate::paths::global_config_path(),
        Some(h.join("config.toml"))
    );
    assert!(switch("nope").is_err());
    assert_eq!(current(), DEFAULT, "a failed switch changes nothing");

    switch("work").unwrap();
    assert_eq!(current(), "work");
    assert_eq!(read_persisted_in(&h).as_deref(), Some("work"));
    assert_eq!(
        crate::paths::global_config_path(),
        Some(config_path_in(&h, "work"))
    );

    switch(DEFAULT).unwrap();
    assert_eq!(
        crate::paths::global_config_path(),
        Some(h.join("config.toml"))
    );
}

// ── Model On/Off ↔ Profile link (todo-0.19.1 §1, scenarios T2-*) ──

/// A home with `office` (two chat models) and two profiles: `work`
/// references `office/lead` everywhere; `home` only references
/// `office/other` in its pool.
fn link_home() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path();
    std::fs::write(
        h.join("accounts.toml"),
        "[accounts.office]\nbase_url = \"https://o.example/v1\"\nkey_env = \"O\"\n",
    )
    .unwrap();
    std::fs::write(
        create_in(h, "work", None).unwrap(),
        "[orchestrator]\nmodel = \"office/lead\"\n\n[workers]\ndefault = \"office/lead\"\npool = [\"office/lead\", \"office/other\", \"gone/elsewhere\"]\n",
    )
    .unwrap();
    std::fs::write(
        create_in(h, "home", None).unwrap(),
        "[orchestrator]\nmodel = \"office/other\"\n\n[workers]\npool = [\"office/other\"]\n",
    )
    .unwrap();
    dir
}

/// T2-1a: switching the referenced model off empties the orchestrator and
/// worker default fields (the user re-picks), while the pool keeps its
/// other members. A profile that never referenced the model is untouched.
#[test]
fn t2_1a_toggling_a_referenced_model_off_clears_main_fields_and_keeps_pool_rest() {
    let dir = link_home();
    let h = dir.path();
    let notes = link::sweep_all_in(h, "office", "lead").unwrap();
    let text = notes.join("\n");
    assert!(
        text.contains("work: orchestrator model cleared"),
        "{notes:?}"
    );
    assert!(
        text.contains("worker default cleared") && text.contains("1 worker pool member removed"),
        "{notes:?}"
    );
    assert!(
        !text.contains("home:"),
        "untouched profile not named: {notes:?}"
    );
    let work = load_profile_config(&config_path_in(h, "work")).unwrap();
    assert_eq!(
        work.orchestrator.as_ref().and_then(|o| o.model.as_ref()),
        None
    );
    assert_eq!(
        work.workers
            .as_ref()
            .and_then(|w| w.default.as_ref())
            .map(|m| m.to_string()),
        None,
        "worker default field emptied, user re-picks"
    );
    let pool: Vec<String> = work
        .workers
        .as_ref()
        .and_then(|w| w.pool.as_ref())
        .map(|p| p.iter().map(|m| m.to_string()).collect())
        .unwrap();
    assert_eq!(
        pool,
        ["office/other", "gone/elsewhere"],
        "only the member was removed"
    );
    // Comments and unrelated keys survive the sweep.
    let raw = std::fs::read_to_string(config_path_in(h, "work")).unwrap();
    assert!(
        raw.contains("[workers]") && raw.contains("gone/elsewhere"),
        "{raw}"
    );
}

/// T2-1b: only the pool member referencing the switched-off model is
/// removed; `default` of a profile that has no main-field reference is
/// untouched when it points elsewhere.
#[test]
fn t2_1b_pool_member_only_is_removed_from_the_pool() {
    let dir = link_home();
    let h = dir.path();
    // `home` references office/other only in orchestrator + pool.
    let notes = link::sweep_all_in(h, "office", "other").unwrap();
    let text = notes.join("\n");
    assert!(
        text.contains("home: orchestrator model cleared"),
        "{notes:?}"
    );
    assert!(text.contains("1 worker pool member removed"), "{notes:?}");
    assert!(
        !notes
            .iter()
            .any(|n| n.starts_with("home:") && n.contains("worker default cleared")),
        "no [workers] default there: {notes:?}"
    );
    // `work` still lists office/other in its pool, so it is named too.
    assert!(
        text.contains("work: 1 worker pool member removed"),
        "{notes:?}"
    );
    let home_cfg = load_profile_config(&config_path_in(h, "home")).unwrap();
    assert_eq!(
        home_cfg
            .workers
            .as_ref()
            .and_then(|w| w.pool.as_ref())
            .map(|p| p.len()),
        Some(0),
        "pool survives with its other (here: none) members"
    );
}

/// T2-2: an Off model is filtered from the candidate list (`discovered`),
/// and switching it back On restores it — still subject to the existing
/// chat-capability filter.
#[test]
fn t2_2_off_models_are_filtered_from_candidates_and_on_restores_them() {
    let dir = link_home();
    let h = dir.path();
    let store = AccountStore::load_in(h).unwrap();
    let office = store.accounts().get("office").unwrap();
    crate::discovery::seed_cache(h, "office", office, &["lead", "other", "tts-1"]);
    let ids = || -> Vec<String> {
        crate::worker_routing::discovered(h, &store)
            .into_iter()
            .map(|m| m.id)
            .collect()
    };
    let before = ids();
    assert!(before.contains(&"office/lead".to_string()), "{before:?}");
    assert!(
        !before.iter().any(|id| id.ends_with("tts-1")),
        "chat filter still applies"
    );
    AccountStore::set_model_settings(h, "office", "lead", Some(false), None, None).unwrap();
    let after = ids();
    assert!(!after.contains(&"office/lead".to_string()), "{after:?}");
    assert!(after.contains(&"office/other".to_string()), "{after:?}");
    // On again: the model is a candidate again (no reference restored —
    // T2-3 covers that separately).
    AccountStore::set_model_settings(h, "office", "lead", Some(true), None, None).unwrap();
    let restored = ids();
    assert!(
        restored.contains(&"office/lead".to_string()),
        "{restored:?}"
    );
}

/// T2-3: setting the model back to On does not restore any of the
/// cleared references — the sweep is one-way.
#[test]
fn t2_3_switching_back_on_does_not_restore_references() {
    let dir = link_home();
    let h = dir.path();
    link::sweep_all_in(h, "office", "lead").unwrap();
    AccountStore::set_model_settings(h, "office", "lead", Some(true), None, None).unwrap();
    let work = load_profile_config(&config_path_in(h, "work")).unwrap();
    assert_eq!(
        work.orchestrator.as_ref().and_then(|o| o.model.as_ref()),
        None
    );
    assert_eq!(
        work.workers
            .as_ref()
            .and_then(|w| w.default.as_ref())
            .map(|m| m.to_string()),
        None
    );
    let pool: Vec<String> = work
        .workers
        .as_ref()
        .and_then(|w| w.pool.as_ref())
        .map(|p| p.iter().map(|m| m.to_string()).collect())
        .unwrap();
    assert_eq!(pool, ["office/other", "gone/elsewhere"]);
}

/// The sweep only touches exact `account/model` matches: a different
/// model with a shared prefix and a wildcard stay.
#[test]
fn sweep_matches_exact_references_only() {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path();
    std::fs::write(
        create_in(h, "work", None).unwrap(),
        "[orchestrator]\nmodel = \"office/lead-pro\"\n\n[workers]\npool = [\"office/*\", \"office/lead\"]\n",
    )
    .unwrap();
    let notes = link::sweep_all_in(h, "office", "lead").unwrap();
    let cfg = load_profile_config(&config_path_in(h, "work")).unwrap();
    assert_eq!(
        cfg.orchestrator
            .as_ref()
            .and_then(|o| o.model.as_ref())
            .map(|m| m.to_string()),
        Some("office/lead-pro".into()),
        "{notes:?}"
    );
    let pool: Vec<String> = cfg
        .workers
        .as_ref()
        .and_then(|w| w.pool.as_ref())
        .map(|p| p.iter().map(|m| m.to_string()).collect())
        .unwrap();
    assert_eq!(pool, ["office/*"], "wildcard kept, exact member removed");
}

/// The `default` profile (top-level `config.toml`) is swept like any
/// other; a legacy bare `model` without an account is left alone.
#[test]
fn default_profile_is_swept_but_legacy_bare_model_stays() {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path();
    std::fs::write(
        h.join("config.toml"),
        "[orchestrator]\nmodel = \"office/lead\"\nlegacy_compat = true\nmodel_ignore = \"x\"\n",
    )
    .unwrap();
    std::fs::write(
        h.join("config.toml"),
        "[orchestrator]\nmodel = \"office/lead\"\n",
    )
    .unwrap();
    std::fs::write(h.join("legacy.toml-placeholder"), "unused").unwrap();
    // A legacy top-level model (no account in the reference) must not be swept.
    std::fs::write(
        create_in(h, "old", None).unwrap(),
        "model = \"lead\"\nbase_url = \"https://l.example/v1\"\n",
    )
    .unwrap();
    let notes = link::sweep_all_in(h, "office", "lead").unwrap();
    let text = notes.join("\n");
    assert!(
        text.contains("default: orchestrator model cleared"),
        "{notes:?}"
    );
    let cfg = load_profile_config(&h.join("config.toml")).unwrap();
    assert_eq!(
        cfg.orchestrator.as_ref().and_then(|o| o.model.as_ref()),
        None
    );
    let old_raw = std::fs::read_to_string(config_path_in(h, "old")).unwrap();
    assert!(
        old_raw.contains("model = \"lead\""),
        "bare legacy model kept: {old_raw}"
    );
    assert!(!notes.iter().any(|n| n.starts_with("old:")), "{notes:?}");
}

/// The sweep goes through the shared edit envelope: a profile config that
/// is a symlink is refused and the link target is left untouched.
#[cfg(unix)]
#[test]
fn sweep_refuses_a_symlinked_profile_config() {
    let dir = link_home();
    let h = dir.path();
    let path = config_path_in(h, "work");
    let real = h.join("real-work.toml");
    std::fs::rename(&path, &real).unwrap();
    std::os::unix::fs::symlink(&real, &path).unwrap();
    let before = std::fs::read_to_string(&real).unwrap();
    let err = link::sweep_all_in(h, "office", "lead").unwrap_err();
    assert!(err.contains("regular file, not a symlink"), "{err}");
    assert_eq!(std::fs::read_to_string(&real).unwrap(), before);
    assert!(path.symlink_metadata().unwrap().file_type().is_symlink());
}

/// A sweep publishes atomically: no temp or backup files are left behind.
#[test]
fn sweep_leaves_no_temp_or_backup_files() {
    let dir = link_home();
    let h = dir.path();
    link::sweep_all_in(h, "office", "lead").unwrap();
    let dir_of = config_path_in(h, "work").parent().unwrap().to_path_buf();
    let stray: Vec<_> = std::fs::read_dir(dir_of)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp") || n.ends_with(".bak"))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");
}
