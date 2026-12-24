use super::*;

pub(crate) fn fixture(dir: &Path) -> PathBuf {
    let value = json!({
        "goals": [{"goal": "fix parser", "acceptance": "tests pass"}],
        "plan": {"assessment": crate::agent::difficulty::test_assessment(&[]), "steps": [{"do": "build it", "how": "h", "verify": "v", "goal": 1}, {"do": "test it", "how": "h", "verify": "v", "goal": 1}]}
    });
    brief::write_plan(dir, &brief::plan_from_value(&value, "").unwrap()).unwrap();
    let path = dir.join("brief.md");
    std::fs::write(&path, "worker brief").unwrap();
    path
}

#[tokio::test]
async fn validates_step_and_text_bounds_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let tool = StepDoneTool::for_brief(&fixture(dir.path())).unwrap();
    let ctx = ToolContext {
        cwd: dir.path().to_path_buf(),
    };
    for (args, expected) in [
        (json!({"step": 0, "summary": "ok"}), "integer from 1 to 2"),
        (json!({"step": 3, "summary": "ok"}), "integer from 1 to 2"),
        (json!({"step": 1.5, "summary": "ok"}), "integer from 1 to 2"),
        (json!({"step": 1}), "summary"),
        (json!({"step": 1, "summary": " "}), "summary"),
        (
            json!({"step": 1, "summary": "é".repeat(SUMMARY_CHARS + 1)}),
            "summary",
        ),
        (
            json!({"step": 1, "summary": "ok", "files": vec!["f"; LIST_ITEMS + 1]}),
            "files",
        ),
        (
            json!({"step": 1, "summary": "ok", "files": [false]}),
            "files[0]",
        ),
        (
            json!({"step": 1, "summary": "ok", "checks": ["x".repeat(ITEM_CHARS + 1)]}),
            "checks[0]",
        ),
        (
            json!({"step": 1, "summary": "ok", "path": "/tmp/x"}),
            "only step",
        ),
    ] {
        let err = tool.execute(args, &ctx).await.unwrap_err().to_string();
        assert!(err.contains(expected), "{err}");
    }
    assert!(!dir.path().join(brief::STEPS_DIR).exists());
}

#[tokio::test]
async fn archives_private_delivery_updates_in_place_and_journals_ordinal_only() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let tool = StepDoneTool::for_brief(&fixture(dir.path())).unwrap();
    let ctx = ToolContext {
        cwd: elsewhere.path().to_path_buf(),
    };
    let out = tool.execute(json!({"step": 2, "summary": "private-note", "files": ["private-file"], "checks": ["private-check"]}), &ctx).await.unwrap();
    assert_eq!(out.content, "Completed 1/2.");
    assert!(!elsewhere.path().join("steps").exists());
    let path = dir.path().join("steps/02.md");
    let body = std::fs::read_to_string(&path).unwrap();
    for expected in [
        "# Step 2: test it",
        "Goal 1: fix parser",
        "Acceptance: tests pass",
        "## Summary\n\nprivate-note",
        "## Files\n\n- private-file",
        "## Checks\n\n- private-check",
    ] {
        assert!(body.contains(expected), "{body}");
    }
    let at = body
        .lines()
        .find_map(|l| l.strip_prefix("Completed: "))
        .unwrap();
    assert!(chrono::DateTime::parse_from_rfc3339(at).is_ok());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let out = tool
        .execute(json!({"step": 2, "summary": "replacement"}), &ctx)
        .await
        .unwrap();
    assert_eq!(out.content, "Completed 1/2.");
    assert_eq!(brief::submitted_steps(dir.path(), 2), 0b10);
    assert_eq!(
        std::fs::read_dir(dir.path().join("steps")).unwrap().count(),
        1
    );
    let body = std::fs::read_to_string(&path).unwrap();
    assert!(
        body.contains("replacement") && !body.contains("private-"),
        "{body}"
    );
    let journal = std::fs::read_to_string(dir.path().join("timeline.jsonl")).unwrap();
    assert!(
        !journal.contains("private-")
            && !journal.contains("replacement")
            && !journal.contains("test it"),
        "{journal}"
    );
    let events: Vec<Value> = journal
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .filter(|v: &Value| v["k"] == "step")
        .collect();
    assert_eq!(events.len(), 2);
    for event in events {
        assert_eq!(event["step"], 2);
        assert!(event.as_object().unwrap().keys().all(|k| matches!(
            k.as_str(),
            "v" | "seq" | "proc" | "at" | "mono" | "k" | "step" | "dispatch" | "dropped"
        )));
    }
}
