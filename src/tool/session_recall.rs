//! Search the current project's append-only session transcript. Compaction
//! keeps a small deterministic brief in model context; this tool makes every
//! older message available on demand without putting it back in every prompt.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::agent::context::ToolSpec;
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

const MAX_SESSION_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RESULTS: usize = 10;
const DEFAULT_RESULTS: usize = 3;
const MAX_SNIPPET_CHARS: usize = 900;
const MAX_EXCERPT_CHARS: usize = 420;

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
            description: "Search or read the current session's full history. With empty arguments {}, return the 3 most recent entries by default (set limit to 1–10). Search previews are compact and preserve the matching sentence when possible. Use {\"query\":\"keyword or phrase\"} to search, or {\"entry\":42,\"offset\":0} to read an entry returned by search. Do not send an empty query; omit query to request recent entries. Search terms are case-insensitive OR terms.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string", "minLength": 1,
                        "description": "Optional: a non-empty keyword or phrase to search, e.g. \"session_recall arguments\". Omit to get recent entries."
                    },
                    "entry": {
                        "type": "integer", "minimum": 1,
                        "description": "Required for read mode: a positive JSONL entry number returned by a previous search."
                    },
                    "offset": {
                        "type": "integer", "minimum": 0,
                        "description": "Character offset within entry (default 0); each page is up to 900 characters and ends at a nearby sentence or word boundary when possible. The response gives the exact next offset."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Recent entries or search matches to return, from 1 to 10 (default 3)."
                    }
                }
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let path = SESSION_PATH
            .try_with(Clone::clone)
            .map_err(|_| ToolError::Execution("no session bound to this tool call".into()))?;
        let _ = ctx;
        tokio::task::spawn_blocking(move || search(&path, &args))
            .await
            .map_err(|e| ToolError::Execution(format!("history search failed: {e}")))?
    }
}

fn search(path: &Path, args: &Value) -> Result<ToolOutput, ToolError> {
    let query = args["query"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let terms: Vec<&str> = query.split_whitespace().take(64).collect();
    let entry = args["entry"].as_u64().filter(|entry| *entry > 0);
    let has_query = args.get("query").is_some();
    let has_entry = args.get("entry").is_some();
    let recent = !has_query && !has_entry;
    if !recent && terms.is_empty() && entry.is_none() {
        return Err(ToolError::InvalidArgs(
            "query must contain at least one word, or entry must be a positive number; omit query to get recent entries".into(),
        ));
    }
    let limit = args["limit"]
        .as_u64()
        .unwrap_or(DEFAULT_RESULTS as u64)
        .clamp(1, MAX_RESULTS as u64) as usize;
    let file = std::fs::File::open(path)?;
    if file.metadata()?.len() > MAX_SESSION_BYTES {
        return Err(ToolError::Execution(
            "session history exceeds the 64 MiB search limit".into(),
        ));
    }
    let mut reader = BufReader::new(file.take(MAX_SESSION_BYTES));
    let mut line = Vec::new();
    let mut line_number = 0usize;
    let mut matches = Vec::new();
    let mut recent_entries = VecDeque::with_capacity(limit);
    let mut selected = None;
    while reader.read_until(b'\n', &mut line)? > 0 {
        line_number += 1;
        if entry.is_some_and(|entry| entry != line_number as u64) {
            line.clear();
            continue;
        }
        if let Ok(value) = serde_json::from_slice::<Value>(&line) {
            let text = searchable_text(&value);
            if recent {
                let excerpt = excerpt_from_start(&text, MAX_EXCERPT_CHARS);
                recent_entries.push_back((line_number, entry_label(&value), excerpt));
                if recent_entries.len() > limit {
                    recent_entries.pop_front();
                }
                line.clear();
                continue;
            }
            if entry.is_some() {
                let offset = args["offset"]
                    .as_u64()
                    .unwrap_or(0)
                    .min(text.chars().count() as u64) as usize;
                let total = text.chars().count();
                let next = page_end(&text, offset, MAX_SNIPPET_CHARS);
                let page = char_range(&text, offset, next);
                selected = Some(format!(
                    "#{line_number} [{}] (characters {offset}–{next} of {total}; next offset {next}{})\n{page}",
                    entry_label(&value),
                    if offset == 0 {
                        ""
                    } else {
                        "; continuation of the same entry"
                    },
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
        if recent {
            if recent_entries.is_empty() {
                return "The session has no entries yet.".into();
            }
            let mut output = format!("Most recent session entries ({}):\n", recent_entries.len());
            for (number, label, excerpt) in recent_entries.into_iter().rev() {
                output.push_str(&format!(
                    "\n#{number} [{label}] {}\n{}",
                    excerpt_label(&excerpt),
                    excerpt.text.replace('\n', " ↵ ").replace('\t', "    ")
                ));
            }
            output.push_str("\n\nExcerpts are compact previews, not complete entries. Read an entry with {\"entry\":N,\"offset\":0}; continue at the exact next offset shown.");
            return output;
        }
        if entry.is_some() { return format!("Session entry {} was not found.", entry.unwrap()); }
        if matches.is_empty() { return format!("No session entries matched {query:?}."); }
        let mut output = format!("Session history matches for {query:?} (highest ranked, then newest). References are JSONL entry numbers; use session_recall(entry: N, offset: 0) for details.\n");
        for (_, number, label, excerpt) in matches {
            output.push_str(&format!(
                "\n#{number} [{label}] {}\n{}",
                excerpt_label(&excerpt),
                excerpt.text.replace('\n', " ↵ ").replace('\t', "    ")
            ));
        }
        output.push_str("\n\nSearch results are excerpts. Read the referenced entry with {\"entry\":N,\"offset\":0}; continue at the exact next offset shown.");
        output
    });
    output.push_str(&format!("\nHistory: {}", path.display()));
    Ok(ToolOutput {
        content: output,
        is_error: false,
        metadata: None,
        images: Vec::new(),
    })
}

#[derive(Debug, Clone)]
struct Excerpt {
    text: String,
    start: usize,
    end: usize,
    total: usize,
}

fn excerpt_label(excerpt: &Excerpt) -> String {
    format!(
        "(excerpt, source characters {}–{} of {}; read from offset {}, next offset {})",
        excerpt.start, excerpt.end, excerpt.total, excerpt.start, excerpt.end
    )
}

fn excerpt_from_start(text: &str, limit: usize) -> Excerpt {
    let total = text.chars().count();
    let end = page_end(text, 0, limit);
    Excerpt {
        text: format!(
            "{}{}",
            char_range(text, 0, end),
            if end < total { "…" } else { "" }
        ),
        start: 0,
        end,
        total,
    }
}

fn excerpt(text: &str, terms: &[&str]) -> Excerpt {
    // Locate on the original characters: Unicode lowercasing can expand a
    // character, so offsets into a lowercased string are not safe to reuse.
    let lowered = text.to_lowercase();
    let found = terms
        .iter()
        .filter_map(|term| lowered.find(term))
        .min()
        .unwrap_or(0);
    let found_byte = original_byte_for_lower_offset(text, found);
    let total = text.chars().count();
    let (sentence_start, sentence_end) = sentence_range(text, found_byte);
    let sentence_chars = text[sentence_start..sentence_end].chars().count();
    let (start, end) = if sentence_chars <= MAX_EXCERPT_CHARS {
        (
            text[..sentence_start].chars().count(),
            text[..sentence_end].chars().count(),
        )
    } else {
        let found_char = text[..found_byte].chars().count();
        let target = found_char.saturating_sub(MAX_EXCERPT_CHARS / 3);
        let start = word_start(text, target, found_char);
        (start, page_end(text, start, MAX_EXCERPT_CHARS))
    };
    Excerpt {
        text: format!(
            "{}{}{}",
            if start > 0 { "…" } else { "" },
            char_range(text, start, end),
            if end < total { "…" } else { "" }
        ),
        start,
        end,
        total,
    }
}

fn original_byte_for_lower_offset(text: &str, lower_offset: usize) -> usize {
    let mut lower_bytes = 0usize;
    for (byte, c) in text.char_indices() {
        if lower_bytes >= lower_offset {
            return byte;
        }
        lower_bytes += c.to_lowercase().map(char::len_utf8).sum::<usize>();
    }
    text.len()
}

fn sentence_range(text: &str, target_byte: usize) -> (usize, usize) {
    let target_byte = target_byte.min(text.len());
    let mut start = 0usize;
    for (byte, c) in text
        .char_indices()
        .take_while(|(byte, _)| *byte < target_byte)
    {
        if is_boundary(c) {
            start = byte + c.len_utf8();
        }
    }
    while start < target_byte {
        let c = text[start..].chars().next().expect("start is in bounds");
        if !c.is_whitespace() {
            break;
        }
        start += c.len_utf8();
    }
    let end = text[target_byte..]
        .char_indices()
        .find_map(|(relative, c)| is_boundary(c).then_some(target_byte + relative + c.len_utf8()))
        .unwrap_or(text.len());
    (start.min(target_byte), end.max(target_byte).min(text.len()))
}

fn is_boundary(c: char) -> bool {
    matches!(c, '\n' | '.' | '!' | '?' | '。' | '！' | '？')
}

fn word_start(text: &str, target: usize, before: usize) -> usize {
    let before = before.min(text.chars().count());
    for (relative, c) in text.chars().skip(target).take(before - target).enumerate() {
        if c.is_whitespace() {
            return target + relative + 1;
        }
    }
    target
}

fn page_end(text: &str, start: usize, limit: usize) -> usize {
    let total = text.chars().count();
    let hard_end = start.saturating_add(limit).min(total);
    if hard_end == total || limit == 0 {
        return hard_end;
    }
    let lower_bound = start.saturating_add(limit.saturating_mul(2) / 3);
    let mut sentence_end = None;
    let mut word_end = None;
    for (relative, c) in text.chars().skip(start).take(hard_end - start).enumerate() {
        let end = start + relative + 1;
        if end < lower_bound {
            continue;
        }
        if is_boundary(c) {
            sentence_end = Some(end);
        }
        if c.is_whitespace() {
            word_end = Some(end);
        }
    }
    sentence_end.or(word_end).unwrap_or(hard_end)
}

fn char_range(text: &str, start: usize, end: usize) -> &str {
    let start_byte = text
        .char_indices()
        .nth(start)
        .map_or(text.len(), |(byte, _)| byte);
    let end_byte = text
        .char_indices()
        .nth(end)
        .map_or(text.len(), |(byte, _)| byte);
    &text[start_byte.min(end_byte)..end_byte.max(start_byte)]
}

fn entry_label(value: &Value) -> String {
    let kind = value["type"].as_str().unwrap_or("entry");
    let role = value["role"].as_str();
    match (kind, role) {
        ("message", Some(role)) => format!("message:{role}"),
        ("tool_call", _) => format!(
            "tool_call:{}",
            value["tool_name"].as_str().unwrap_or("tool")
        ),
        ("tool_result", _) => "tool_result".into(),
        _ => kind.into(),
    }
}

fn searchable_text(value: &Value) -> String {
    let mut out = String::new();
    for key in [
        "role",
        "tool_name",
        "tool_call_id",
        "content",
        "summary",
        "name",
    ] {
        if let Some(value) = value.get(key) {
            collect_text(value, &mut out);
            out.push(' ');
        }
    }
    if let Some(arguments) = value.get("arguments") {
        out.push_str(&arguments.to_string());
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_excerpt_keeps_the_whole_matching_sentence_when_it_fits() {
        let text = "Earlier setup. The drawing meaning must stay intact, including its purpose! Final cleanup.";
        let excerpt = excerpt(text, &["drawing"]);
        assert!(
            excerpt
                .text
                .contains("The drawing meaning must stay intact, including its purpose!")
        );
        assert!(excerpt.text.starts_with('…'));
        assert!(excerpt.text.ends_with('…'));
        assert_eq!(
            char_range(text, excerpt.start, excerpt.end),
            "The drawing meaning must stay intact, including its purpose!"
        );
    }

    #[test]
    fn long_sentence_excerpt_marks_omissions_and_keeps_the_match() {
        let text = format!(
            "{}important meaning{}",
            "context ".repeat(100),
            " further context".repeat(100)
        );
        let excerpt = excerpt(&text, &["important meaning"]);
        assert!(excerpt.text.starts_with('…'));
        assert!(excerpt.text.ends_with('…'));
        assert!(excerpt.text.contains("important meaning"));
        assert!(excerpt.end - excerpt.start <= MAX_EXCERPT_CHARS);
        assert!(excerpt.start > 0);
        assert!(excerpt.end < excerpt.total);
    }

    #[test]
    fn detail_pages_end_on_sentence_or_word_boundaries_with_exact_offsets() {
        let text = format!(
            "{} sentence ends here. {}",
            "prefix ".repeat(100),
            "tail".repeat(100)
        );
        let end = page_end(&text, 0, MAX_SNIPPET_CHARS);
        assert!(char_range(&text, 0, end).ends_with("sentence ends here."));
        assert!(end < text.chars().count());
        let next = page_end(&text, end, MAX_SNIPPET_CHARS);
        assert!(next > end);
        assert!(char_range(&text, end, next).starts_with(' '));
    }

    #[tokio::test]
    async fn searches_the_bound_session_and_returns_entry_refs() {
        let _home = crate::TempNanopiHome::new();
        let cwd = tempfile::tempdir().unwrap();
        let (path, _) =
            crate::session::new_session(cwd.path(), "model", "https://example.test").unwrap();
        crate::session::append_entry(
            &path,
            &crate::session::SessionEntry::Message {
                id: "m1".into(),
                timestamp: "now".into(),
                role: "user".into(),
                content: "Please preserve the satellite launch checklist".into(),
            },
        )
        .unwrap();
        crate::session::append_entry(
            &path,
            &crate::session::SessionEntry::ToolCall {
                id: "t1".into(),
                timestamp: "now".into(),
                tool_name: "bash".into(),
                arguments: json!({"command":"cargo test launch_checklist"}),
            },
        )
        .unwrap();

        let out = SESSION_PATH
            .scope(
                path.clone(),
                SessionRecallTool.execute(
                    json!({"query":"satellite checklist", "limit":5}),
                    &ToolContext {
                        cwd: cwd.path().to_path_buf(),
                    },
                ),
            )
            .await
            .unwrap();
        assert!(out.content.contains("#2 [message:user]"), "{}", out.content);
        assert!(
            out.content.contains("satellite launch checklist"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("#3 [tool_call:bash]"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("cargo test launch_checklist"),
            "{}",
            out.content
        );

        let recent = SESSION_PATH
            .scope(
                path.clone(),
                SessionRecallTool.execute(
                    json!({}),
                    &ToolContext {
                        cwd: cwd.path().to_path_buf(),
                    },
                ),
            )
            .await
            .unwrap();
        assert!(recent.content.contains("Most recent session entries"));
        assert!(recent.content.contains("Most recent session entries (3)"));
        assert!(recent.content.contains("#3 [tool_call:bash]"));
        assert!(recent.content.contains("#2 [message:user]"));
        assert!(
            recent.content.find("#3 [tool_call:bash]").unwrap()
                < recent.content.find("#2 [message:user]").unwrap()
        );

        let limited = SESSION_PATH
            .scope(
                path.clone(),
                SessionRecallTool.execute(
                    json!({"limit":1}),
                    &ToolContext {
                        cwd: cwd.path().to_path_buf(),
                    },
                ),
            )
            .await
            .unwrap();
        assert!(limited.content.contains("#3 [tool_call:bash]"));
        assert!(!limited.content.contains("#2 [message:user]"));

        let detail = SESSION_PATH
            .scope(
                path,
                SessionRecallTool.execute(
                    json!({"entry":2,"offset":0}),
                    &ToolContext {
                        cwd: cwd.path().to_path_buf(),
                    },
                ),
            )
            .await
            .unwrap();
        assert!(
            detail.content.contains("#2 [message:user]"),
            "{}",
            detail.content
        );
        assert!(
            detail
                .content
                .contains("Please preserve the satellite launch checklist"),
            "{}",
            detail.content
        );
        assert!(detail.content.contains("next offset"), "{}", detail.content);
    }

    #[tokio::test]
    async fn rejects_empty_search_and_missing_active_session() {
        let error = SESSION_PATH
            .scope(
                std::env::temp_dir(),
                SessionRecallTool.execute(
                    json!({"query":"  "}),
                    &ToolContext {
                        cwd: std::env::temp_dir(),
                    },
                ),
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("query must contain at least one word")
        );
        let _home = crate::TempNanopiHome::new();
        assert!(
            SessionRecallTool
                .execute(
                    json!({"query":"anything"}),
                    &ToolContext {
                        cwd: std::env::temp_dir()
                    },
                )
                .await
                .is_err()
        );
    }

    #[test]
    fn spec_explains_the_two_valid_call_shapes() {
        let spec = SessionRecallTool.spec();
        assert!(spec.description.contains("With empty arguments {}"));
        assert!(
            spec.description
                .contains("3 most recent entries by default")
        );
        assert_eq!(spec.parameters["properties"]["query"]["minLength"], 1);
        assert_eq!(spec.parameters["properties"]["entry"]["minimum"], 1);
        assert!(
            spec.parameters["properties"]["limit"]["description"]
                .as_str()
                .unwrap()
                .contains("default 3")
        );
        assert!(spec.parameters.get("anyOf").is_none());
    }
}
