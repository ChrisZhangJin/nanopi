use super::*;

#[test]
fn base_environment_override_precedence() {
    let base = Some("/base".into());
    let home = Some("/legacy".into());
    assert_eq!(
        select_base_override(base.clone(), home.clone()),
        Some(("NANOPI_BASE", "/base".into()))
    );
    assert_eq!(
        select_base_override(Some("".into()), home),
        Some(("NANOPI_HOME", "/legacy".into()))
    );
    assert_eq!(
        select_base_override(base, None),
        Some(("NANOPI_BASE", "/base".into()))
    );
    assert_eq!(select_base_override(None, Some("".into())), None);
}

#[test]
fn base_destination_tilde_keeps_default_location_literal() {
    let home = home_dir().unwrap();
    assert_eq!(expand_base_destination("~/.nanopi"), home.join(".nanopi"));
    assert_eq!(
        expand_base_destination("~/.nanopi/a b"),
        home.join(".nanopi/a b")
    );
}

#[test]
fn nanopi_home_honors_env() {
    let _h = crate::TempNanopiHome::new();
    std::env::set_var("NANOPI_HOME", "/tmp/nanopi-test-home");

    assert_eq!(nanopi_home(), Some(PathBuf::from("/tmp/nanopi-test-home")));
    assert_eq!(
        global_config_path(),
        Some(PathBuf::from("/tmp/nanopi-test-home/config.toml"))
    );
    assert_eq!(
        user_skills_dir(),
        Some(PathBuf::from("/tmp/nanopi-test-home/skills"))
    );
}

/// Prompt history is per workspace: two repos never see each other's
/// entries; a repo's subdirectories and its linked worktrees share
/// one file; outside a repo the cwd is the key; files are owner-only.
#[test]
fn history_is_split_per_workspace() {
    use crate::render::text_buffer::TextBuffer;
    let t = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(t.path()).unwrap();
    let home = root.join("np-home");
    // Two repos with the same directory name in different places.
    let a = root.join("x/app");
    let b = root.join("y/app");
    for r in [&a, &b] {
        std::fs::create_dir_all(r.join(".git/worktrees/wt")).unwrap();
        std::fs::create_dir_all(r.join("src/deep")).unwrap();
    }
    // A linked worktree of `a`, living outside it.
    let wt = root.join("wt-of-a");
    std::fs::create_dir_all(wt.join("sub")).unwrap();
    std::fs::write(
        wt.join(".git"),
        format!("gitdir: {}\n", a.join(".git/worktrees/wt").display()),
    )
    .unwrap();
    // Not a repo at all.
    let plain = root.join("plain/dir");
    std::fs::create_dir_all(&plain).unwrap();

    let path = |cwd: &Path| history_path_in(&home, cwd);
    assert_eq!(path(&a), path(&a.join("src/deep")));
    assert_eq!(path(&a), path(&wt));
    assert_eq!(path(&a), path(&wt.join("sub")));
    assert_ne!(path(&a), path(&b));
    assert_ne!(path(&a), path(&plain));
    assert_eq!(workspace_root(&plain), plain);
    assert_ne!(path(&plain), path(&root.join("plain")));

    let name = path(&a).file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with("app-") && name.ends_with(".jsonl"),
        "{name}"
    );
    assert!(!name.contains(&*root.to_string_lossy()), "{name}");
    assert_eq!(path(&a).parent().unwrap(), home.join("history"));

    let submit = |cwd: &Path, text: &str| {
        let mut buf = TextBuffer::with_history(path(cwd));
        buf.insert_str(text);
        buf.push_history(text);
    };
    let recall = |cwd: &Path| {
        let p = path(cwd);
        std::fs::read_to_string(p).unwrap_or_default()
    };
    // A stale global file is not consulted.
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("history.jsonl"), "\"old global\"\n").unwrap();
    submit(&a.join("src"), "typed in a");
    submit(&b, "typed in b");
    submit(&plain, "typed in plain");
    assert!(recall(&wt).contains("typed in a"));
    assert!(!recall(&a).contains("typed in b"));
    assert!(!recall(&b).contains("typed in a"));
    assert!(!recall(&a).contains("old global"));
    assert!(recall(&plain).contains("typed in plain") && !recall(&plain).contains("typed in a"));
    assert!(
        home.join("history.jsonl").exists(),
        "old global file is left alone"
    );
    let mut fresh = TextBuffer::with_history(path(&wt.join("sub")));
    fresh.handle_key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Up,
        crossterm::event::KeyModifiers::NONE,
    ));
    assert_eq!(fresh.as_string(), "typed in a");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&home.join("history")), 0o700);
        assert_eq!(mode(&path(&a)), 0o600);
    }
}

#[test]
fn project_skills_is_dot_nanopi_skills() {
    let d = project_skills_dir(Path::new("/tmp/proj"));
    assert_eq!(d, PathBuf::from("/tmp/proj/.nanopi/skills"));
}

/// `expand_against` with fixed roots — no env mutation, so these
/// stay deterministic alongside the crate's env-mutating tests.
fn expand(s: &str) -> PathBuf {
    expand_against(
        s,
        Some(PathBuf::from("/np-root")),
        Some(PathBuf::from("/home/u")),
    )
}

#[test]
fn expand_home_resolves_tilde_and_home_vars() {
    for input in ["~/foo/bar.sh", "$HOME/foo/bar.sh", "${HOME}/foo/bar.sh"] {
        assert_eq!(
            expand(input),
            PathBuf::from("/home/u/foo/bar.sh"),
            "{input}"
        );
    }
    for input in ["~", "$HOME", "${HOME}"] {
        assert_eq!(expand(input), PathBuf::from("/home/u"), "{input}");
    }
}

#[test]
fn expand_home_accepts_backslash_separators() {
    // Hand-written Windows configs. The tail must split into
    // components, not become one filename with backslashes in it.
    assert_eq!(expand(r"~\foo\bar.sh"), PathBuf::from("/home/u/foo/bar.sh"));
}

#[test]
fn expand_home_routes_dot_nanopi_through_nanopi_home() {
    // Regression: the wizard wrote the key under NANOPI_HOME but
    // the reader expanded `~/.nanopi/api_key` to $HOME/.nanopi,
    // so the two disagreed whenever NANOPI_HOME was set.
    assert_eq!(
        expand("~/.nanopi/api_key"),
        PathBuf::from("/np-root/api_key")
    );
    assert_eq!(
        expand(r"~\.nanopi\api_key"),
        PathBuf::from("/np-root/api_key")
    );
}

#[test]
fn expand_home_passes_through_absolute_and_relative() {
    assert_eq!(expand("/etc/keys/x"), PathBuf::from("/etc/keys/x"));
    assert_eq!(expand("keys/x"), PathBuf::from("keys/x"));
    // A `~` that isn't a home prefix is an ordinary filename.
    assert_eq!(expand("~backup/x"), PathBuf::from("~backup/x"));
}

#[test]
fn expand_home_unresolvable_roots_pass_through() {
    assert_eq!(
        expand_against("~/.nanopi/api_key", None, None),
        PathBuf::from("~/.nanopi/api_key")
    );
    // No NANOPI_HOME, but a usable $HOME: fall back to $HOME/.nanopi.
    assert_eq!(
        expand_against("~/.nanopi/api_key", None, Some(PathBuf::from("/home/u"))),
        PathBuf::from("/home/u/.nanopi/api_key")
    );
}
