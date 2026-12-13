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
mod tests;
