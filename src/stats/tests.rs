use super::*;

/// The backup name is timestamped and never overwrites: a second file
/// placed after the first rename survives a second rename in the same
/// second.
#[test]
fn backup_never_overwrites_and_moves_companions() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ratings.db");
    std::fs::write(&db, "one").unwrap();
    backup_sqlite_file(&db);
    assert!(!db.exists());
    std::fs::write(&db, "two").unwrap();
    std::fs::write(dir.path().join("ratings.db-wal"), "w").unwrap();
    backup_sqlite_file(&db);
    let mut names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names.len(),
        3,
        "backup 1, backup 2, its wal, nothing else: {names:?}"
    );
    assert!(
        names.iter().all(|n| n.starts_with(".ratings.db.backup-")),
        "{names:?}"
    );
    let second = names
        .iter()
        .find(|n| n.ends_with(".2"))
        .expect("the clashing name gains .2");
    assert_eq!(
        std::fs::read_to_string(dir.path().join(second)).unwrap(),
        "two"
    );
    assert!(
        names.iter().any(|n| n.ends_with("-wal")),
        "wal moved next to its backup: {names:?}"
    );
}

/// A missing file, a directory in its place and a non-UTF-8 name are all
/// quietly skipped.
#[test]
#[cfg(unix)]
fn backup_ignores_missing_and_odd_files() {
    let dir = tempfile::tempdir().unwrap();
    backup_sqlite_file(&dir.path().join("missing.db"));
    let as_dir = dir.path().join("adir.db");
    std::fs::create_dir_all(&as_dir).unwrap();
    backup_sqlite_file(&as_dir);
    assert!(as_dir.is_dir(), "a directory is never renamed");
    let non_utf8 = dir.path().join(std::ffi::OsStr::from_bytes(b"bad\xff.db"));
    std::fs::write(&non_utf8, "x").unwrap();
    backup_sqlite_file(&non_utf8);
    assert!(
        non_utf8.exists(),
        "a non-UTF-8 name is skipped, not destroyed"
    );
}

use std::os::unix::ffi::OsStrExt;
