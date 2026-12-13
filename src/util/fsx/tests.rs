use super::*;

fn tmp() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-fsx-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn atomic_write_leaves_no_tmp() {
    let d = tmp();
    let f = d.join("a.txt");
    std::fs::write(&f, "old").unwrap();
    atomic_write(&f, b"new").unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "new");
    let left: Vec<_> = std::fs::read_dir(&d)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(left.is_empty());
    // Failure path: target dir does not exist -> error, nothing left.
    assert!(atomic_write(&d.join("nope/x.txt"), b"x").is_err());
    let _ = std::fs::remove_dir_all(&d);
}

#[cfg(unix)]
#[test]
fn atomic_write_preserves_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let d = tmp();
    let f = d.join("s.sh");
    std::fs::write(&f, "a").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o750)).unwrap();
    atomic_write(&f, b"b").unwrap();
    let mode = std::fs::metadata(&f).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o750);
    let _ = std::fs::remove_dir_all(&d);
}

#[cfg(unix)]
#[test]
fn atomic_write_private_is_owner_only_even_over_a_wider_file() {
    use std::os::unix::fs::PermissionsExt;
    let d = tmp();
    let f = d.join("p.json");
    std::fs::write(&f, "a").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
    atomic_write_private(&f, b"b").unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "b");
    assert_eq!(
        std::fs::metadata(&f).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let _ = std::fs::remove_dir_all(&d);
}
