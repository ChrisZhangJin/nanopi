//! `edit` tool — replaces `oldText` with `newText` in a file.
//!
//! Errors if `oldText` is not found or matches more than once (ambiguous).
//!
//! Refuses to edit outside cwd (`tool::resolve_in_cwd`), same boundary
//! as `write`.

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::agent::context::ToolSpec;
use crate::tool::{file_state, Tool, ToolContext, ToolError, ToolOutput};

pub struct EditTool;

/// Parse the optional `expectedVersion` argument.
///
/// Absent and `null` are the same thing (no check) so a model emitting
/// `"expectedVersion": null` gets today's behaviour, not an error — the
/// argument must stay opt-in (docs/design/safe-code-editing.md §3).
fn parse_expected_version(args: &Value) -> Result<Option<String>, ToolError> {
    match args.get("expectedVersion") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(ToolError::InvalidArgs(
            "expectedVersion must be a string (the `version` value from read metadata)".into(),
        )),
    }
}

#[async_trait]
impl Tool for EditTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description: "Replace exact text in a file. Errors if oldText is not found or appears more than once.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "oldText": {"type": "string", "description": "Exact text to replace."},
                    "newText": {"type": "string", "description": "Replacement text."},
                    "expectedVersion": {"type": "string", "description": "Optional: the `version` value from read metadata. If given and the file no longer matches, nothing is written and you are told to re-read."}
                },
                "required": ["path", "oldText", "newText"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let path_str = args["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("path must be a string".into()))?;
        let old = args["oldText"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("oldText must be a string".into()))?;
        let new = args["newText"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("newText must be a string".into()))?;
        let expected = parse_expected_version(&args)?;

        // Resolve path with cwd boundary check.
        let abs = crate::tool::resolve_in_cwd(&ctx.cwd, path_str)
            .map_err(ToolError::Execution)?;

        // Stale-write guard (ISO-03).
        file_state::global()
            .check(&abs)
            .map_err(ToolError::Execution)?;

        // Opt-in optimistic-concurrency check (§3): compare against the
        // version token `read` reported. Checked early so a stale
        // expectedVersion fails before the content is even read.
        if let Some(v) = &expected {
            file_state::check_version(&abs, v).map_err(ToolError::Execution)?;
        }

        let content = std::fs::read_to_string(&abs)
            .map_err(|e| ToolError::Execution(format!("cannot read {}: {e}", abs.display())))?;

        let count = content.matches(old).count();
        if count == 0 {
            return Err(ToolError::Execution("oldText not found in file".into()));
        }
        if count > 1 {
            return Err(ToolError::Execution(format!(
                "oldText is ambiguous: matches {count} locations"
            )));
        }

        let updated = content.replacen(old, new, 1);

        // Re-check immediately before the rename. The design narrows
        // the check-to-rename window (§3: optimistic concurrency, not a
        // lock) — this halves it relative to checking once up front.
        if let Some(v) = &expected {
            file_state::check_version(&abs, v).map_err(ToolError::Execution)?;
        }
        file_state::guarded_write(&abs, updated.as_bytes()).map_err(ToolError::Execution)?;

        // Compute a tiny diff metadata (count of removed/added lines).
        let old_lines: Vec<&str> = old.lines().collect();
        let new_lines: Vec<&str> = new.lines().collect();

        Ok(ToolOutput {
            content: format!(
                "edited {}: -{} +{} lines",
                abs.display(),
                old_lines.len(),
                new_lines.len()
            ),
            is_error: false,
            images: Vec::new(),
            metadata: Some(json!({
                "path": abs.display().to_string(),
                "removed_lines": old_lines.len(),
                "added_lines": new_lines.len(),
            })),
        })
    }
}

#[cfg(test)]
mod tests {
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
            dir.join("..").join(outside.file_name().unwrap()).join("victim.txt")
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
            .execute(json!({"path": "f.txt", "oldText": "fox", "newText": "bar"}), &ctx)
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
            .execute(json!({"path": "f.txt", "oldText": "a", "newText": "x"}), &ctx)
            .await
            .unwrap();
        EditTool
            .execute(json!({"path": "f.txt", "oldText": "b", "newText": "y"}), &ctx)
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
            .execute(json!({"path": "in.txt", "oldText": "original", "newText": "pwned"}), &ctx)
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
            .execute(json!({"path": "f.txt", "oldText": "two", "newText": "three"}), &ctx)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "three\n");

        // `"expectedVersion": null` is the same as omitting it — models
        // emit null for "not set" and must not get an error for it.
        EditTool
            .execute(
                json!({"path": "f.txt", "oldText": "three", "newText": "four", "expectedVersion": null}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "four\n");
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
        let v = out.metadata.unwrap()["version"].as_str().unwrap().to_string();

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
}
