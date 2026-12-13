use super::*;
use std::io::Write;
use std::path::PathBuf;

fn tmp() -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "nanopi-wasm-test-{}-{}",
        std::process::id(),
        crate::util::uuid::v7()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn a_plugin_granted_nothing_produces_no_tokens() {
    let cfg = ExtensionConfig::default();
    assert!(
        grant_tokens(&cfg).is_empty(),
        "an ungranted plugin contributes no tokens — the ROW still \
             renders, reading `no grants`, but that is the display \
             layer's job, not this function's: {:?}",
        grant_tokens(&cfg)
    );
}

#[test]
fn every_grant_renders_once_in_a_fixed_order() {
    let cfg = ExtensionConfig {
        allow_fs: true,
        allow_network: true,
        url_allowlist: vec!["github.com".to_string()],
        allow_store: true,
        allow_context: true,
        allow_tools: vec!["find".to_string(), "read".to_string()],
        events: vec!["turn_start".to_string()],
        ..Default::default()
    };
    assert_eq!(
        grant_tokens(&cfg),
        vec![
            "allow_fs".to_string(),
            "allow_network(github.com)".to_string(),
            "allow_store".to_string(),
            "allow_context".to_string(),
            "allow_tools(find, read)".to_string(),
            "events(turn_start)".to_string(),
        ]
    );
}

#[test]
fn allow_network_without_an_allowlist_says_it_reaches_nothing() {
    // `allow_network = true` with an empty allowlist reaches no
    // host at all. A bare `allow_network` token would read as the
    // opposite to anyone scanning the row for exfiltration risk.
    let cfg = ExtensionConfig {
        allow_network: true,
        ..Default::default()
    };
    assert_eq!(
        grant_tokens(&cfg),
        vec!["allow_network(no allowlist, reaches nothing)".to_string()]
    );
}

#[test]
fn resolve_nonexistent_logs_and_skips() {
    let host = PluginHost::new();
    let cfg = ExtensionConfig {
        path: std::path::PathBuf::from("/does/not/exist.wasm"),
        ..Default::default()
    };
    let got = host.resolve_paths(&[cfg]);
    assert!(got.is_empty());
}

#[test]
fn resolve_directory_picks_up_wasm_files() {
    let dir = tmp();
    // Create two .wasm files + one non-.wasm file.
    for name in ["a.wasm", "b.wasm", "skip.txt"] {
        let mut f = std::fs::File::create(dir.join(name)).unwrap();
        writeln!(f, "fake").unwrap();
    }
    let cfg = ExtensionConfig {
        path: dir.clone(),
        max_files: 64,
        allow_network: false,
        allow_fs: false,
        allow_store: false,
        allow_context: false,
        allow_tools: Vec::new(),
        allow_send_message: false,
        url_allowlist: Vec::new(),
        events: Vec::new(),
    };
    let got = PluginHost::new().resolve_paths(&[cfg]);
    assert_eq!(got.len(), 2);
    // Both should be .wasm files inside `dir`.
    for p in &got {
        assert_eq!(p.extension().and_then(|e| e.to_str()), Some("wasm"));
        assert_eq!(p.parent(), Some(dir.as_path()));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two `[[extensions]]` entries in different directories whose
/// `.wasm` files share a file stem. The bytes are not real
/// components — that is deliberate: the collision must be refused
/// BEFORE anything is compiled, so a load error naming the
/// collision (not a compile error) is the assertion.
fn same_stem_configs(allow_store_a: bool, allow_store_b: bool) -> (PathBuf, Vec<ExtensionConfig>) {
    let root = tmp();
    let mut cfgs = Vec::new();
    for (sub, grant) in [("a", allow_store_a), ("b", allow_store_b)] {
        let dir = root.join(sub);
        std::fs::create_dir_all(&dir).unwrap();
        let mut f = std::fs::File::create(dir.join("mem.wasm")).unwrap();
        writeln!(f, "not a component").unwrap();
        cfgs.push(ExtensionConfig {
            path: dir.join("mem.wasm"),
            allow_store: grant,
            ..Default::default()
        });
    }
    (root, cfgs)
}

#[test]
fn same_stem_with_allow_store_is_a_load_error_for_both() {
    let (root, cfgs) = same_stem_configs(true, false);
    let summary = PluginHost::new().load_all(&cfgs, &root);
    assert_eq!(
        summary.errors.len(),
        2,
        "the command-name precedent is NEITHER registers, so both are \
             refused — not just the later one: {:?}",
        summary.errors
    );
    for (path, err) in &summary.errors {
        assert!(
            err.contains("file stem") && err.contains("allow_store"),
            "the error must name the collision and the grant, not read as \
                 a compile failure — {}: {err}",
            path.display()
        );
        assert!(
            err.contains("store.json"),
            "and must point at the store they would have shared: {err}"
        );
    }
    assert_eq!(summary.loaded, 0);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn same_stem_without_allow_store_is_not_a_collision() {
    let (root, cfgs) = same_stem_configs(false, false);
    let summary = PluginHost::new().load_all(&cfgs, &root);
    // Both still fail — they are not real components — but for
    // COMPILING, not for colliding. Two stem-sharing plugins that
    // touch no store have nothing to collide over.
    for (_, err) in &summary.errors {
        assert!(!err.contains("file stem"), "no store, no collision: {err}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn allow_store_plus_allow_network_warns() {
    let root = tmp();
    let cfg = ExtensionConfig {
        path: root.join("nope.wasm"),
        allow_store: true,
        allow_network: true,
        ..Default::default()
    };
    let summary = PluginHost::new().load_all(&[cfg], &root);
    let warned = summary.notices.iter().any(|n| {
        n.level == crate::render::notice::Level::Warn
            && n.message.contains("allow_store")
            && n.message.contains("allow_network")
    });
    assert!(
        warned,
        "the escalated warning must name BOTH grants: {:?}",
        summary
            .notices
            .iter()
            .map(|n| &n.message)
            .collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// §3's third escalated combination: fetch text from the network
/// and put it in the model's system prompt, and a remote source
/// shapes the agent's behaviour.
#[test]
fn allow_context_plus_allow_network_warns() {
    let root = tmp();
    let cfg = ExtensionConfig {
        path: root.join("nope.wasm"),
        allow_context: true,
        allow_network: true,
        ..Default::default()
    };
    let summary = PluginHost::new().load_all(&[cfg], &root);
    let warned = summary.notices.iter().any(|n| {
        n.level == crate::render::notice::Level::Warn
            && n.message.contains("allow_context")
            && n.message.contains("allow_network")
    });
    assert!(
        warned,
        "the escalated warning must name BOTH grants: {:?}",
        summary
            .notices
            .iter()
            .map(|n| &n.message)
            .collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The grant on its own is a normal opt-in, not a warning — a
/// warning on every `allow_context` would be noise the user learns
/// to skip past, which is what makes the paired warning worth
/// reading.
#[test]
fn allow_context_alone_does_not_warn() {
    let root = tmp();
    let cfg = ExtensionConfig {
        path: root.join("nope.wasm"),
        allow_context: true,
        ..Default::default()
    };
    let summary = PluginHost::new().load_all(&[cfg], &root);
    assert!(
        !summary.notices.iter().any(|n| {
            n.level == crate::render::notice::Level::Warn && n.message.contains("allow_context")
        }),
        "{:?}",
        summary
            .notices
            .iter()
            .map(|n| &n.message)
            .collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A misspelled or plugin-supplied name in `allow_tools` is a LOAD
/// ERROR, not a silent no-op. The same rule a retired hook key
/// follows, and for the same reason: a grant that fails quietly
/// leaves the user believing they granted a capability they did
/// not.
#[test]
fn an_unknown_name_in_allow_tools_is_a_load_error_naming_the_builtins() {
    let root = tmp();
    let path = root.join("nope.wasm");
    std::fs::write(&path, "not a component").unwrap();
    let cfg = ExtensionConfig {
        path,
        allow_tools: vec!["nope".to_string()],
        ..Default::default()
    };
    let summary = PluginHost::new().load_all(&[cfg], &root);
    assert_eq!(summary.loaded, 0);
    let err = summary
        .errors
        .first()
        .map(|(_, e)| e.clone())
        .unwrap_or_default();
    assert!(
        err.contains("allow_tools") && err.contains("nope"),
        "the load error must name the grant and the bad name, and must \
             not read as a compile failure: {err}"
    );
    for builtin in ["bash", "edit", "find", "grep", "ls", "read", "write"] {
        assert!(
            err.contains(builtin),
            "and must list the valid built-ins ({builtin} missing): {err}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// `bash` in `allow_tools` is arbitrary execution, so it warns on
/// its own — no pairing needed.
#[test]
fn bash_in_allow_tools_warns() {
    let root = tmp();
    let cfg = ExtensionConfig {
        path: root.join("nope.wasm"),
        allow_tools: vec!["bash".to_string()],
        ..Default::default()
    };
    let summary = PluginHost::new().load_all(&[cfg], &root);
    assert!(
        summary.notices.iter().any(|n| {
            n.level == crate::render::notice::Level::Warn
                && n.message.contains("allow_tools")
                && n.message.contains("bash")
        }),
        "{:?}",
        summary
            .notices
            .iter()
            .map(|n| &n.message)
            .collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// And a read-only grant does NOT warn, following the
/// `allow_context`-alone precedent: a warning on every
/// `allow_tools` becomes noise the user learns to skip past, which
/// is what makes the `bash` warning worth reading.
#[test]
fn a_read_only_allow_tools_does_not_warn() {
    let root = tmp();
    let cfg = ExtensionConfig {
        path: root.join("nope.wasm"),
        allow_tools: vec!["find".to_string(), "read".to_string()],
        ..Default::default()
    };
    let summary = PluginHost::new().load_all(&[cfg], &root);
    assert!(
        !summary
            .notices
            .iter()
            .any(|n| n.level == crate::render::notice::Level::Warn),
        "{:?}",
        summary
            .notices
            .iter()
            .map(|n| &n.message)
            .collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn allow_store_alone_does_not_warn() {
    let root = tmp();
    let cfg = ExtensionConfig {
        path: root.join("nope.wasm"),
        allow_store: true,
        ..Default::default()
    };
    let summary = PluginHost::new().load_all(&[cfg], &root);
    assert!(
        !summary
            .notices
            .iter()
            .any(|n| n.level == crate::render::notice::Level::Warn),
        "a durable store that cannot reach the network is not the \
             escalated combination: {:?}",
        summary
            .notices
            .iter()
            .map(|n| &n.message)
            .collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn resolve_directory_respects_max_files_cap() {
    let dir = tmp();
    for n in 0..5 {
        let mut f = std::fs::File::create(dir.join(format!("x{n}.wasm"))).unwrap();
        writeln!(f).unwrap();
    }
    let cfg = ExtensionConfig {
        path: dir.clone(),
        max_files: 2,
        ..Default::default()
    };
    let got = PluginHost::new().resolve_paths(&[cfg]);
    assert_eq!(got.len(), 2, "max_files should cap the count");
    let _ = std::fs::remove_dir_all(&dir);
}
