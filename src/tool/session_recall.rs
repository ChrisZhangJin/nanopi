//! Search the current session's append-only transcript. Compaction keeps a
//! small brief in model context; this tool makes every older message, tool
//! call and result available on demand without putting it back in every
//! prompt.
//!
//! The transcript path is never taken from the model or a shared pointer:
//! [`SESSION_PATH`] is bound per tool call by `agent::loop_::run_one_tool`,
//! so a call can only read the session that is running it. The output names
//! entries by JSONL line number and the session by id, never by path.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::agent::context::ToolSpec;
use crate::tool::args::opt_str;
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

const MAX_SESSION_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RESULTS: usize = 10;
const MAX_SNIPPET_CHARS: usize = 900;

tokio::task_local! {
    // Bound by the tool runner, not supplied by the model or a shared cwd
    // pointer. Concurrent children and --no-session runs keep their own history.
    pub(crate) static SESSION_PATH: PathBuf;
}

pub struct SessionRecallTool;

#[async_trait]
impl Tool for SessionRecallTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "session_recall".into(),
            description: "Search older messages, tool calls, and results in the current session's full history. Compaction keeps a structured recent brief; use this tool to recover details that are no longer in context. Returns matching JSONL entry numbers and excerpts around the match. Use entry and offset to read further details. Search terms are matched as case-insensitive OR terms.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "One or more keywords or a phrase to find in the current session history."
                    },
                    "entry": {
                        "type": "integer", "minimum": 1,
                        "description": "Read a specific JSONL entry number returned by search instead of searching."
                    },
                    "offset": {
                        "type": "integer", "minimum": 0,
                        "description": "Character offset within entry (default 0); each page contains up to 900 characters."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum matches, from 1 to 10 (default 5)."
                    }
                },
                "anyOf": [{"required": ["query"]}, {"required": ["entry"]}]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let path = SESSION_PATH.try_with(Clone::clone).map_err(|_| {
            ToolError::Execution("no session history is available in this run".into())
        })?;
        tokio::task::spawn_blocking(move || search(&path, &args))
            .await
            .map_err(|e| ToolError::Execution(format!("history search failed: {e}")))?
    }
}

fn search(path: &Path, args: &Value) -> Result<ToolOutput, ToolError> {
    let query = opt_str(args, "query")
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let terms: Vec<&str> = query.split_whitespace().take(64).collect();
    let entry = args["entry"].as_u64().filter(|entry| *entry > 0);
    if terms.is_empty() && entry.is_none() {
        return Err(ToolError::InvalidArgs(
            "query must contain at least one word, or entry must be a positive number".into(),
        ));
    }
    let limit = args["limit"]
        .as_u64()
        .unwrap_or(5)
        .clamp(1, MAX_RESULTS as u64) as usize;
    // Our own wording: an io error here would otherwise be the only place
    // the tool could surface something about the file.
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ToolError::Execution(
                "no session history is available in this run".into(),
            ))
        }
        Err(e) => {
            return Err(ToolError::Execution(format!(
                "session history could not be opened ({:?})",
                e.kind()
            )))
        }
    };
    if file.metadata()?.len() > MAX_SESSION_BYTES {
        return Err(ToolError::Execution(
            "session history exceeds the 64 MiB search limit".into(),
        ));
    }
    let mut reader = BufReader::new(file.take(MAX_SESSION_BYTES));
    let mut line = Vec::new();
    let mut line_number = 0usize;
    let mut session_id = None;
    let mut matches = Vec::new();
    let mut selected = None;
    while reader.read_until(b'\n', &mut line)? > 0 {
        line_number += 1;
        if line_number == 1 {
            // The header names the session; shown instead of its path.
            session_id = serde_json::from_slice::<Value>(&line).ok().and_then(|v| {
                (v["type"] == "session")
                    .then(|| v["id"].as_str().map(sanitize_id))
                    .flatten()
            });
        }
        if entry.is_some_and(|entry| entry != line_number as u64) {
            line.clear();
            continue;
        }
        if let Ok(value) = serde_json::from_slice::<Value>(&line) {
            let text = searchable_text(&value);
            if entry.is_some() {
                let total = text.chars().count();
                let offset = args["offset"].as_u64().unwrap_or(0).min(total as u64) as usize;
                let page: String = text.chars().skip(offset).take(MAX_SNIPPET_CHARS).collect();
                let next = offset + page.chars().count();
                selected = Some(format!(
                    "#{line_number} [{}] (offset {offset}, next offset {next}, total {total} characters)\n{page}",
                    entry_label(&value),
                ));
                break;
            }
            let lower = text.to_lowercase();
            let score = terms.iter().filter(|term| lower.contains(**term)).count();
            if score > 0 {
                matches.push((
                    score,
                    line_number,
                    entry_label(&value),
                    excerpt(&text, &terms),
                ));
                // Retain only the best bounded excerpts, never the whole transcript.
                matches.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
                matches.truncate(limit);
            }
        }
        line.clear();
    }
    let mut output = selected.unwrap_or_else(|| {
        if let Some(entry) = entry {
            return format!("Session entry {entry} was not found.");
        }
        if matches.is_empty() {
            return format!("No session entries matched {query:?}.");
        }
        let mut output = format!("Session history matches for {query:?} (highest ranked, then newest). References are JSONL entry numbers; use session_recall(entry: N, offset: 0) for details.\n");
        for (_, number, label, text) in matches {
            output.push_str(&format!("\n#{number} [{label}] {text}"));
        }
        output
    });
    if let Some(id) = session_id {
        output.push_str(&format!("\nSession: {id}"));
    }
    Ok(ToolOutput {
        content: output,
        is_error: false,
        metadata: None,
        images: Vec::new(),
    })
}

/// Session ids are validated on creation; still never echo anything but a
/// short run of id-safe characters back.
fn sanitize_id(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(64)
        .collect()
}

fn excerpt(text: &str, terms: &[&str]) -> String {
    // Locate on the original characters: Unicode lowercasing can expand a
    // character, so offsets into a lowercased string are not safe to reuse.
    let lowered = text.to_lowercase();
    let found = terms
        .iter()
        .filter_map(|term| lowered.find(term))
        .min()
        .unwrap_or(0);
    let mut lower_bytes = 0;
    let mut original_index = 0usize;
    for c in text.chars() {
        if lower_bytes >= found {
            break;
        }
        lower_bytes += c.to_lowercase().map(char::len_utf8).sum::<usize>();
        original_index += 1;
    }
    let start = original_index.saturating_sub(120);
    let snippet: String = text
        .chars()
        .skip(start)
        .take(MAX_SNIPPET_CHARS + 1)
        .collect();
    let prefix = if start > 0 { "…" } else { "" };
    format!(
        "{prefix}{}",
        clip_chars(&snippet, MAX_SNIPPET_CHARS).replace('\t', "    ")
    )
}

fn entry_label(value: &Value) -> String {
    let kind = value["type"].as_str().unwrap_or("entry");
    let role = value["role"].as_str();
    let label = match (kind, role) {
        ("message", Some(role)) => format!("message:{role}"),
        ("tool_call", _) => format!(
            "tool_call:{}",
            value["tool_name"].as_str().unwrap_or("tool")
        ),
        ("tool_result", _) => "tool_result".into(),
        _ => kind.into(),
    };
    label.chars().filter(|c| !c.is_control()).take(80).collect()
}

fn searchable_text(value: &Value) -> String {
    let mut out = String::new();
    for key in ["role", "tool_name", "content", "summary", "name"] {
        if let Some(value) = value.get(key) {
            collect_text(value, &mut out);
            out.push(' ');
        }
    }
    if let Some(arguments) = value.get("arguments") {
        out.push_str(&arguments.to_string());
    }
    // Model and tool text can carry terminal escapes; keep only layout.
    out.chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

fn collect_text(value: &Value, out: &mut String) {
    match value {
        Value::String(s) => {
            out.push_str(s);
            out.push(' ');
        }
        Value::Array(items) => {
            for item in items {
                collect_text(item, out);
            }
        }
        Value::Object(fields) => {
            if let Some(text) = fields.get("text") {
                collect_text(text, out);
            }
        }
        _ => {}
    }
}

fn clip_chars(text: &str, limit: usize) -> String {
    crate::util::text::clip(text, limit).replace('\n', " ")
}

#[cfg(test)]
mod tests;
