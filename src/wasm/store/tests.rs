use super::*;

fn tmp_root() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "nanopi-store-test-{}-{}",
        std::process::id(),
        crate::util::uuid::v7()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// The production root must follow `NANOPI_HOME`.
///
/// It did not: `default_root` read `HOME` directly, so the one thing
/// `NANOPI_HOME` could not relocate was plugin state — it leaked
/// into the user's real `~/.nanopi` even while the rest of nanopi
/// was pointed at a scratch directory, which is exactly what the
/// manual test plan sets `NANOPI_HOME` to prevent. Found by running
/// a store-using plugin under a scratch home and reading the
/// startup disclosure line, which named the real one.
#[test]
fn default_root_follows_nanopi_home() {
    let _h = crate::TempNanopiHome::new();
    let root = PluginStore::default_root();
    let home = crate::paths::nanopi_home().expect("the guard sets one");
    assert!(
        root.starts_with(&home),
        "plugin stores must live under NANOPI_HOME; got {root:?} for home {home:?}"
    );
    assert!(
        root.ends_with("extensions"),
        "and still in the extensions subdirectory: {root:?}"
    );
    // Relative would mean "wherever the process happens to be",
    // which is the Windows failure mode this also fixes.
    assert!(root.is_absolute(), "must not be relative: {root:?}");
}

#[test]
fn absent_key_reads_empty() {
    let root = tmp_root();
    let s = PluginStore::new(root.clone(), "memory");
    assert_eq!(s.get("nope"), "");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn set_then_get_round_trips_and_replaces() {
    let root = tmp_root();
    let s = PluginStore::new(root.clone(), "memory");
    s.set("k", "v1").unwrap();
    assert_eq!(s.get("k"), "v1");
    s.set("k", "v2").unwrap();
    assert_eq!(s.get("k"), "v2", "a second set replaces, never appends");
    let _ = std::fs::remove_dir_all(&root);
}

/// Invariant 8: `Ok(())` from `set` means the bytes reached the
/// filesystem. Read the file with plain `std::fs` and NO further
/// flush call — this is the test that forbids a write-behind cache.
#[test]
fn set_returning_ok_means_the_bytes_are_on_disk() {
    let root = tmp_root();
    let s = PluginStore::new(root.clone(), "memory");
    s.set("prefers", "rust").unwrap();
    let raw = std::fs::read_to_string(root.join("memory").join("store.json"))
        .expect("store.json must exist immediately after a successful set");
    assert!(
        raw.contains("prefers") && raw.contains("rust"),
        "the value must be in the file, not in a buffer: {raw:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn two_plugins_do_not_share_keys() {
    let root = tmp_root();
    let a = PluginStore::new(root.clone(), "alpha");
    let b = PluginStore::new(root.clone(), "beta");
    a.set("secret", "alpha-only").unwrap();
    assert_eq!(
        b.get("secret"),
        "",
        "one plugin must not read another's keys"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn over_byte_quota_is_reported_and_stores_nothing() {
    let root = tmp_root();
    let s = PluginStore::new(root.clone(), "memory");
    s.set("keep", "me").unwrap();
    let huge = "x".repeat(MAX_STORE_BYTES + 1);
    let err = s.set("big", &huge).expect_err("over quota must be refused");
    // The spec's literal, not a recomputation of the code's own
    // formatting.
    assert_eq!(err, "store quota exceeded (1 MiB)");
    assert_eq!(s.get("big"), "", "a refused set stores nothing");
    assert_eq!(
        s.get("keep"),
        "me",
        "a refusal must not disturb what was there"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn key_count_cap_is_reported_and_stores_nothing() {
    let root = tmp_root();
    let s = PluginStore::new(root.clone(), "memory");
    for i in 0..MAX_KEYS {
        s.set(&format!("k{i}"), "v").unwrap();
    }
    let err = s
        .set("one-too-many", "v")
        .expect_err("key number 1001 must be refused");
    assert!(
        err.contains("1000"),
        "the message must name the cap so an author can act: {err:?}"
    );
    assert_eq!(s.get("one-too-many"), "");
    // At the cap, REPLACING an existing key must still work.
    s.set("k0", "updated")
        .expect("a replacement is not a new key");
    assert_eq!(s.get("k0"), "updated");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn key_length_cap_is_inclusive() {
    let root = tmp_root();
    let s = PluginStore::new(root.clone(), "memory");
    let ok = "k".repeat(MAX_KEY_CHARS);
    s.set(&ok, "v")
        .expect("a 128-char key is accepted — the cap is `key ≤ 128`");
    assert_eq!(s.get(&ok), "v");
    let too_long = "k".repeat(MAX_KEY_CHARS + 1);
    let err = s
        .set(&too_long, "v")
        .expect_err("129 chars must be refused");
    assert!(err.contains("128"), "message must name the cap: {err:?}");
    assert_eq!(s.get(&too_long), "", "a refused set stores nothing");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn malformed_or_empty_store_reads_empty_and_a_following_set_succeeds() {
    for corpse in ["", "{not json", "[1,2,3]"] {
        let root = tmp_root();
        let s = PluginStore::new(root.clone(), "memory");
        std::fs::create_dir_all(root.join("memory")).unwrap();
        std::fs::write(root.join("memory").join("store.json"), corpse).unwrap();
        assert_eq!(
            s.get("anything"),
            "",
            "a torn or hand-edited store reads empty, not an error ({corpse:?})"
        );
        s.set("fresh", "v")
            .expect("a following set must succeed — a bad file must not brick the plugin");
        assert_eq!(s.get("fresh"), "v");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn commit_leaves_no_temp_file_behind() {
    let root = tmp_root();
    let s = PluginStore::new(root.clone(), "memory");
    s.set("a", "1").unwrap();
    s.set("b", "2").unwrap();
    let names: Vec<String> = std::fs::read_dir(root.join("memory"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec!["store.json".to_string()],
        "temp+rename must leave exactly store.json, no litter"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// T-d87-01: a key shaped like a path traversal is just a key. It
/// must not create anything outside the store directory.
#[test]
fn traversal_shaped_key_is_an_ordinary_key() {
    let root = tmp_root();
    let s = PluginStore::new(root.clone(), "memory");
    s.set("../../etc/passwd", "nope").unwrap();
    assert_eq!(s.get("../../etc/passwd"), "nope");
    let names: Vec<String> = std::fs::read_dir(root.join("memory"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["store.json".to_string()]);
    // And nothing appeared beside the plugin's own directory.
    let siblings: Vec<String> = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(siblings, vec!["memory".to_string()]);
    let _ = std::fs::remove_dir_all(&root);
}
