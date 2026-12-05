//! All startup tests exit before chat or use an isolated home and dummy data.
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use nanopi::account::{AccountStore, StartupOverrides};
use nanopi::{config, migration, profile};

fn nanopi(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nanopi"))
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("NANOPI_HOME", home)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn dry_run_auto_import_and_rerun_preserve_flat_profile_and_key() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let h = home.path();
    fs::create_dir(h.join("profiles")).unwrap();
    let key = h.join("profiles/legacy-token");
    fs::write(&key, b"fixture-only\n").unwrap();
    let flat = h.join("profiles/work.toml");
    let original = "# keep this comment\nmodel = 'org/model'\nbase_url = 'https://unused.invalid/v1'\napi_key_file = '~/.nanopi/profiles/legacy-token'\n[agent]\nmax_turns = 8\n";
    fs::write(&flat, original).unwrap();
    let accounts = "# keep existing comment\n[accounts.work]\nbase_url = 'http://localhost'\nkey_env = 'LOCAL_KEY'\n";
    fs::write(h.join("accounts.toml"), accounts).unwrap();

    let out = nanopi(h, cwd.path(), &["migrate", "--dry-run"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("would import account `work-2`"));
    assert_eq!(fs::read_to_string(&flat).unwrap(), original);
    assert_eq!(
        fs::read_to_string(h.join("accounts.toml")).unwrap(),
        accounts
    );
    assert!(!h.join(".accounts-migrate.lock").exists());
    assert!(!h.join("accounts").exists());

    // Fail profile selection AFTER auto-migration and BEFORE resolving any
    // endpoint; impossible for this invocation to issue an API request.
    let out = nanopi(h, cwd.path(), &["--profile", "not-present", "-p"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("imported account `work-2`"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("fixture-only"));
    assert_eq!(profile::config_path_in(h, "work"), flat);
    assert!(key.is_file());
    assert_eq!(
        fs::read_to_string(h.join("profiles/work.toml.bak")).unwrap(),
        original
    );
    assert_eq!(
        fs::read_to_string(h.join("accounts.toml.bak")).unwrap(),
        accounts
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in [
            "accounts/work-2.key",
            "accounts.toml",
            "accounts.toml.bak",
            "profiles/work.toml.bak",
        ] {
            assert_eq!(
                fs::metadata(h.join(name)).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    let account_body = fs::read_to_string(h.join("accounts.toml")).unwrap();
    assert!(account_body.contains("# keep existing comment"));
    let edited = fs::read_to_string(&flat).unwrap();
    assert!(edited.starts_with(original));
    let store = AccountStore::load_in(h).unwrap();
    let ep = store
        .resolve_model(&"work-2/org/model".parse().unwrap(), "work-2", |_| None)
        .unwrap();
    assert!(ep.api_key == "fixture-only");
    assert_eq!(ep.model, "org/model");
    let cfg: config::Config = toml::from_str(&edited).unwrap();
    assert_eq!(cfg.agent_config().max_turns, 8);
    assert_eq!(cfg.work_preference(), None);
    assert!(cfg.decision_service().is_none());
    let ep = store
        .resolve_profile(
            "work",
            &cfg,
            |_| None,
            StartupOverrides {
                api_key: Some("cli-fixture".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(ep.account_id, "@cli");
    assert_eq!(ep.model, "org/model");
    assert!(ep.api_key == "cli-fixture");

    let out = nanopi(h, cwd.path(), &["migrate"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("No legacy profiles"));
    assert_eq!(fs::read_to_string(&flat).unwrap(), edited);
    assert_eq!(
        fs::read_to_string(h.join("accounts.toml")).unwrap(),
        account_body
    );
}

#[test]
fn imports_inline_keys_but_keeps_live_legacy_overlays() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let h = home.path();
    fs::write(
        h.join("config.toml"),
        "model='base-model'\napi_key='inline-fixture'",
    )
    .unwrap();
    assert!(migration::migrate_in(h, false).errors.is_empty());
    fs::create_dir(project.path().join(".nanopi")).unwrap();
    fs::write(
        project.path().join(".nanopi/config.toml"),
        "model='project-model'\nbase_url='http://localhost:12345'\napi_key='project-fixture'",
    )
    .unwrap();
    let cfg = config::load_config_from(Some(&h.join("config.toml")), project.path()).unwrap();
    let ep = profile::resolve_endpoint_in(h, "default", &cfg, |_| None).unwrap();
    assert_eq!(ep.account_id, "@default");
    assert_eq!(ep.model, "project-model");
    assert_eq!(ep.base_url, "http://localhost:12345");
    assert!(ep.api_key == "project-fixture");
}

#[test]
fn invalid_account_store_or_backup_collision_does_not_rewrite_profiles() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let cfg = "model='old'\napi_key='inline-fixture'";
    fs::write(h.join("config.toml"), cfg).unwrap();
    fs::write(h.join("accounts.toml"), "[malformed").unwrap();
    assert!(!migration::migrate_in(h, false).errors.is_empty());
    assert_eq!(fs::read_to_string(h.join("config.toml")).unwrap(), cfg);
    assert!(!h.join("config.toml.bak").exists());
    fs::remove_file(h.join("accounts.toml")).unwrap();
    fs::write(h.join("config.toml.bak"), "save me").unwrap();
    assert!(!migration::migrate_in(h, false).errors.is_empty());
    assert_eq!(fs::read_to_string(h.join("config.toml")).unwrap(), cfg);
    assert_eq!(
        fs::read_to_string(h.join("config.toml.bak")).unwrap(),
        "save me"
    );
    assert!(!h.join("accounts.toml").exists());
}
