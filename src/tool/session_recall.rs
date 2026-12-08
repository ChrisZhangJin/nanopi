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
    let query = args["query"].as_str().unwrap_or_default().trim().to_lowercase();
    let terms: Vec<&str> = query.split_whitespace().take(64).collect();
    let entry = args["entry"].as_u64().filter(|entry| *entry > 0);
    if terms.is_empty() && entry.is_none() {
        return Err(ToolError::InvalidArgs(
            "query must contain at least one word, or entry must be a positive number".into(),
        ));
    }
    let limit = args["limit"].as_u64().unwrap_or(5).clamp(1, MAX_RESULTS as u64) as usize;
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
                (v["type"] == "session").then(|| v["id"].as_str().map(sanitize_id)).flatten()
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
                matches.push((score, line_number, entry_label(&value), excerpt(&text, &terms)));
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
    Ok(ToolOutput { content: output, is_error: false, metadata: None, images: Vec::new() })
}

/// Session ids are validated on creation; still never echo anything but a
/// short run of id-safe characters back.
fn sanitize_id(id: &str) -> String {
    id.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).take(64).collect()
}

fn excerpt(text: &str, terms: &[&str]) -> String {
    // Locate on the original characters: Unicode lowercasing can expand a
    // character, so offsets into a lowercased string are not safe to reuse.
    let lowered = text.to_lowercase();
    let found = terms.iter().filter_map(|term| lowered.find(term)).min().unwrap_or(0);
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
    let snippet: String = text.chars().skip(start).take(MAX_SNIPPET_CHARS + 1).collect();
    let prefix = if start > 0 { "…" } else { "" };
    format!("{prefix}{}", clip_chars(&snippet, MAX_SNIPPET_CHARS).replace('\t', "    "))
}

fn entry_label(value: &Value) -> String {
    let kind = value["type"].as_str().unwrap_or("entry");
    let role = value["role"].as_str();
    let label = match (kind, role) {
        ("message", Some(role)) => format!("message:{role}"),
        ("tool_call", _) => format!("tool_call:{}", value["tool_name"].as_str().unwrap_or("tool")),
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
    out.chars().filter(|c| !c.is_control() || *c == '\n' || *c == '\t').collect()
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
    let clipped: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        format!("{}…", clipped.replace('\n', " "))
    } else {
        clipped.replace('\n', " ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{append_entry, SessionEntry};

    fn ctx() -> ToolContext {
        ToolContext { cwd: std::env::temp_dir() }
    }

    async fn run(path: &Path, args: Value) -> Result<ToolOutput, ToolError> {
        SESSION_PATH.scope(path.to_path_buf(), SessionRecallTool.execute(args, &ctx())).await
    }

    fn message(role: &str, content: &str) -> SessionEntry {
        SessionEntry::Message {
            id: "m".into(),
            timestamp: "now".into(),
            role: role.into(),
            content: content.into(),
        }
    }

    #[tokio::test]
    async fn searches_the_bound_session_and_returns_entry_refs() {
        let _home = crate::TempNanopiHome::new();
        let cwd = tempfile::tempdir().unwrap();
        let (path, header) =
            crate::session::new_session(cwd.path(), "model", "https://example.test").unwrap();
        append_entry(&path, &message("user", "Please preserve the satellite launch checklist")).unwrap();
        append_entry(
            &path,
            &SessionEntry::ToolCall {
                id: "t1".into(),
                timestamp: "now".into(),
                tool_name: "bash".into(),
                arguments: json!({"command":"cargo test launch_checklist"}),
            },
        )
        .unwrap();

        let out = run(&path, json!({"query":"satellite checklist", "limit":5})).await.unwrap();
        let c = &out.content;
        assert!(c.contains("#2 [message:user]"), "{c}");
        assert!(c.contains("satellite launch checklist"), "{c}");
        assert!(c.contains("#3 [tool_call:bash]"), "{c}");
        assert!(c.contains("cargo test launch_checklist"), "{c}");
        // Ranked: two terms beat one.
        assert!(c.find("#2 ").unwrap() < c.find("#3 ").unwrap(), "{c}");
        // The session is named by id, never by its path.
        assert!(c.ends_with(&format!("\nSession: {}", header.id)), "{c}");
        let file = path.file_name().unwrap().to_string_lossy();
        assert!(!c.contains(&*path.to_string_lossy()) && !c.contains(&*file), "{c}");

        let detail = run(&path, json!({"entry":2,"offset":0})).await.unwrap();
        assert!(detail.content.contains("#2 [message:user]"), "{}", detail.content);
        assert!(
            detail.content.contains("Please preserve the satellite launch checklist"),
            "{}",
            detail.content
        );
        assert!(!detail.content.contains(&*path.to_string_lossy()));

        let none = run(&path, json!({"query":"zebra"})).await.unwrap();
        assert!(none.content.starts_with("No session entries matched"), "{}", none.content);
        let missing = run(&path, json!({"entry":99})).await.unwrap();
        assert!(missing.content.starts_with("Session entry 99 was not found."), "{}", missing.content);
    }

    #[tokio::test]
    async fn pages_long_entries_and_bounds_search_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, "").unwrap();
        let long: String = (0..2500).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        append_entry(&path, &message("assistant", &format!("needle {long}"))).unwrap();
        for i in 0..15 {
            append_entry(&path, &message("user", &format!("needle {i}"))).unwrap();
        }

        let page = run(&path, json!({"entry":1,"offset":0})).await.unwrap().content;
        assert!(page.contains("(offset 0, next offset 900, total "), "{page}");
        let page = run(&path, json!({"entry":1,"offset":900})).await.unwrap().content;
        assert!(page.contains("(offset 900, next offset 1800, "), "{page}");
        // An offset past the end is clamped, not an error.
        let page = run(&path, json!({"entry":1,"offset":1_000_000})).await.unwrap().content;
        assert!(page.contains("next offset"), "{page}");

        let out = run(&path, json!({"query":"needle","limit":50})).await.unwrap().content;
        assert_eq!(out.matches("\n#").count(), MAX_RESULTS, "{out}");
        // Every excerpt stays bounded (900 chars plus the clip marker).
        assert!(out.lines().all(|l| l.chars().count() <= MAX_SNIPPET_CHARS + 40), "{out}");
        // Equal scores: newest first.
        assert!(out.contains("\n#16 "), "{out}");
    }

    #[tokio::test]
    async fn strips_control_characters_from_history_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, "").unwrap();
        append_entry(&path, &message("assistant", "red \u{1b}[31malert\u{7} done")).unwrap();
        let out = run(&path, json!({"query":"alert"})).await.unwrap().content;
        assert!(!out.chars().any(|c| c.is_control() && c != '\n'), "{out:?}");
        assert!(out.contains("[31malert done"), "{out:?}");
    }

    #[tokio::test]
    async fn rejects_empty_search() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, "").unwrap();
        let err = run(&path, json!({"query":"  "})).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)), "{err}");
    }

    #[tokio::test]
    async fn no_bound_session_is_a_clean_error() {
        // Called outside run_one_tool: nothing bound, nothing guessed.
        let err = SessionRecallTool.execute(json!({"query":"anything"}), &ctx()).await.unwrap_err();
        assert_eq!(err.to_string(), "execution failed: no session history is available in this run");
        // A bound path whose file is gone (an ephemeral run already cleaned
        // up) gets the same wording and never echoes the path.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gone.jsonl");
        let err = run(&path, json!({"query":"anything"})).await.unwrap_err();
        assert_eq!(err.to_string(), "execution failed: no session history is available in this run");
    }

    #[tokio::test]
    async fn refuses_history_over_the_size_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.jsonl");
        let f = std::fs::File::create(&path).unwrap();
        f.set_len(MAX_SESSION_BYTES + 1).unwrap();
        let err = run(&path, json!({"query":"x"})).await.unwrap_err();
        assert!(err.to_string().contains("64 MiB"), "{err}");
    }
}
