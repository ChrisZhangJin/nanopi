//! `find` tool — recursively find paths whose relative form matches a regex.
//!
//! Read-only, cwd-bounded. Skips a small ignore list (`.git`, `node_modules`,
//! `target`, `.venv`, `dist`, `build`) plus dotfiles at any depth (unless
//! `all=true`). Caps at 1000 results.
//!
//! The agents archive (`paths::project_agents_dir`, `.nanopi/agents/`) is
//! always excluded regardless of `all` (D-08) — agents must not search other
//! agents' briefs/reports/transcripts. This exclusion is path-based, not
//! name-based, so `.nanopi/skills` stays searchable with `all=true`.

use std::path::Path;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::agent::context::ToolSpec;
use crate::tool::{resolve_dir, Tool, ToolContext, ToolError, ToolOutput};

const MAX_RESULTS: usize = 1000;
const MAX_DEPTH: usize = 32;
const IGNORE_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "dist",
    "build",
    ".direnv",
];

pub struct FindTool;

#[async_trait]
impl Tool for FindTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "find".into(),
            description: "Recursively find files/dirs whose relative path (from `path`) matches a regex. Read-only; skips .git/node_modules/target and dotfiles by default.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Regex applied to each relative path (e.g. `\\.rs$` for Rust files)."
                    },
                    "path": {
                        "type": "string",
                        "description": "Base directory (absolute or relative to cwd). Defaults to cwd."
                    },
                    "all": {
                        "type": "boolean",
                        "description": "Include dotfiles/dotdirs and ignored dirs."
                    }
                },
                "required": ["pattern"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let pattern = args["pattern"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("pattern must be a string".into()))?;
        // Same compiled language as `grep` (ASCII `\w`/`\b`/`(?i)`),
        // which the feature-less Unicode mode would reject.
        let re = crate::tool::build_regex(pattern, false)
            .map_err(|e| ToolError::InvalidArgs(format!("invalid regex: {e}")))?;
        let base_str = args["path"].as_str().unwrap_or(".");
        let all = args["all"].as_bool().unwrap_or(false);
        let base = resolve_dir(&ctx.cwd, base_str)?;
        let agents_root = crate::paths::project_agents_dir(&ctx.cwd);
        let agents_root = std::fs::canonicalize(&agents_root).unwrap_or(agents_root);

        let mut results: Vec<String> = Vec::new();
        let mut truncated = false;
        if is_within_agents_root(&base, &agents_root) {
            // Base itself is inside (or is) the archive root: nothing to return.
        } else {
            walk(
                &base,
                &base,
                &re,
                all,
                0,
                &mut results,
                &mut truncated,
                &agents_root,
            );
        }

        results.sort();
        let out = if results.is_empty() {
            String::new()
        } else {
            results.join("\n") + "\n"
        };

        Ok(ToolOutput {
            content: out,
            is_error: false,
            images: Vec::new(),
            metadata: Some(json!({
                "base": base.display().to_string(),
                "matches": results.len(),
                "truncated": truncated,
            })),
        })
    }
}

use crate::paths::is_within_agents_root;

#[allow(clippy::too_many_arguments)]
fn walk(
    root: &Path,
    dir: &Path,
    re: &regex::bytes::Regex,
    all: bool,
    depth: usize,
    out: &mut Vec<String>,
    truncated: &mut bool,
    agents_root: &Path,
) {
    if *truncated || depth > MAX_DEPTH {
        return;
    }
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for e in read.flatten() {
        if out.len() >= MAX_RESULTS {
            *truncated = true;
            return;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let full = e.path();
        // D-08: always skip the agents archive, regardless of `all`.
        if is_within_agents_root(&full, agents_root) {
            continue;
        }
        if !all {
            if name.starts_with('.') {
                continue;
            }
            if is_dir && IGNORE_DIRS.contains(&name.as_str()) {
                continue;
            }
        }
        let rel = full.strip_prefix(root).unwrap_or(&full);
        let rel_str = rel.to_string_lossy();
        if re.is_match(rel_str.as_bytes()) {
            out.push(rel_str.into_owned());
        }
        if is_dir {
            walk(root, &full, re, all, depth + 1, out, truncated, agents_root);
        }
    }
}

#[cfg(test)]
mod tests;
