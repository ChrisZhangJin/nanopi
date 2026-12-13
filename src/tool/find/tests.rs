use super::*;
use std::path::PathBuf;

fn tmp() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-find-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    std::fs::canonicalize(&p).unwrap()
}

#[tokio::test]
async fn finds_files_by_extension() {
    let dir = tmp();
    std::fs::write(dir.join("a.rs"), "").unwrap();
    std::fs::write(dir.join("b.txt"), "").unwrap();
    std::fs::create_dir(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub").join("c.rs"), "").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = FindTool
        .execute(json!({"pattern": "\\.rs$"}), &ctx)
        .await
        .unwrap();
    assert!(out.content.contains("a.rs"));
    assert!(out
        .content
        .contains(&format!("sub{}c.rs", std::path::MAIN_SEPARATOR)));
    assert!(!out.content.contains("b.txt"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn skips_ignored_dirs() {
    let dir = tmp();
    std::fs::create_dir(dir.join("target")).unwrap();
    std::fs::write(dir.join("target").join("junk.rs"), "").unwrap();
    std::fs::write(dir.join("keep.rs"), "").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = FindTool
        .execute(json!({"pattern": "\\.rs$"}), &ctx)
        .await
        .unwrap();
    assert!(out.content.contains("keep.rs"));
    assert!(!out.content.contains("junk.rs"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn invalid_regex_is_error() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    let r = FindTool.execute(json!({"pattern": "["}), &ctx).await;
    assert!(matches!(r, Err(ToolError::InvalidArgs(_))));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: `.`/`[^…]` were fine here (Unicode str regex) but
/// `\w`/`\b`/`(?i)` were rejected for want of Unicode tables. Both
/// families must now compile, with the same language as `grep`.
#[tokio::test]
async fn dot_negated_class_and_perl_classes_work() {
    let dir = tmp();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/same_content.rs"), "").unwrap();
    std::fs::write(dir.join("src/other.rs"), "").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    for pat in [
        "same.content",
        r"same[^/]content\.rs$",
        r"\bsame_\w+\.rs$",
        r"(?i)SAME.CONTENT",
    ] {
        let out = FindTool
            .execute(json!({"pattern": pat}), &ctx)
            .await
            .unwrap();
        assert!(
            out.content.contains("same_content.rs"),
            "{pat:?}: {}",
            out.content
        );
        assert!(
            !out.content.contains("other.rs"),
            "{pat:?}: {}",
            out.content
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn all_true_includes_dotfiles() {
    let dir = tmp();
    std::fs::write(dir.join(".hidden.rs"), "").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = FindTool
        .execute(json!({"pattern": "\\.rs$", "all": true}), &ctx)
        .await
        .unwrap();
    assert!(out.content.contains(".hidden.rs"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn agents_archive_hidden_even_with_all_true() {
    let dir = tmp();
    let agents_dir = dir.join(".nanopi").join("agents").join("r").join("a1");
    std::fs::create_dir_all(&agents_dir).unwrap();
    std::fs::write(agents_dir.join("brief.md"), "secret").unwrap();
    let skills_dir = dir.join(".nanopi").join("skills");
    std::fs::create_dir_all(&skills_dir).unwrap();
    std::fs::write(skills_dir.join("x.md"), "ok").unwrap();

    let ctx = ToolContext { cwd: dir.clone() };
    let out = FindTool
        .execute(json!({"pattern": "\\.md$", "all": true}), &ctx)
        .await
        .unwrap();
    assert!(!out.content.contains("brief.md"));
    assert!(out.content.contains("x.md"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn agents_archive_base_returns_empty() {
    let dir = tmp();
    let agents_dir = dir.join(".nanopi").join("agents").join("r").join("a1");
    std::fs::create_dir_all(&agents_dir).unwrap();
    std::fs::write(agents_dir.join("brief.md"), "secret").unwrap();

    let ctx = ToolContext { cwd: dir.clone() };
    let base = dir.join(".nanopi").join("agents");
    let out = FindTool
        .execute(
            json!({"pattern": ".*", "all": true, "path": base.to_string_lossy()}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(out.content, "");
    let _ = std::fs::remove_dir_all(&dir);
}
