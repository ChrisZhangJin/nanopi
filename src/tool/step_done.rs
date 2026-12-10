//! Worker-only delivery of one step from the archived dispatch plan.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::agent::{brief, context::ToolSpec, worker_timeline::TimelineWriter};
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

pub(crate) const NAME: &str = "step_done";
const SUMMARY_CHARS: usize = 2000;
const LIST_ITEMS: usize = 12;
const ITEM_CHARS: usize = 500;

pub(crate) struct StepDoneTool {
    dir: PathBuf,
    timeline: TimelineWriter,
}

impl StepDoneTool {
    pub(crate) fn for_brief(path: &Path) -> Option<Self> {
        let dir = path.parent()?;
        let dir = std::fs::canonicalize(if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        })
        .ok()?;
        brief::load_plan(&dir)?;
        Some(Self {
            timeline: TimelineWriter::for_worker_archive(&dir),
            dir,
        })
    }
}

fn text<'a>(value: &'a Value, field: &str, max: usize) -> Result<&'a str, ToolError> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.chars().take(max + 1).count() <= max)
        .ok_or_else(|| {
            ToolError::InvalidArgs(format!(
                "{field} must be a non-blank string of at most {max} characters"
            ))
        })
}

fn list<'a>(args: &'a Value, field: &str) -> Result<Vec<&'a str>, ToolError> {
    let Some(value) = args.get(field) else {
        return Ok(Vec::new());
    };
    let values = value
        .as_array()
        .filter(|a| a.len() <= LIST_ITEMS)
        .ok_or_else(|| {
            ToolError::InvalidArgs(format!(
                "{field} must be an array of at most {LIST_ITEMS} strings"
            ))
        })?;
    values
        .iter()
        .enumerate()
        .map(|(i, v)| text(v, &format!("{field}[{i}]"), ITEM_CHARS))
        .collect()
}

#[async_trait]
impl Tool for StepDoneTool {
    fn spec(&self) -> ToolSpec {
        let items = json!({"type": "array", "maxItems": LIST_ITEMS,
            "items": {"type": "string", "minLength": 1, "maxLength": ITEM_CHARS}});
        ToolSpec {
            name: NAME.into(),
            description: "Submit a completed dispatch step immediately. Submit the same step again to replace its delivery. Files and checks are optional notes, not paths to write or commands to run.".into(),
            parameters: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["step", "summary"],
                "properties": {
                    "step": {"type": "integer", "minimum": 1, "maximum": brief::PLAN_MAX_STEPS},
                    "summary": {"type": "string", "minLength": 1, "maxLength": SUMMARY_CHARS},
                    "files": items,
                    "checks": items,
                }
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let fields = args
            .as_object()
            .ok_or_else(|| ToolError::InvalidArgs("expected an object".into()))?;
        if fields
            .keys()
            .any(|k| !matches!(k.as_str(), "step" | "summary" | "files" | "checks"))
        {
            return Err(ToolError::InvalidArgs(
                "only step, summary, files and checks are accepted".into(),
            ));
        }
        let plan = brief::load_plan(&self.dir)
            .ok_or_else(|| ToolError::Execution("no valid archived dispatch plan".into()))?;
        let total = plan.steps.len();
        let num = args["step"]
            .as_u64()
            .filter(|n| (1..=total as u64).contains(n))
            .ok_or_else(|| {
                ToolError::InvalidArgs(format!("step must be an integer from 1 to {total}"))
            })? as usize;
        let summary = text(&args["summary"], "summary", SUMMARY_CHARS)?;
        let files = list(&args, "files")?;
        let checks = list(&args, "checks")?;
        let step = &plan.steps[num - 1];
        let goal = &plan.goals[step.goal - 1];
        let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut body = format!("# Step {num}: {}\n\nGoal {}: {}\n\nAcceptance: {}\n\nCompleted: {at}\n\n## Summary\n\n{}\n", step.text, step.goal, goal.goal, goal.acceptance, summary.trim());
        for (heading, entries) in [("Files", files), ("Checks", checks)] {
            body.push_str(&format!("\n## {heading}\n\n"));
            if entries.is_empty() {
                body.push_str("(none submitted)\n");
            }
            for entry in entries {
                // Keep even multiline notes inside their list item.
                body.push_str(&format!("- {}\n", entry.trim().replace('\n', "\n  ")));
            }
        }

        let steps_dir = self.dir.join(brief::STEPS_DIR);
        match std::fs::create_dir(&steps_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        if !std::fs::symlink_metadata(&steps_dir)?.is_dir() {
            return Err(ToolError::Execution(
                "archive steps path is not a directory".into(),
            ));
        }
        brief::write_private_atomic(&brief::step_file(&steps_dir, num), &body)?;
        self.timeline.step(num as u8);
        // Drain before acknowledging: a worker may exit right after the tool.
        let _ = self.timeline.flush_async().await;
        let done = brief::submitted_steps(&self.dir, total).count_ones();
        Ok(ToolOutput {
            content: format!("Completed {done}/{total}."),
            is_error: false,
            images: Vec::new(),
            metadata: None,
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(crate) fn fixture(dir: &Path) -> PathBuf {
        let value = json!({
            "goals": [{"goal": "fix parser", "acceptance": "tests pass"}],
            "plan": {"steps": [{"text": "build it", "goal": 1}, {"text": "test it", "goal": 1}]}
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
}
