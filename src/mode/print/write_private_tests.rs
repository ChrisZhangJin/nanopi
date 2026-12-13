/// The report writer replaces the whole file atomically and leaves
/// it owner-only, even when the old file was world-readable.
#[test]
fn write_private_replaces_atomically_and_is_owner_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.md");
    super::write_private(&path, "first version, quite long\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    super::write_private(&path, "second\n").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "second\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["report.md".to_string()], "no temp files left");
}
