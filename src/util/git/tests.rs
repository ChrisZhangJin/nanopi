use super::*;
use std::io::Write;

struct TempDir(std::path::PathBuf);
impl TempDir {
    fn new() -> Self {
        let mut p = std::env::temp_dir();
        p.push(format!("nanopi-git-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_head(dir: &Path, contents: &str) {
    let git = dir.join(".git");
    std::fs::create_dir_all(&git).unwrap();
    let mut f = std::fs::File::create(git.join("HEAD")).unwrap();
    f.write_all(contents.as_bytes()).unwrap();
}

#[test]
fn reads_branch_name() {
    let td = TempDir::new();
    write_head(&td.0, "ref: refs/heads/feature/xyz\n");
    assert_eq!(branch_of(&td.0).as_deref(), Some("feature/xyz"));
}

#[test]
fn detached_head_returns_short_sha() {
    let td = TempDir::new();
    write_head(&td.0, "1234567abcdef1234567abcdef1234567abcdef0\n");
    let b = branch_of(&td.0);
    assert_eq!(b.as_deref(), Some("HEAD@1234567"));
}

#[test]
fn no_repo_returns_none() {
    let td = TempDir::new();
    assert!(branch_of(&td.0).is_none());
}

#[test]
fn walks_up_to_parent_repo() {
    let td = TempDir::new();
    write_head(&td.0, "ref: refs/heads/main\n");
    let sub = td.0.join("a/b/c");
    std::fs::create_dir_all(&sub).unwrap();
    assert_eq!(branch_of(&sub).as_deref(), Some("main"));
}
