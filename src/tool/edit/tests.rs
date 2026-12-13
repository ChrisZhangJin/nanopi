use super::*;
use std::path::PathBuf;

fn tmp() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-edit-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[tokio::test]
async fn replaces_unique_text() {
    let dir = tmp();
    std::fs::write(dir.join("f.txt"), "hello world\nfoo bar\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    EditTool
        .execute(
            json!({"path": "f.txt", "oldText": "foo bar", "newText": "baz qux"}),
            &ctx,
        )
        .await
        .unwrap();
    let content = std::fs::read_to_string(dir.join("f.txt")).unwrap();
    assert!(content.contains("baz qux"));
    assert!(!content.contains("foo bar"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn errors_when_not_found() {
    let dir = tmp();
    std::fs::write(dir.join("f.txt"), "hello\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let r = EditTool
        .execute(
            json!({"path": "f.txt", "oldText": "missing", "newText": "x"}),
            &ctx,
        )
        .await;
    assert!(matches!(r, Err(ToolError::Execution(_))));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn errors_when_ambiguous() {
    let dir = tmp();
    std::fs::write(dir.join("f.txt"), "foo\nfoo\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let r = EditTool
        .execute(
            json!({"path": "f.txt", "oldText": "foo", "newText": "bar"}),
            &ctx,
        )
        .await;
    match r {
        Err(ToolError::Execution(msg)) => assert!(msg.contains("ambiguous")),
        _ => panic!("expected ambiguous error"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: `edit` carried the same broken guard as `write` —
/// raw `starts_with`, and only on the absolute branch. Both shapes
/// of escape are checked here against a real file outside cwd, so
/// a pass means the edit was refused rather than merely erroring
/// on a missing file.
#[tokio::test]
async fn rejects_traversal_out_of_cwd() {
    let dir = tmp();
    let outside = tmp();
    let target = outside.join("victim.txt");
    std::fs::write(&target, "original\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };

    for path in [
        dir.join("..")
            .join(outside.file_name().unwrap())
            .join("victim.txt")
            .display()
            .to_string(),
        format!(
            "../{}/victim.txt",
            outside.file_name().unwrap().to_string_lossy()
        ),
    ] {
        let r = EditTool
            .execute(
                json!({"path": path, "oldText": "original", "newText": "pwned"}),
                &ctx,
            )
            .await;
        assert!(r.is_err(), "{path} must be refused");
    }

    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "original\n",
        "the file outside cwd must be untouched"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
}

#[tokio::test]
async fn edit_refuses_stale_file() {
    let dir = tmp();
    std::fs::write(dir.join("f.txt"), "foo\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    crate::tool::read::ReadTool
        .execute(json!({"path": "f.txt"}), &ctx)
        .await
        .unwrap();
    std::fs::write(dir.join("f.txt"), "fox\n").unwrap();
    let r = EditTool
        .execute(
            json!({"path": "f.txt", "oldText": "fox", "newText": "bar"}),
            &ctx,
        )
        .await;
    match r {
        Err(ToolError::Execution(m)) => assert!(m.contains("file changed since you read it")),
        other => panic!("expected stale refusal, got {other:?}"),
    }
    assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "fox\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn read_then_two_own_edits_succeed() {
    let dir = tmp();
    std::fs::write(dir.join("f.txt"), "a b\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    crate::tool::read::ReadTool
        .execute(json!({"path": "f.txt"}), &ctx)
        .await
        .unwrap();
    EditTool
        .execute(
            json!({"path": "f.txt", "oldText": "a", "newText": "x"}),
            &ctx,
        )
        .await
        .unwrap();
    EditTool
        .execute(
            json!({"path": "f.txt", "oldText": "b", "newText": "y"}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "x y\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn edit_refuses_hard_link() {
    let base = tmp();
    let outside = base.join("victim.txt");
    std::fs::write(&outside, "original").unwrap();
    let cwd = base.join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::hard_link(&outside, cwd.join("in.txt")).unwrap();
    let ctx = ToolContext { cwd: cwd.clone() };
    let r = EditTool
        .execute(
            json!({"path": "in.txt", "oldText": "original", "newText": "pwned"}),
            &ctx,
        )
        .await;
    assert!(r.is_err());
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "original");
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn preserves_unrelated_content() {
    let dir = tmp();
    std::fs::write(dir.join("f.txt"), "AAA\nkeep me\nCCC\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    EditTool
        .execute(
            json!({"path": "f.txt", "oldText": "AAA", "newText": "BBB"}),
            &ctx,
        )
        .await
        .unwrap();
    let content = std::fs::read_to_string(dir.join("f.txt")).unwrap();
    assert_eq!(content, "BBB\nkeep me\nCCC\n");
    let _ = std::fs::remove_dir_all(&dir);
}

/// §3: `expectedVersion` round-trip. read → version → edit with the
/// matching version succeeds; with a stale version nothing is
/// written; omitting the argument keeps today's behaviour exactly.
#[tokio::test]
async fn expected_version_gates_the_write() {
    let dir = tmp();
    std::fs::write(dir.join("f.txt"), "one\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };

    let out = crate::tool::read::ReadTool
        .execute(json!({"path": "f.txt"}), &ctx)
        .await
        .unwrap();
    let v1 = out.metadata.as_ref().unwrap()["version"]
        .as_str()
        .unwrap()
        .to_string();

    // Matching version → the edit lands.
    EditTool
        .execute(
            json!({"path": "f.txt", "oldText": "one", "newText": "two", "expectedVersion": v1}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "two\n");

    // Stale version (v1 predates the edit above) → refused, bytes
    // untouched, message tells the model to re-read.
    let r = EditTool
        .execute(
            json!({"path": "f.txt", "oldText": "two", "newText": "three", "expectedVersion": v1}),
            &ctx,
        )
        .await;
    match r {
        Err(ToolError::Execution(m)) => {
            assert!(m.contains("expectedVersion does not match"), "{m}");
            assert!(m.contains("re-read"), "{m}");
        }
        other => panic!("stale expectedVersion must be refused, got {other:?}"),
    }
    assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "two\n");

    // No expectedVersion → exactly today's behaviour: the edit lands.
    EditTool
        .execute(
            json!({"path": "f.txt", "oldText": "two", "newText": "three"}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("f.txt")).unwrap(),
        "three\n"
    );

    // `"expectedVersion": null` is the same as omitting it — models
    // emit null for "not set" and must not get an error for it.
    EditTool
        .execute(
            json!({"path": "f.txt", "oldText": "three", "newText": "four", "expectedVersion": null}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("f.txt")).unwrap(),
        "four\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Concurrent external modification between the version check and
/// the write: the pre-rename re-check refuses the edit even though
/// the model's `expectedVersion` was accurate when it called.
#[tokio::test]
async fn expected_version_is_rechecked_immediately_before_the_write() {
    let dir = tmp();
    std::fs::write(dir.join("f.txt"), "original\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };

    let out = crate::tool::read::ReadTool
        .execute(json!({"path": "f.txt"}), &ctx)
        .await
        .unwrap();
    let v = out.metadata.unwrap()["version"]
        .as_str()
        .unwrap()
        .to_string();

    // Another process (editor, git, another tool) writes between the
    // model's read and this edit. Simulated by writing here, exactly
    // the state that race produces.
    std::fs::write(dir.join("f.txt"), "swapped in\n").unwrap();

    let r = EditTool
        .execute(
            json!({"path": "f.txt", "oldText": "swapped in", "newText": "lost update", "expectedVersion": v}),
            &ctx,
        )
        .await;
    assert!(r.is_err(), "the re-check must refuse the write");
    assert_eq!(
        std::fs::read_to_string(dir.join("f.txt")).unwrap(),
        "swapped in\n",
        "the concurrent writer's bytes must survive"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A wrong-typed `expectedVersion` is an argument error before any
/// filesystem access, not a silent ignore.
#[tokio::test]
async fn non_string_expected_version_is_invalid_args() {
    let dir = tmp();
    std::fs::write(dir.join("f.txt"), "x\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let r = EditTool
        .execute(
            json!({"path": "f.txt", "oldText": "x", "newText": "y", "expectedVersion": 42}),
            &ctx,
        )
        .await;
    assert!(matches!(r, Err(ToolError::InvalidArgs(_))));
    assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "x\n");
    let _ = std::fs::remove_dir_all(&dir);
}
