use super::*;

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

#[test]
fn write_unique_never_replaces_and_leaves_no_temporary_file() {
    let d = tempfile::tempdir().unwrap();
    fs::write(d.path().join("b.npbak"), "existing").unwrap();
    let first = write_unique(d.path(), "b", "npbak", b"one").unwrap();
    let second = write_unique(d.path(), "b", "npbak", b"two").unwrap();
    assert_eq!(first, d.path().join("b-2.npbak"));
    assert_eq!(second, d.path().join("b-3.npbak"));
    assert_eq!(fs::read(d.path().join("b.npbak")).unwrap(), b"existing");
    assert_eq!(fs::read(&first).unwrap(), b"one");
    assert_eq!(fs::read(&second).unwrap(), b"two");
    assert_eq!(names(d.path()), ["b-2.npbak", "b-3.npbak", "b.npbak"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&first).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[cfg(unix)]
#[test]
fn write_unique_does_not_follow_a_dangling_symlink_at_the_name() {
    let d = tempfile::tempdir().unwrap();
    let target = d.path().join("elsewhere");
    std::os::unix::fs::symlink(&target, d.path().join("b.npbak")).unwrap();
    assert_eq!(
        write_unique(d.path(), "b", "npbak", b"x").unwrap(),
        d.path().join("b-2.npbak")
    );
    assert!(!target.exists(), "never written through the link");
}

#[test]
fn write_unique_failure_removes_the_temporary_file() {
    let d = tempfile::tempdir().unwrap();
    let missing = d.path().join("gone");
    assert!(write_unique(&missing, "b", "npbak", b"x").is_err());
    // A final name that cannot be created fails at publish time, after
    // the temporary file exists; it must be cleaned up.
    assert!(write_unique(d.path(), "b", "missing/npbak", b"x").is_err());
    assert!(names(d.path()).is_empty(), "{:?}", names(d.path()));
}
