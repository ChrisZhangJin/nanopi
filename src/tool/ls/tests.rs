use super::*;
use std::path::PathBuf;

fn tmp() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-ls-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    std::fs::canonicalize(&p).unwrap()
}

#[tokio::test]
async fn lists_files_and_dirs_sorted() {
    let dir = tmp();
    std::fs::write(dir.join("b.txt"), "b").unwrap();
    std::fs::write(dir.join("a.txt"), "a").unwrap();
    std::fs::create_dir(dir.join("subdir")).unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = LsTool.execute(json!({}), &ctx).await.unwrap();
    let lines: Vec<&str> = out.content.lines().collect();
    assert_eq!(lines, vec!["subdir/", "a.txt", "b.txt"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn hides_dotfiles_by_default() {
    let dir = tmp();
    std::fs::write(dir.join(".hidden"), "").unwrap();
    std::fs::write(dir.join("visible.txt"), "").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = LsTool.execute(json!({}), &ctx).await.unwrap();
    assert!(out.content.contains("visible.txt"));
    assert!(!out.content.contains(".hidden"));
    let out2 = LsTool.execute(json!({"all": true}), &ctx).await.unwrap();
    assert!(out2.content.contains(".hidden"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// v0.9.2 relaxed the read-only sandbox to match PI / Claude Code.
/// Absolute paths outside cwd now succeed when the target exists
/// and is a directory.
#[tokio::test]
async fn absolute_path_outside_cwd_is_allowed() {
    let cwd = tmp();
    let other = tmp();
    std::fs::write(other.join("marker.txt"), "").unwrap();
    let ctx = ToolContext { cwd: cwd.clone() };
    let out = LsTool
        .execute(json!({"path": other.display().to_string()}), &ctx)
        .await
        .unwrap();
    assert!(out.content.contains("marker.txt"));
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&other);
}

#[tokio::test]
async fn errors_on_non_directory() {
    let dir = tmp();
    std::fs::write(dir.join("file.txt"), "x").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let r = LsTool.execute(json!({"path": "file.txt"}), &ctx).await;
    assert!(r.is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
