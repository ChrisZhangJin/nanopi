use super::*;
use tempfile::TempDir;

/// A syntactically valid 36-char uuid whose lexicographic order matches
/// `n`, so pruning decisions are deterministic in tests.
fn uuid_n(n: u32) -> String {
    format!("00000000-0000-7000-8000-{n:012x}")
}

#[test]
fn prune_keeps_newest_five_and_touches_nothing_else() {
    let d = TempDir::new().unwrap();
    let path = d.path().join("accounts.toml");
    // The plain backup, an unrelated config's numbered backup, a
    // non-uuid sibling and a directory must all survive untouched.
    fs::write(d.path().join("accounts.toml.bak"), "plain").unwrap();
    fs::write(
        d.path().join(format!("other.toml.{}.bak", uuid_n(1))),
        "other",
    )
    .unwrap();
    fs::write(d.path().join("accounts.toml.not-a-uuid.bak"), "junk").unwrap();
    fs::create_dir(d.path().join(format!("accounts.toml.{}.bak", uuid_n(99)))).unwrap();

    for n in 1..=8u32 {
        fs::write(
            d.path().join(format!("accounts.toml.{}.bak", uuid_n(n))),
            format!("body {n}"),
        )
        .unwrap();
    }

    prune_numbered_backups(&path, NUMBERED_BACKUPS_KEPT);

    // Newest 5 numbered backups (uuids 4..=8) stay, 1..=3 are gone.
    for n in 1..=3u32 {
        assert!(
            !d.path()
                .join(format!("accounts.toml.{}.bak", uuid_n(n)))
                .exists(),
            "old backup {n} should be pruned"
        );
    }
    for n in 4..=8u32 {
        assert!(
            d.path()
                .join(format!("accounts.toml.{}.bak", uuid_n(n)))
                .exists(),
            "newest backup {n} should be kept"
        );
    }
    assert!(d.path().join("accounts.toml.bak").exists(), "plain .bak");
    assert!(
        d.path()
            .join(format!("other.toml.{}.bak", uuid_n(1)))
            .exists(),
        "unrelated config's backup"
    );
    assert!(
        d.path().join("accounts.toml.not-a-uuid.bak").exists(),
        "non-uuid sibling"
    );
    assert!(
        d.path()
            .join(format!("accounts.toml.{}.bak", uuid_n(99)))
            .is_dir(),
        "directory must not be removed"
    );
}

#[test]
fn prune_is_noop_at_or_below_the_limit() {
    let d = TempDir::new().unwrap();
    let path = d.path().join("accounts.toml");
    for n in 1..=5u32 {
        fs::write(
            d.path().join(format!("accounts.toml.{}.bak", uuid_n(n))),
            format!("body {n}"),
        )
        .unwrap();
    }
    prune_numbered_backups(&path, NUMBERED_BACKUPS_KEPT);
    for n in 1..=5u32 {
        assert!(
            d.path()
                .join(format!("accounts.toml.{}.bak", uuid_n(n)))
                .exists(),
            "backup {n} kept when count == keep"
        );
    }
    // A path with no parent and an unrelated stem never panic.
    prune_numbered_backups(Path::new("accounts.toml"), NUMBERED_BACKUPS_KEPT);
}

#[test]
fn backup_preserving_existing_caps_numbered_backups_at_five() {
    let d = TempDir::new().unwrap();
    let path = d.path().join("accounts.toml");
    for i in 0..8 {
        backup_preserving_existing(&path, &format!("body {i}")).unwrap();
    }
    let numbered: Vec<_> = fs::read_dir(d.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("accounts.toml.") && n.ends_with(".bak"))
        .filter(|n| n.as_str() != "accounts.toml.bak")
        .collect();
    assert_eq!(numbered.len(), 5, "numbered backups capped: {numbered:?}");
    assert!(d.path().join("accounts.toml.bak").exists(), "plain .bak");
}
