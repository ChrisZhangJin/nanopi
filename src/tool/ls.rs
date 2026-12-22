//! `ls` tool — list directory entries. Read-only, cwd-bounded.
//!
//! Output: one line per entry, dirs suffixed with `/`. Sorted alphabetically
//! with dirs before files. Capped at 1000 entries; overflow noted in
//! metadata.

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::agent::context::ToolSpec;
use crate::tool::args::opt_str;
use crate::tool::{resolve_dir, Tool, ToolContext, ToolError, ToolOutput};

const MAX_ENTRIES: usize = 1000;

pub struct LsTool;

#[async_trait]
impl Tool for LsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ls".into(),
            description: "List directory contents. Read-only; must be within cwd. Sorted (dirs first). Hidden entries excluded unless all=true.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Directory path (absolute or relative to cwd). Defaults to cwd."
                    },
                    "all": {
                        "type": "boolean",
                        "description": "Include entries starting with '.'"
                    }
                }
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let path_str = opt_str(&args, "path").unwrap_or(".");
        let show_hidden = args["all"].as_bool().unwrap_or(false);
        let abs = resolve_dir(&ctx.cwd, path_str)?;

        let mut entries: Vec<(bool, String)> = Vec::new();
        let read = std::fs::read_dir(&abs)
            .map_err(|e| ToolError::Execution(format!("cannot list {}: {e}", abs.display())))?;
        for e in read {
            let e = e.map_err(ToolError::Io)?;
            let name = e.file_name().to_string_lossy().into_owned();
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            entries.push((is_dir, name));
        }
        // Dirs first, then files. Both alpha-sorted.
        entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        let total = entries.len();
        let truncated = total > MAX_ENTRIES;
        entries.truncate(MAX_ENTRIES);

        let out: String = entries
            .into_iter()
            .map(|(is_dir, n)| if is_dir { format!("{n}/") } else { n })
            .collect::<Vec<_>>()
            .join("\n");

        Ok(ToolOutput {
            content: if out.is_empty() {
                String::new()
            } else {
                out + "\n"
            },
            is_error: false,
            images: Vec::new(),
            metadata: Some(json!({
                "path": abs.display().to_string(),
                "entries": total,
                "truncated": truncated,
            })),
        })
    }
}

#[cfg(test)]
mod tests;
