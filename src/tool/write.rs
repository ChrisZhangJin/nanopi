//! `write` tool — overwrites or creates a file with the given content.
//!
//! Refuses to write outside cwd (`tool::resolve_in_cwd`). `read` has no
//! such guard on purpose — it is the mutation that needs bounding, not
//! the reading. Creates parent dirs as needed, but only after the path
//! has been accepted.

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::agent::context::ToolSpec;
use crate::tool::{file_state, Tool, ToolContext, ToolError, ToolOutput};

pub struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".into(),
            description: "Write content to a file, overwriting if it exists. Creates parent directories as needed.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute path or path relative to cwd."
                    },
                    "content": {
                        "type": "string",
                        "description": "Content to write to the file."
                    }
                },
                "required": ["path", "content"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let path_str = args["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("path must be a string".into()))?;
        let content = args["content"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("content must be a string".into()))?;

        // Reject anything that resolves outside cwd. Checked before the
        // `create_dir_all` below — a rejected path must not leave
        // directories behind outside the tree on its way to being
        // refused.
        let abs = crate::tool::resolve_in_cwd(&ctx.cwd, path_str)
            .map_err(ToolError::Execution)?;

        // Stale-write guard (ISO-03): refuse if another process changed
        // the file since this process read it.
        file_state::global()
            .check(&abs)
            .map_err(ToolError::Execution)?;

        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                ToolError::Execution(format!("cannot create parent {}: {e}", parent.display()))
            })?;
        }

        // Symlink / hard-link refusal, atomic temp+rename, stamp refresh.
        // Tool calls in one batch run concurrently, so a `bash` call can
        // swap the final component for a symlink after `resolve_in_cwd`;
        // the explicit `symlink_metadata` refusal covers that, and rename
        // replaces rather than follows a link in any case.
        file_state::guarded_write(&abs, content.as_bytes()).map_err(ToolError::Execution)?;

        Ok(ToolOutput {
            content: format!("wrote {} bytes to {}", content.len(), abs.display()),
            is_error: false,
            images: Vec::new(),
            metadata: Some(json!({"path": abs.display().to_string(), "bytes": content.len()})),
        })
    }
}

#[cfg(test)]
mod tests;
