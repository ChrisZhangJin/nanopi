use super::*;
use crate::config::load_config_from;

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
