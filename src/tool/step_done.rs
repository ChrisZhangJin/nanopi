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
pub(super) mod tests;
