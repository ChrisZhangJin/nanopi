use super::*;

fn tmp() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-fstate-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn unchanged_file_passes() {
    let d = tmp();
    let f = d.join("a.txt");
    std::fs::write(&f, "hello").unwrap();
    let t = FileStateTracker::new();
    t.record(&f).unwrap();
    assert!(t.check(&f).is_ok());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn same_length_rewrite_is_detected() {
    let d = tmp();
    let f = d.join("a.txt");
    std::fs::write(&f, "hello").unwrap();
    let t = FileStateTracker::new();
    t.record(&f).unwrap();
    std::fs::write(&f, "jello").unwrap();
    let e = t.check(&f).unwrap_err();
    assert!(e.contains("file changed since you read it — re-read first"));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn untracked_path_passes() {
    let d = tmp();
    let t = FileStateTracker::new();
    assert!(t.check(&d.join("never.txt")).is_ok());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn deleted_file_is_changed() {
    let d = tmp();
    let f = d.join("a.txt");
    std::fs::write(&f, "x").unwrap();
    let t = FileStateTracker::new();
    t.record(&f).unwrap();
    std::fs::remove_file(&f).unwrap();
    assert!(t.check(&f).is_err());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn update_after_own_write_passes() {
    let d = tmp();
    let f = d.join("a.txt");
    std::fs::write(&f, "one").unwrap();
    let t = FileStateTracker::new();
    t.record(&f).unwrap();
    std::fs::write(&f, "two two").unwrap();
    t.update(&f);
    assert!(t.check(&f).is_ok());
    let _ = std::fs::remove_dir_all(&d);
}
