//! `/agents` picker rows, list, and the agent panel's activity and timeline text.
//!
//! Where [`super::agents_strip`] shows the *live* agents at a glance and
//! forgets a finished one on the next tick, this module covers every agent of
//! the run, finished ones included (the registry keeps them for the run):
//! the interactive `/agents` picker, panel, and `/agents list`.
//!
//! Split in layers so the interesting part is testable without a terminal,
//! a registry or a disk:
//!
//! * **loaders** ([`collect_rows`], [`CommandLabels::load`]) — the only
//!   functions that touch the filesystem. Every read is bounded, and a
//!   missing, partial, or non-UTF-8 file degrades to "that field is absent"
//!   rather than an error.
//! * **renderers** ([`picker_items`], [`list_lines`], [`panel_lines`],
//!   [`timeline_lines`]) — pure functions over plain inputs. Every string
//!   that came from a model or from a file an agent can write is stripped of
//!   control characters (T-05-01) and clipped by display width (CJK-safe).

use std::path::Path;
use std::time::Instant;

use serde_json::Value;

use super::agents_strip::{
    display_width, format_elapsed, glyph_for, sanitize, truncate_to_width,
};
use crate::agent::brief::{front_matter_get, AMENDMENTS_MARKER};
use crate::agent_registry::{AgentEntry, AgentState};

/// One transcript entry's text, in characters, before layout clips it.
const ENTRY_CHARS: usize = 240;

/// Bytes of `brief.md` the panel's brief tab reads
/// (bounded: a runaway brief is cut, never loaded whole).
pub(crate) const BRIEF_CAP: u64 = 256 * 1024;
/// How much of `brief.md` is read to name a picker row (front matter plus
/// the start of the task).
const ROW_BRIEF_CAP: u64 = 16 * 1024;

// ─────────────────────────────────────────────────────────────────────
// Small text helpers
// ─────────────────────────────────────────────────────────────────────

/// `a` followed by digits: the shape of a registry agent id.
pub fn is_agent_id(q: &str) -> bool {
    q.strip_prefix('a')
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// Numeric suffix of an agent id, for ordering (`a10` after `a9`).
fn id_number(id: &str) -> u64 {
    id.strip_prefix('a').and_then(|d| d.parse().ok()).unwrap_or(u64::MAX)
}

/// Whitespace-collapsed, control-stripped single line.
fn one_line(s: &str) -> String {
    sanitize(&s.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// `s` clipped to `width` display columns, ending in `…` when it was cut.
fn clip(s: &str, width: usize) -> String {
    if display_width(s) <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = truncate_to_width(s, width - 1);
    out.push('…');
    out
}

/// `s` cut to `max` characters with a trailing `…`.
fn cap_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// Break `text` into lines of at most `width` display columns: at spaces
/// when there is one to break at, mid-word when there is not.
fn wrap(text: &str, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthChar;
    let width = width.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for word in text.split(' ').filter(|w| !w.is_empty()) {
        let w = display_width(word);
        let sep = usize::from(!cur.is_empty());
        if cur_w + sep + w <= width {
            if sep == 1 {
                cur.push(' ');
            }
            cur.push_str(word);
            cur_w += sep + w;
            continue;
        }
        if !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        // A word longer than a line is broken mid-word.
        for ch in word.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if cur_w + cw > width && !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
                cur_w = 0;
            }
            cur.push(ch);
            cur_w += cw;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// A placeholder the writer of a brief/report used for "no value".
fn known(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !matches!(s.as_str(), "(none)" | "(unknown)" | "(inherit)" | "(default)"))
}

/// First non-blank line of `s`, trimmed, at most `max` characters.
fn first_line(s: &str, max: usize) -> String {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(max).collect())
        .unwrap_or_default()
}

// ─────────────────────────────────────────────────────────────────────
// Bounded file reads
// ─────────────────────────────────────────────────────────────────────

/// Up to `cap` bytes from the start of `path`, lossily decoded, and whether
/// the file was longer. `None` if it cannot be opened or read at all.
/// The first `cap` bytes of `path` as lossy UTF-8, plus whether the file
/// was longer than that window. `None` when it cannot be opened/read.
pub(crate) fn read_head(path: &Path, cap: u64) -> Option<(String, bool)> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    // One byte past the cap tells "exactly cap" from "longer".
    file.take(cap + 1).read_to_end(&mut bytes).ok()?;
    let truncated = bytes.len() as u64 > cap;
    bytes.truncate(cap as usize);
    Some((String::from_utf8_lossy(&bytes).into_owned(), truncated))
}

// ─────────────────────────────────────────────────────────────────────
// Rows (picker, list, resolution)
// ─────────────────────────────────────────────────────────────────────

/// One agent of this run, as the picker and `/agents list` show it. All text
/// is already control-stripped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRow {
    pub id: String,
    pub state: AgentState,
    /// Seconds running so far, or the total once finished.
    pub elapsed_secs: u64,
    /// Seconds since it finished; `None` while queued or running.
    pub finished_ago_secs: Option<u64>,
    /// The brief's `role:` (an agent name, or the start of an inline role).
    pub role: Option<String>,
    /// The brief's `label:` (the dispatcher's short description).
    pub label: Option<String>,
    /// The brief's `name:` (`agent::names`): who the user knows it as.
    pub codename: Option<String>,
    /// First line of the task.
    pub task_line: Option<String>,
    pub model: Option<String>,
}

impl AgentRow {
    /// What to call the agent: its label, else its role, else the start of
    /// its task, else `#id`.
    pub fn name(&self) -> String {
        self.label
            .clone()
            .or_else(|| self.role.clone())
            .or_else(|| self.task_line.clone())
            .unwrap_or_else(|| format!("#{}", self.id))
    }

    pub fn is_live(&self) -> bool {
        !self.state.is_terminal()
    }
}

/// The task text of a brief: what follows `## Task`, up to the `## Role`
/// section (or the amendments marker, or the end). A brief without that
/// heading (hand-written, or from an older version) is its body.
/// Front matter (routing fields, accounts, model) is never part of it.
pub(crate) fn task_text(brief: &str) -> Option<String> {
    let after_fm = body_after_front_matter(brief);
    let task = match after_fm.find("## Task\n") {
        Some(i) => {
            let rest = &after_fm[i + "## Task\n".len()..];
            let end = rest
                .find("\n\n## Role\n")
                .into_iter()
                .chain(rest.find(AMENDMENTS_MARKER))
                .min()
                .unwrap_or(rest.len());
            &rest[..end]
        }
        None => after_fm,
    };
    let task = task.trim();
    (!task.is_empty()).then(|| task.to_string())
}

fn body_after_front_matter(content: &str) -> &str {
    let mut offset = 0;
    let mut lines = content.split_inclusive('\n');
    match lines.next() {
        Some(first) if first.trim_end() == "---" => offset += first.len(),
        _ => return content,
    }
    for line in lines {
        offset += line.len();
        if line.trim_end() == "---" {
            return &content[offset..];
        }
    }
    // Never closed: no usable body.
    ""
}

/// Build a row from what the registry knows and the head of the brief.
pub fn build_row(
    id: &str,
    state: AgentState,
    elapsed_secs: u64,
    finished_ago_secs: Option<u64>,
    brief: &str,
) -> AgentRow {
    let text = |v: Option<String>| known(v).map(|s| one_line(&s)).filter(|s| !s.is_empty());
    AgentRow {
        id: id.to_string(),
        state,
        elapsed_secs,
        finished_ago_secs,
        role: text(front_matter_get(brief, "role")),
        model: text(front_matter_get(brief, "model")).map(|s| s.rsplit('/').next().unwrap_or(&s).to_owned()),
        label: text(front_matter_get(brief, "label")),
        codename: text(front_matter_get(brief, "name")),
        task_line: task_text(brief)
            .map(|t| one_line(&first_line(&t, 120)))
            .filter(|s| !s.is_empty()),
    }
}

/// Every entry of `snapshot` as a row, in the order the picker shows them
/// ([`order_rows`]). Reads the head of each agent's `brief.md`.
pub fn collect_rows(snapshot: &[AgentEntry], now: Instant) -> Vec<AgentRow> {
    let mut rows: Vec<AgentRow> = snapshot
        .iter()
        .map(|e| {
            let end = e.finished.unwrap_or(now);
            let brief = read_head(&e.dir.join("brief.md"), ROW_BRIEF_CAP)
                .map(|(t, _)| t)
                .unwrap_or_default();
            let mut row = build_row(
                &e.id,
                e.state,
                end.saturating_duration_since(e.started).as_secs(),
                e.finished.map(|f| now.saturating_duration_since(f).as_secs()),
                &brief,
            );
            if let Some(model) = e.route.short_model() { row.model = Some(one_line(model)); }
            row
        })
        .collect();
    order_rows(&mut rows);
    rows
}

/// Running and queued agents first (oldest first, so ids ascend), then the
/// finished ones, most recently finished first.
pub fn order_rows(rows: &mut [AgentRow]) {
    rows.sort_by(|a, b| match (a.is_live(), b.is_live()) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (true, true) => id_number(&a.id).cmp(&id_number(&b.id)),
        (false, false) => a
            .finished_ago_secs
            .cmp(&b.finished_ago_secs)
            .then_with(|| id_number(&b.id).cmp(&id_number(&a.id))),
    });
}

/// Does `query` (already lowercased) start the agent's label, role, or task?
fn row_name_matches(row: &AgentRow, q: &str) -> bool {
    [&row.codename, &row.label, &row.role, &row.task_line]
        .into_iter()
        .flatten()
        .any(|n| n.trim().to_lowercase().starts_with(q))
}

/// Resolve a query to one agent id (pure). Unlike
/// `/agents stop` this ranges over every agent of the run, finished ones
/// included: showing is harmless, so an id only has to exist. A name must
/// pick exactly one; an ambiguous prefix shows nothing and lists the ids.
pub fn resolve_agent(query: &str, rows: &[AgentRow]) -> Result<String, String> {
    let q = query.trim().to_lowercase();
    if rows.is_empty() {
        return Err("no agents in this session".to_string());
    }
    if is_agent_id(&q) {
        return if rows.iter().any(|r| r.id == q) {
            Ok(q)
        } else {
            Err(format!("no agent {q} in this session (/agents lists them)"))
        };
    }
    let hits: Vec<&AgentRow> = rows.iter().filter(|r| row_name_matches(r, &q)).collect();
    match hits.as_slice() {
        [one] => Ok(one.id.clone()),
        [] => Err(format!("no agent matches {query:?} (/agents lists them)")),
        many => Err(format!(
            "{query:?} matches {} agents ({}): give an id",
            many.len(),
            many.iter().map(|r| r.id.as_str()).collect::<Vec<_>>().join(", "),
        )),
    }
}

/// `done 1m05s` / `running 12s`: the state word and the clock that goes
/// with it.
fn state_clock(row: &AgentRow) -> String {
    format!("{} {}", row.state.as_str(), format_elapsed(row.elapsed_secs))
}

/// Widest name the picker shows before clipping it.
const PICKER_NAME_COLS: usize = 36;

/// `(label, description, id)` per picker row, in display order: glyph, id
/// and name on the left, state and clock on the right.
pub fn picker_items(rows: &[AgentRow]) -> Vec<(String, String, String)> {
    rows.iter()
        .map(|r| {
            let name = clip(&r.name(), PICKER_NAME_COLS);
            let who = r.codename.as_deref().map(|c| format!("{c} · ")).unwrap_or_default();
            (
                format!("{} {:<3} {who}{name}", glyph_for(r.state), r.id),
                row_summary(r),
                r.id.clone(),
            )
        })
        .collect()
}

fn row_summary(row: &AgentRow) -> String {
    let state = state_clock(row);
    match row.model.as_deref() {
        Some(model) => format!("{} · {state}", clip(&one_line(model), 20)),
        None => state,
    }
}

/// Compact `/agents list` digest. Each registry row appears in exactly one
/// section; the transcript is available in the agent panel.
pub fn list_lines(rows: &[AgentRow], width: usize) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::style::{Color, Modifier, Style};
    use ratatui::text::{Line, Span};

    let gray = Style::default().fg(Color::Gray);
    if rows.is_empty() {
        return vec![Line::from(Span::styled("no agents in this run", gray))];
    }
    let mut out = Vec::new();
    for (live, title, color) in [(true, "── active ──", Color::Cyan), (false, "── finished ──", Color::Green)] {
        let mut group = rows.iter().filter(|r| r.is_live() == live).peekable();
        if group.peek().is_none() {
            continue;
        }
        if !out.is_empty() {
            out.push(Line::default());
        }
        out.push(Line::from(Span::styled(title, Style::default().fg(color).add_modifier(Modifier::BOLD))));
        for r in group {
            let id = one_line(&r.id);
            let who = r.codename.as_deref().map(one_line).filter(|name| !name.is_empty());
            let status = row_summary(r);
            let core = format!("{} {id} · {status}", glyph_for(r.state));
            let name_room = width.saturating_sub(display_width(&core) + 1);
            let identity = match who.as_deref() {
                Some(name) if name_room > 0 => format!("{} {id} {} · {}", glyph_for(r.state), clip(name, name_room), status),
                _ => core,
            };
            let task_room = width.saturating_sub(display_width(&identity) + 3).min(44);
            let mut line = Line::from(Span::styled(identity, Style::default().add_modifier(Modifier::BOLD)));
            if let Some(task) = r.label.as_deref().or(r.task_line.as_deref()).filter(|_| task_room > 0) {
                line.spans.push(Span::raw(format!(" · {}", clip(&one_line(task), task_room))));
            }
            out.push(line);
            if let Some(bio) = who.as_deref().and_then(crate::agent::names::biography) {
                let indent = if width >= 8 { "    " } else { "" };
                for line in wrap(bio, width.saturating_sub(indent.len())) {
                    out.push(Line::from(Span::styled(format!("{indent}{line}"), gray)));
                }
            }
        }
    }
    out.push(Line::default());
    out.push(Line::from(Span::styled("/agents <id> to open the agent panel", gray)));
    out
}

// ─────────────────────────────────────────────────────────────────────
// Transcript helpers
// ─────────────────────────────────────────────────────────────────────

/// One transcript argument object as `name(summary)`'s summary: the first of
/// the usual path/command/pattern/query fields, else the arguments as compact
/// JSON.
fn summarize_args(args: Option<&Value>) -> String {
    let Some(a) = args else { return String::new() };
    for key in ["path", "command", "pattern", "query", "file_path", "url"] {
        if let Some(s) = a.get(key).and_then(Value::as_str) {
            return one_line_raw(s);
        }
    }
    match a {
        Value::Null => String::new(),
        Value::Object(m) if m.is_empty() => String::new(),
        other => cap_chars(&other.to_string(), ENTRY_CHARS),
    }
}

/// Collapse to one line and bound the size, without the control-character
/// pass (that is [`panel_lines`]'s job).
fn one_line_raw(s: &str) -> String {
    cap_chars(&s.split_whitespace().collect::<Vec<_>>().join(" "), ENTRY_CHARS)
}

/// Is this message the agent's own `brief.md` (front matter and all)?
fn is_brief(content: &str) -> bool {
    let c = content.trim_start();
    c.starts_with("---") && c.lines().skip(1).take(12).any(|l| l.starts_with("id: "))
}

/// A brief's body: the text after its front matter (routing fields, account
/// and model stay off screen), leading blank lines dropped.
fn brief_body(content: &str) -> &str {
    let c = content.trim_start();
    let mut offset = 0;
    for (i, l) in c.split_inclusive('\n').enumerate() {
        offset += l.len();
        if i > 0 && l.trim_end() == "---" {
            return c[offset..].trim_start_matches(['\n', '\r']);
        }
    }
    c
}

// ─────────────────────────────────────────────────────────────────────
// Panel lines
// ─────────────────────────────────────────────────────────────────────

/// What a panel line is, so the caller can colour it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// The agent's glyph, id and name; coloured by state.
    Header,
    /// A section heading.
    Section,
    Body,
    Dim,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardLine {
    pub kind: LineKind,
    pub text: String,
}

fn line(kind: LineKind, text: impl Into<String>) -> CardLine {
    CardLine { kind, text: text.into() }
}

/// One message is capped so a runaway reply cannot fill the panel.
const PANEL_MESSAGE_LINES: usize = 400;
/// Head of the brief shown in the dialog (the whole text is on the brief tab).
const PANEL_BRIEF_LINES: usize = 12;
/// Other prompts (steers, harness notes) are shown whole up to this many lines.
const PANEL_PROMPT_LINES: usize = 40;
/// Tail of a failed tool result shown under its card.
const PANEL_ERROR_LINES: usize = 3;

/// `a → b` as `32ms` / `1.2s` / `2m05s`, or `None` when either stamp does
/// not parse or time runs backwards.
fn took(a: &str, b: &str) -> Option<String> {
    let a = chrono::DateTime::parse_from_rfc3339(a).ok()?;
    let b = chrono::DateTime::parse_from_rfc3339(b).ok()?;
    let ms = (b - a).num_milliseconds();
    if ms < 0 {
        return None;
    }
    Some(match ms {
        0..=999 => format!("{ms}ms"),
        1000..=59_999 => format!("{:.1}s", ms as f64 / 1000.0),
        _ => format!("{}m{:02}s", ms / 60_000, (ms % 60_000) / 1000),
    })
}

/// Push `text` as at most `max` indented Dim lines, then how many were left out.
fn push_prompt_body(out: &mut Vec<CardLine>, text: &str, max: usize, more_note: &str) {
    let all: Vec<&str> = text.lines().collect();
    for l in all.iter().take(max) {
        out.push(line(LineKind::Dim, format!("  {}", sanitize(&cap_chars(l.trim_end(), ENTRY_CHARS)))));
    }
    if all.len() > max {
        out.push(line(LineKind::Dim, format!("  … {} more lines{more_note}", all.len() - max)));
    }
}

/// The live agent panel's dialog: the transcript tail as one conversation —
/// every prompt sent to the model (the brief's head, other user turns
/// whole), full replies, and each tool call as a two-line card (`⚙
/// name(args)` / how long it took, `running…`, or the failure's tail).
/// Read-only and pure; every string is sanitized.
pub fn panel_lines(lines: &[String], window_cut: bool) -> Vec<CardLine> {
    let mut out = Vec::new();
    if window_cut {
        out.push(line(LineKind::Dim, "… earlier activity not shown"));
    }
    let entries: Vec<Value> = lines.iter().filter_map(|raw| serde_json::from_str::<Value>(raw).ok()).collect();
    let str_in = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    // tool_call_id → index of its result; and which call ids are present.
    let mut results: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut call_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (i, v) in entries.iter().enumerate() {
        match str_in(v, "type").as_str() {
            "tool_result" => {
                let id = str_in(v, "tool_call_id");
                if !id.is_empty() {
                    results.entry(id).or_insert(i);
                }
            }
            "tool_call" => {
                call_ids.insert(str_in(v, "id"));
            }
            _ => {}
        }
    }
    for v in &entries {
        let str_of = |key: &str| str_in(v, key);
        match str_of("type").as_str() {
            "message" => {
                let content = str_of("content");
                match str_of("role").as_str() {
                    "user" => {
                        if is_brief(&content) {
                            let body = brief_body(&content);
                            let n = body.lines().count();
                            out.push(line(LineKind::Section, format!("▸ prompt · brief · {n} lines")));
                            push_prompt_body(&mut out, body, PANEL_BRIEF_LINES, " (full text: brief tab)");
                        } else {
                            let n = content.lines().count();
                            out.push(line(LineKind::Section, format!("▸ prompt · {n} lines")));
                            push_prompt_body(&mut out, &content, PANEL_PROMPT_LINES, "");
                        }
                    }
                    "assistant" => {
                        if content.trim().is_empty() {
                            continue;
                        }
                        out.push(line(LineKind::Section, "◂ response"));
                        for l in content.lines().take(PANEL_MESSAGE_LINES) {
                            out.push(line(LineKind::Body, sanitize(l.trim_end())));
                        }
                    }
                    _ => {}
                }
            }
            "tool_call" => {
                let name = sanitize(&cap_chars(&str_of("tool_name"), 60));
                let args = sanitize(&summarize_args(v.get("arguments")));
                out.push(line(LineKind::Header, format!("⚙ {name}({args})")));
                let Some(r) = results.get(&str_of("id")).map(|&i| &entries[i]) else {
                    out.push(line(LineKind::Dim, "  running…"));
                    continue;
                };
                let failed = r.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                let took = took(&str_of("timestamp"), &str_in(r, "timestamp"));
                if !failed {
                    out.push(line(LineKind::Dim, took.map_or_else(|| "  done".to_string(), |t| format!("  Took {t}"))));
                    continue;
                }
                out.push(line(LineKind::Error, took.map_or_else(|| "  ✗ failed".to_string(), |t| format!("  ✗ Took {t}"))));
                let content = str_in(r, "content");
                let tail: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
                for l in &tail[tail.len().saturating_sub(PANEL_ERROR_LINES)..] {
                    out.push(line(LineKind::Error, format!("    {}", sanitize(&cap_chars(l.trim_end(), ENTRY_CHARS)))));
                }
            }
            "tool_result" if !call_ids.contains(&str_of("tool_call_id")) => {
                // Its call fell out of the window: one line of summary.
                let content = str_of("content");
                if v.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
                    out.push(line(LineKind::Error, format!("✗ {}", sanitize(&first_line(&content, ENTRY_CHARS)))));
                } else {
                    out.push(line(LineKind::Dim, format!("  ↳ {}", sanitize(&first_line(&content, ENTRY_CHARS)))));
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {

    fn texts(lines: &[String]) -> Vec<(LineKind, String)> {
        panel_lines(lines, false).into_iter().map(|l| (l.kind, l.text)).collect()
    }

    fn msg_line(role: &str, content: &str) -> String {
        serde_json::json!({"type":"message","id":"m","timestamp":"t","role":role,"content":content}).to_string()
    }

    fn call_line(id: &str, ts: &str) -> String {
        serde_json::json!({"type":"tool_call","id":id,"timestamp":ts,"tool_name":"bash","arguments":{"command":"cargo test"}}).to_string()
    }

    fn result_line(id: &str, ts: &str, content: &str, is_error: bool) -> String {
        serde_json::json!({"type":"tool_result","tool_call_id":id,"timestamp":ts,"content":content,"is_error":is_error}).to_string()
    }

    #[test]
    fn live_panel_shows_full_replies_tool_calls_and_result_heads() {
        let lines: Vec<String> = vec![
            r#"{"type":"session","id":"x"}"#.to_string(),
            msg_line("user", "---\nid: a1\n---\nrun the tests"),
            call_line("c1", "t"),
            result_line("c1", "t", "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7", false),
            result_line("c2", "t", "boom", true),
            msg_line("assistant", "First paragraph.\nSecond \u{1b}[31mline."),
            "not json".to_string(),
        ];
        let got = texts(&lines);
        let text: Vec<&str> = got.iter().map(|(_, t)| t.as_str()).collect();
        assert!(text.contains(&"▸ prompt · brief · 1 lines"), "{text:?}");
        assert!(!text.iter().any(|t| t.contains("id: a1")), "front matter stays off screen: {text:?}");
        assert!(text.contains(&"  run the tests"), "{text:?}");
        assert!(text.contains(&"⚙ bash(cargo test)"), "{text:?}");
        // Unparseable stamps: the card says done, and the output is not shown.
        assert!(text.contains(&"  done"), "{text:?}");
        assert!(!text.iter().any(|t| t.contains("line 1")), "success output is not shown: {text:?}");
        // A result whose call fell out of the window still says it failed.
        assert!(got.iter().any(|(k, t)| *k == LineKind::Error && t == "✗ boom"), "{got:?}");
        // A full reply, every line, under its heading, control characters removed.
        let at = text.iter().position(|t| *t == "◂ response").expect("response heading");
        assert_eq!(&text[at + 1..at + 3], &["First paragraph.", "Second [31mline."]);
        assert!(!text.iter().any(|t| t.contains('\u{1b}')));
        // A cut window says so.
        assert_eq!(panel_lines(&lines, true)[0].text, "… earlier activity not shown");
    }

    /// The brief shows its head and points at the brief tab; other prompts
    /// (steers, harness notes) are shown whole up to 40 lines.
    #[test]
    fn dialog_shows_prompt_blocks() {
        let brief = format!("---\nid: a1\n---\n{}", (0..20).map(|i| format!("b{i}")).collect::<Vec<_>>().join("\n"));
        let steer = (0..45).map(|i| format!("s{i}")).collect::<Vec<_>>().join("\n");
        let got = texts(&[msg_line("user", &brief), msg_line("user", "please \u{7}stop\nand report"), msg_line("user", &steer)]);
        let text: Vec<&str> = got.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(got[0], (LineKind::Section, "▸ prompt · brief · 20 lines".into()));
        assert_eq!(text[1], "  b0");
        assert_eq!(text[12], "  b11");
        assert_eq!(got[13], (LineKind::Dim, "  … 8 more lines (full text: brief tab)".into()));
        assert_eq!(got[14], (LineKind::Section, "▸ prompt · 2 lines".into()));
        assert_eq!(&text[15..17], &["  please stop", "  and report"]);
        assert_eq!(text[17], "▸ prompt · 45 lines");
        assert_eq!(text[18], "  s0");
        assert_eq!(text[57], "  s39");
        assert_eq!(text[58], "  … 5 more lines");
        assert_eq!(text.len(), 59);
        assert!(got[1..13].iter().all(|(k, _)| *k == LineKind::Dim));
        // An empty reply adds no heading.
        assert!(texts(&[msg_line("assistant", "  ")]).is_empty());
    }

    /// Each call is a two-line card: the call, then how long it took,
    /// `running…`, or the failure with the tail of its output.
    #[test]
    fn dialog_tool_cards_show_duration_running_and_failure_tail() {
        let got = texts(&[
            call_line("ok", "2026-12-11T10:00:00Z"),
            result_line("ok", "2026-12-11T10:00:01.234Z", "lots\nof\noutput", false),
            call_line("fast", "2026-12-11T10:00:00.000Z"),
            result_line("fast", "2026-12-11T10:00:00.032Z", "x", false),
            call_line("bad", "2026-12-11T10:00:00Z"),
            result_line("bad", "2026-12-11T10:00:02Z", "e1\ne2\n\x1b[1me3\ne4\n", true),
            call_line("live", "2026-12-11T10:00:03Z"),
        ]);
        let want: Vec<(LineKind, String)> = [
            (LineKind::Header, "⚙ bash(cargo test)"),
            (LineKind::Dim, "  Took 1.2s"),
            (LineKind::Header, "⚙ bash(cargo test)"),
            (LineKind::Dim, "  Took 32ms"),
            (LineKind::Header, "⚙ bash(cargo test)"),
            (LineKind::Error, "  ✗ Took 2.0s"),
            (LineKind::Error, "    e2"),
            (LineKind::Error, "    [1me3"),
            (LineKind::Error, "    e4"),
            (LineKind::Header, "⚙ bash(cargo test)"),
            (LineKind::Dim, "  running…"),
        ]
        .into_iter()
        .map(|(k, t)| (k, t.to_string()))
        .collect();
        assert_eq!(got, want);
        assert_eq!(took("2026-12-11T10:00:00Z", "2026-12-11T10:02:05Z").as_deref(), Some("2m05s"));
        assert_eq!(took("t", "2026-12-11T10:02:05Z"), None);
    }

    use super::*;
    use std::time::Duration;

    fn row(id: &str, state: AgentState, elapsed: u64, ago: Option<u64>, label: Option<&str>) -> AgentRow {
        AgentRow {
            id: id.into(),
            state,
            elapsed_secs: elapsed,
            finished_ago_secs: ago,
            role: None,
            label: label.map(String::from),
            codename: None,
            task_line: None,
            model: None,
        }
    }

    // ── rows ─────────────────────────────────────────────────────────

    #[test]
    fn rows_order_live_first_then_finished_most_recent_first() {
        let mut rows = vec![
            row("a1", AgentState::Completed, 10, Some(300), None),
            row("a10", AgentState::Running, 5, None, None),
            row("a2", AgentState::Failed, 10, Some(5), None),
            row("a9", AgentState::Queued, 0, None, None),
            row("a3", AgentState::Stopped, 10, Some(5), None),
        ];
        order_rows(&mut rows);
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        // Live by id (numeric, so a9 before a10), then finished: a3 and a2
        // tie on recency (higher id first), a1 is oldest.
        assert_eq!(ids, ["a9", "a10", "a3", "a2", "a1"]);
    }

    #[test]
    fn build_row_names_from_label_role_or_task() {
        let brief = "---\nid: a1\nrole: reviewer\nlabel: review auth\nstate: done\n---\n\n# Brief\n\n## Task\n\nlook at login\n\n## Role\n\nreviewer\n";
        let r = build_row("a1", AgentState::Completed, 3, Some(1), brief);
        assert_eq!(r.name(), "review auth");
        assert_eq!(r.role.as_deref(), Some("reviewer"));
        assert_eq!(r.task_line.as_deref(), Some("look at login"));

        let no_label = "---\nid: a1\nrole: (default)\nlabel: (none)\n---\n\n# Brief\n\n## Task\n\nlook at login\n\n## Role\n\n(default)\n";
        let r = build_row("a1", AgentState::Running, 3, None, no_label);
        assert_eq!(r.name(), "look at login");
        assert_eq!(build_row("a7", AgentState::Running, 0, None, "").name(), "#a7");
    }

    #[test]
    fn build_row_strips_control_characters() {
        let brief = "---\nlabel: hi\u{1b}[31mred\u{7}\n---\n";
        let r = build_row("a1", AgentState::Running, 0, None, brief);
        assert_eq!(r.label.as_deref(), Some("hi[31mred"));
    }

    /// The agent's name shows next to its id, and queries can find it.
    #[test]
    fn agents_are_known_by_their_name_too() {
        let brief = "---\nid: a2\nlabel: install the skill\nname: Curie\n---\n\n# Brief\n\n## Task\n\ndo it\n";
        let r = build_row("a2", AgentState::Running, 5, None, brief);
        assert_eq!(r.codename.as_deref(), Some("Curie"));
        assert_eq!(picker_items(&[r.clone()])[0].0, "● a2  Curie · install the skill");
        assert_eq!(resolve_agent("curie", &[r]), Ok("a2".to_string()));
    }

    #[test]
    fn picker_items_carry_glyph_id_name_and_clock() {
        let items = picker_items(&[
            row("a2", AgentState::Running, 65, None, Some("busy")),
            row("a1", AgentState::Completed, 9, Some(4), Some("done one")),
        ]);
        assert_eq!(items[0], ("● a2  busy".to_string(), "running 1m05s".to_string(), "a2".to_string()));
        assert_eq!(items[1].0, "✓ a1  done one");
        assert_eq!(items[1].1, "done 9s");
        assert_eq!(items[1].2, "a1");
    }

    #[test]
    fn picker_names_are_clipped_by_display_width() {
        let long = "日本語".repeat(30);
        let items = picker_items(&[row("a1", AgentState::Running, 0, None, Some(&long))]);
        assert!(display_width(&items[0].0) <= 3 + 4 + PICKER_NAME_COLS, "{}", items[0].0);
        assert!(items[0].0.ends_with('…'));
    }

    // ── resolution ───────────────────────────────────────────────────

    fn named(id: &str, state: AgentState, label: &str) -> AgentRow {
        row(id, state, 1, state.is_terminal().then_some(1), Some(label))
    }

    #[test]
    fn resolve_finds_finished_agents_by_id_and_name() {
        let rows = vec![
            named("a1", AgentState::Completed, "Alpha"),
            named("a2", AgentState::Running, "bravo"),
        ];
        assert_eq!(resolve_agent("a1", &rows), Ok("a1".into()));
        assert_eq!(resolve_agent(" A2 ", &rows), Ok("a2".into()));
        assert_eq!(resolve_agent("alp", &rows), Ok("a1".into()));
        assert_eq!(resolve_agent("BRA", &rows), Ok("a2".into()));
    }

    #[test]
    fn resolve_ambiguous_name_lists_candidates_and_picks_nothing() {
        let rows = vec![
            named("a1", AgentState::Completed, "build api"),
            named("a2", AgentState::Failed, "build ui"),
            named("a3", AgentState::Running, "test"),
        ];
        let err = resolve_agent("build", &rows).unwrap_err();
        assert!(err.contains("a1") && err.contains("a2") && !err.contains("a3"), "{err}");
        assert!(err.contains("2 agents"), "{err}");
    }

    #[test]
    fn resolve_unknown_is_one_line() {
        let rows = vec![named("a1", AgentState::Completed, "alpha")];
        for q in ["a9", "nope"] {
            let err = resolve_agent(q, &rows).unwrap_err();
            assert!(!err.contains('\n'), "{err}");
            assert!(err.contains("no agent"), "{err}");
        }
        assert_eq!(resolve_agent("a1", &[]), Err("no agents in this session".into()));
    }

    #[test]
    fn agent_id_shape() {
        assert!(is_agent_id("a1") && is_agent_id("a42"));
        assert!(!is_agent_id("a") && !is_agent_id("alpha") && !is_agent_id("1") && !is_agent_id("a1b"));
    }

    #[test]
    fn agent_list_groups_all_rows_once_and_leaves_details_out() {
        assert_eq!(list_lines(&[], 80)[0].to_string(), "no agents in this run");
        let mut live = row("a1", AgentState::Running, 117, None, Some("优化启动与终端底栏"));
        live.codename = Some("Ritchie 2".into());
        let mut queued = row("a2", AgentState::Queued, 5, None, Some("Turing"));
        queued.codename = Some("Unknown codename".into());
        let mut done = row("a3", AgentState::Completed, 70, Some(1), Some("修复测试"));
        done.codename = Some("Curie".into());
        let old = row("a4", AgentState::Failed, 8, Some(3), Some("Turing"));
        let rows = [live, queued, done, old];
        let wide = list_lines(&rows, 120).iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");
        assert!(wide.contains("a1 Ritchie 2 · running 1m57s · 优化启动与终端底栏"), "{wide}");
        assert!(wide.contains("a2 Unknown codename · queued 5s") && wide.contains("a3 Curie · done 1m10s"), "{wide}");
        assert!(wide.find("active").unwrap() < wide.find("a2").unwrap());
        assert!(wide.find("a2").unwrap() < wide.find("finished").unwrap());
        assert!(wide.find("finished").unwrap() < wide.find("a3").unwrap());
        for id in ["a1", "a2", "a3", "a4"] {
            assert_eq!(wide.matches(id).count(), 1, "{wide}");
        }
        assert!(!wide.contains("report.md") && !wide.contains("艾伦·图灵"), "{wide}");
        let narrow = list_lines(&rows, 30).iter().map(ToString::to_string).collect::<Vec<_>>();
        assert!(narrow.iter().any(|line| line.contains("a1") && line.ends_with("running 1m57s")));
        let bios = narrow.iter().filter_map(|line| line.strip_prefix("    ")).collect::<Vec<_>>();
        assert!(bios.len() > 2);
        assert!(bios.iter().all(|line| display_width(line) <= 26));
        let normalized = |s: &str| s.replace(' ', "");
        let complete = ["Ritchie", "Curie"].map(|name| crate::agent::names::biography(name).unwrap()).concat();
        assert_eq!(normalized(&bios.concat()), normalized(&complete));
    }

    // ── parsing ──────────────────────────────────────────────────────

    #[test]
    fn task_text_stops_at_the_role_section() {
        let b = "---\nid: a1\n---\n\n# Brief\n\n## Task\n\nline one\nline two\n\n## Role\n\nr\n\n## Tools\n\n(all)\n\n## Model\n\n(inherit)\n\n<!-- nanopi:amendments -->\n";
        assert_eq!(task_text(b).as_deref(), Some("line one\nline two"));
        assert_eq!(task_text("just text").as_deref(), Some("just text"));
        assert_eq!(task_text("---\nid: a1\n---\n"), None);
    }

    /// Design §5.3 / T10: the timeline files hold only the tool enum and the
    /// `call` ordinal. The readable `$ command` is produced at display time
    /// from the local transcript, so a secret that only exists in a command
    /// argument reaches the screen and never the journal.
    #[test]
    fn timeline_tab_labels_come_from_the_transcript_and_never_reach_the_files() {
        use crate::agent::worker_timeline as tl;
        const SECRET: &str = "sk-TIMELINE-SECRET-9f3a";
        let dir = crate::ScratchPath::dir("nanopi-timeline-tab-");

        // The transcript is the only place the command (and its secret) lives.
        let session = dir.join("transcript.jsonl");
        std::fs::write(
            &session,
            [
                serde_json::json!({"type":"session","version":2}).to_string(),
                serde_json::json!({
                    "type":"tool_call","id":"c1","timestamp":"t","tool_name":"bash",
                    "arguments":{"command":format!("export TOKEN={SECRET} && cargo build --release")}
                })
                .to_string(),
                serde_json::json!({"type":"tool_result","tool_call_id":"c1","timestamp":"t","content":format!("built with {SECRET}"),"is_error":false})
                    .to_string(),
            ]
            .join("\n")
                + "\n",
        )
        .unwrap();

        // One dispatch written the way the hooks write it: a bash tool span
        // with `call` 1, and no free text anywhere.
        let writer = tl::TimelineWriter::for_dir(&*dir);
        let dispatch = writer.begin_run();
        let ids = tl::Ids::new().with_dispatch(dispatch).with_tool_call(1, 1).with_turn(1);
        let tool = writer.span(tl::Phase::Tool, ids, Some(tl::ToolKind::Bash));
        std::thread::sleep(std::time::Duration::from_millis(5));
        tool.end(tl::Outcome::Ok, tl::Fields { out_bytes: Some(4096), ..tl::Fields::default() });
        writer.end_run(dispatch, tl::Outcome::Ok);
        assert!(writer.flush(), "journal drained");

        // Display: the label is read from the transcript now.
        let lines = timeline_lines(&*dir, true, 200);
        let text: Vec<String> = lines.iter().map(|l| l.text.clone()).collect();
        let joined = text.join("\n");
        assert!(
            joined.contains(&format!("$ export TOKEN={SECRET}")),
            "the command label is rendered from the transcript: {joined}"
        );
        assert!(joined.contains("longest spans"), "{joined}");

        // Privacy: nothing the timeline module writes contains it.
        for name in [tl::FILE, tl::SUMMARY_FILE, tl::LIVE_FILE] {
            let path = dir.join(name);
            if let Ok(body) = std::fs::read_to_string(&path) {
                assert!(!body.contains(SECRET), "{name} leaked the secret");
                assert!(!body.contains("cargo"), "{name} carries no command text");
            }
        }
        assert!(dir.join(tl::FILE).exists(), "the journal was written");
    }

    /// A missing transcript falls back to `bash #14` rather than inventing a
    /// label, and the summary cache is used when it matches the journal.
    #[test]
    fn timeline_tab_without_a_transcript_falls_back_to_the_call_ordinal() {
        use crate::agent::worker_timeline as tl;
        let dir = crate::ScratchPath::dir("nanopi-timeline-notranscript-");
        let writer = tl::TimelineWriter::for_dir(&*dir);
        let dispatch = writer.begin_run();
        let ids = tl::Ids::new().with_dispatch(dispatch).with_tool_call(14, 2).with_turn(3);
        let tool = writer.span(tl::Phase::Tool, ids, Some(tl::ToolKind::Bash));
        std::thread::sleep(std::time::Duration::from_millis(5));
        tool.end(tl::Outcome::Ok, tl::Fields::default());
        writer.end_run(dispatch, tl::Outcome::Ok);
        assert!(writer.flush());

        let joined: String = timeline_lines(&*dir, false, 200)
            .iter()
            .map(|l| l.text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("bash #14"), "{joined}");
        assert!(joined.contains("call 14"), "{joined}");
        assert!(joined.contains("reconciled"), "a closed run reports reconciliation: {joined}");
    }

    // ── loaders (real files) ─────────────────────────────────────────

    fn entry_for(dir: &Path, state: AgentState, started: Instant, finished: Option<Instant>) -> AgentEntry {
        AgentEntry { route: Default::default(),
            id: "a1".into(), pid: None, transcript_start: None, state, started, finished, dir: dir.to_path_buf() }
    }

    #[test]
    fn collect_rows_orders_live_before_finished() {
        let root = tempfile::tempdir().unwrap();
        let mk = |id: &str, label: &str| {
            let dir = root.path().join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("brief.md"), format!("---\nid: {id}\nlabel: {label}\n---\n")).unwrap();
            dir
        };
        let t0 = Instant::now();
        let mut snapshot = Vec::new();
        for (id, label, state, fin) in [
            ("a1", "first", AgentState::Completed, Some(10)),
            ("a2", "second", AgentState::Running, None),
            ("a3", "third", AgentState::Failed, Some(20)),
        ] {
            let mut e = entry_for(&mk(id, label), state, t0, fin.map(|s| t0 + Duration::from_secs(s)));
            e.id = id.into();
            snapshot.push(e);
        }
        let rows = collect_rows(&snapshot, t0 + Duration::from_secs(100));
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["a2", "a3", "a1"]);
        assert_eq!(rows[0].elapsed_secs, 100);
        assert_eq!(rows[1].elapsed_secs, 20);
        assert_eq!(rows[1].finished_ago_secs, Some(80));
    }
}

// ─────────────────────────────────────────────────────────────────────
// Timeline tab (design §5)
// ─────────────────────────────────────────────────────────────────────

/// How many of the longest spans the timeline lists.
const TIMELINE_TOP: usize = 10;
/// Bytes of `transcript.jsonl` read for command labels. Beyond this later
/// `call` ordinals fall back to `bash #14` — a label is never invented.
const LABEL_CAP: u64 = 8 * 1024 * 1024;
/// Longest command label shown, in characters.
const LABEL_CHARS: usize = 60;

/// Command labels for the timeline, read from the local transcript at display
/// time (design §5.3).
///
/// The timeline files carry only the fixed tool enum and the `call` ordinal,
/// so a readable `$ cargo build --release` is looked up here, from the
/// `call`-th `tool_call` entry of this agent's own transcript. Missing
/// transcript, a truncated read or a `call` past the end all fall back to
/// `<tool> #<call>`; nothing is guessed.
#[derive(Debug, Default, Clone)]
pub struct CommandLabels {
    /// `(tool_name, cleaned arguments)`, 1-based by position.
    calls: Vec<(String, String)>,
}

impl CommandLabels {
    /// Read this agent's transcript (and `first-attempt/transcript.jsonl`, the
    /// archived first route attempt, when present).
    pub fn load(dir: &Path) -> Self {
        let mut labels = Self::from_transcript(&dir.join("transcript.jsonl"));
        if labels.calls.is_empty() {
            labels = Self::from_transcript(&dir.join("first-attempt").join("transcript.jsonl"));
        }
        labels
    }

    fn from_transcript(path: &Path) -> Self {
        let Some((body, _truncated)) = read_head(path, LABEL_CAP) else {
            return Self::default();
        };
        let mut calls = Vec::new();
        for line in body.lines() {
            let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
            // Session entries are `{"type":"tool_call","tool_name":…,
            // "arguments":{…}}`; anything else is not a call.
            if v.get("type").and_then(Value::as_str) != Some("tool_call") {
                continue;
            }
            let name = v
                .get("tool_name")
                .or_else(|| v.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let args = summarize_args(v.get("arguments"));
            calls.push((name, args));
        }
        Self { calls }
    }

    /// `Some("$ cargo build --release")`-style label for the span, or `None`
    /// when the transcript cannot answer.
    pub fn label(&self, tool: Option<crate::agent::worker_timeline::ToolKind>, call: Option<u32>) -> Option<String> {
        let fallback = |call: Option<u32>| {
            let tool = tool.map_or("tool", crate::agent::worker_timeline::ToolKind::label);
            call.map(|n| format!("{tool} #{n}"))
        };
        let Some(call) = call.filter(|n| *n > 0) else {
            return fallback(call);
        };
        let Some((name, args)) = self.calls.get(call as usize - 1) else {
            return fallback(Some(call));
        };
        let args = one_line_raw(args);
        if args.is_empty() {
            return Some(one_line(name));
        }
        let text = if crate::agent::worker_timeline::ToolKind::from_tool_name(name)
            .is_command()
        {
            format!("$ {args}")
        } else {
            format!("{}({args})", one_line(name))
        };
        Some(cap_chars(&sanitize(&text), LABEL_CHARS))
    }
}

/// Milliseconds as `m:ss` / `h:mm:ss`, the form §5.2 uses for buckets; below
/// a second the milliseconds are shown as they are.
fn phase_duration(ms: u64) -> String {
    let secs = ms / 1000;
    if ms < 1000 {
        format!("{ms}ms")
    } else if secs < 60 {
        format!("{}.{:01}s", secs, (ms % 1000) / 100)
    } else if secs < 3600 {
        format!("{}:{:02}", secs / 60, secs % 60)
    } else {
        format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
    }
}

/// One line of the non-overlapping wall-clock table (design §5.1, §5.2).
struct Bucket {
    label: &'static str,
    ms: u64,
    note: Option<String>,
}

fn buckets(s: &crate::agent::worker_timeline::TimelineSummary) -> Vec<Bucket> {
    let w = &s.wall;
    let tool = if s.counts.tools > 0 {
        Some(format!("{} call(s), {} batch(es)", s.counts.tools, s.tools.batches.len()))
    } else {
        None
    };
    let headers = if s.counts.requests > 0 {
        let mut note = format!("{} request(s)", s.counts.requests);
        if s.requests.headers_failed_ms > 0 {
            note.push_str(&format!("; failed tries {}", phase_duration(s.requests.headers_failed_ms)));
        }
        Some(note)
    } else {
        None
    };
    let retries = if s.counts.retries > 0 {
        let mut note = format!("{} wait(s)", s.counts.retries);
        let statuses: Vec<String> = s
            .failed_tries
            .iter()
            .filter_map(|f| f.status.map(|code| code.to_string()).or_else(|| f.cause.map(|c| c.label().to_string())))
            .collect();
        if !statuses.is_empty() {
            note.push_str(&format!(": {}", statuses.join(", ")));
        }
        Some(note)
    } else {
        None
    };
    let unknown = if s.unknown_ms > 0 {
        Some(
            s.unknown
                .iter()
                .map(|u| format!("{} {}", unknown_reason(u.reason), phase_duration(u.ms)))
                .collect::<Vec<_>>()
                .join(" · "),
        )
    } else {
        None
    };
    let startup = (s.counts.procs > 0).then(|| format!("{} proc(s)", s.counts.procs));
    [
        Bucket { label: "tools", ms: w.tool_ms, note: tool },
        Bucket { label: "receiving responses", ms: w.body_ms, note: None },
        Bucket { label: "waiting for headers", ms: w.headers_ms, note: headers },
        Bucket { label: "retry waits", ms: w.retry_wait_ms, note: retries },
        Bucket { label: "paused", ms: w.pause_ms, note: None },
        Bucket { label: "context compaction", ms: w.compact_ms, note: None },
        Bucket { label: "queue", ms: w.queue_ms, note: None },
        Bucket { label: "local processing", ms: w.local_ms, note: None },
        Bucket { label: "startup", ms: w.startup_ms, note: startup },
        Bucket { label: "merge", ms: w.merge_ms, note: None },
        Bucket { label: "verify", ms: w.verify_ms, note: None },
        Bucket { label: "unknown", ms: s.unknown_ms, note: unknown },
    ]
    .into_iter()
    .filter(|b| b.ms > 0)
    .collect()
}

fn unknown_reason(reason: crate::agent::worker_timeline::UnknownReason) -> &'static str {
    use crate::agent::worker_timeline::UnknownReason as R;
    match reason {
        R::BetweenProcs => "between_procs",
        R::CrashGap => "crash_gap",
        R::Dropped => "dropped",
        R::ClockJump => "clock_jump",
        R::NoData => "no_data",
    }
}

fn quality_label(q: crate::agent::worker_timeline::DataQuality) -> &'static str {
    use crate::agent::worker_timeline::DataQuality as Q;
    match q {
        Q::Complete => "complete",
        Q::Partial => "partial",
        Q::Legacy => "legacy",
    }
}

/// The Timeline tab as plain data (design §5).
///
/// `detail` adds the drill-down level: every tool group and every one of the
/// longest spans with its identity (`proc/attempt/cont/turn/req/try/call`), so
/// a span can be found in the transcript by its `call` ordinal.
pub fn timeline_lines(dir: &Path, detail: bool, width: usize) -> Vec<CardLine> {
    use crate::agent::worker_timeline as tl;
    use LineKind::*;
    let width = width.max(20);
    let inner = width - 2;
    let mut out: Vec<CardLine> = Vec::new();

    let Some(s) = tl::summary(dir) else {
        out.push(line(Dim, "  no timeline recorded for this agent"));
        return out;
    };

    // ── legacy archive (design §1.4) ────────────────────────────────
    if s.data_quality == tl::DataQuality::Legacy {
        out.push(line(Section, "legacy archive · no phase reconciliation"));
        out.push(line(
            Dim,
            "  metadata written before the timeline existed; totals are what was recorded then,",
        ));
        out.push(line(Dim, "  not a reconciled wall clock."));
        if let Some(l) = &s.legacy {
            for (label, ms) in [
                ("queue", l.queue_ms),
                ("execution", l.execution_ms),
                ("merge", l.merge_ms),
                ("pre-merge verify", l.premerge_verify_ms),
                ("batch verify (shared, planned)", l.postbatch_verify_ms),
            ] {
                if let Some(ms) = ms {
                    out.push(line(Body, format!("  {label:<26} {}", phase_duration(ms))));
                }
            }
        }
        return out;
    }

    // ── header ──────────────────────────────────────────────────────
    let state = if s.coverage_ms < s.elapsed_ms {
        format!("{} so far", phase_duration(s.coverage_ms))
    } else {
        format!("{} wall", phase_duration(s.elapsed_ms))
    };
    let mut procs = format!("{} proc(s)", s.counts.procs);
    if s.counts.continuations > 0 {
        procs.push_str(&format!(" ({} auto-continue(s)", s.counts.continuations));
        if s.counts.attempts > 1 {
            procs.push_str(&format!(", {} route attempt(s)", s.counts.attempts));
        }
        procs.push(')');
    } else if s.counts.attempts > 1 {
        procs.push_str(&format!(", {} route attempt(s)", s.counts.attempts));
    }
    for l in wrap(
        &format!("{state} · {procs} · data: {}", quality_label(s.data_quality)),
        inner,
    ) {
        out.push(line(Header, format!("  {l}")));
    }

    // ── non-overlapping wall clock ──────────────────────────────────
    let total = s.elapsed_ms.max(1);
    out.push(line(Section, "where the time went (wall, non-overlapping)"));
    let rows = buckets(&s);
    let label_w = rows.iter().map(|b| b.label.len()).max().unwrap_or(0).max(8);
    let bar_w = inner.saturating_sub(label_w + 20).clamp(3, 24);
    for b in &rows {
        #[allow(clippy::cast_precision_loss)]
        let share = (b.ms as f64) * 100.0 / (total as f64);
        #[allow(clippy::cast_precision_loss, clippy::cast_sign_loss, clippy::cast_possible_truncation)]
        let filled = (((b.ms as f64) / (total as f64)) * bar_w as f64).round() as usize;
        let bar = "█".repeat(filled.min(bar_w));
        let mut text = format!(
            "  {:<label_w$}  {:>9}  {:>5.1}%  {bar}",
            b.label,
            phase_duration(b.ms),
            share
        );
        if let Some(note) = &b.note {
            text.push_str(&format!("  ({note})"));
        }
        out.push(line(Body, clip(&text, width)));
    }
    out.push(line(Dim, clip(&format!("  {}", "─".repeat(inner.saturating_sub(4))), width)));
    let verdict = if s.reconciled() {
        "✓ reconciled".to_string()
    } else {
        format!(
            "⚠ partial: {} ms unaccounted",
            (total - s.wall.total_ms().min(total)).max(0)
        )
    };
    out.push(line(
        Body,
        clip(&format!("  {:<label_w$}  {:>9}  100%   {verdict}", "total", phase_duration(s.elapsed_ms)), width),
    ));

    // ── tools ───────────────────────────────────────────────────────
    if !s.tools.groups.is_empty() {
        out.push(line(
            Section,
            format!(
                "tools (wall {} · cumulative {}, parallel overlap {})",
                phase_duration(s.tools.wall_ms),
                phase_duration(s.tools.cumulative_ms),
                phase_duration(s.tools.overlap_ms)
            ),
        ));
        for g in &s.tools.groups {
            let text = format!(
                "  {} ×{:<3} {:>9}  cumulative {}",
                g.tool.label(),
                g.spans,
                phase_duration(g.union_ms),
                phase_duration(g.cumulative_ms)
            );
            out.push(line(Body, clip(&text, width)));
        }
        if detail {
            for b in &s.tools.batches {
                if b.spans < 2 {
                    continue;
                }
                let text = format!(
                    "  batch {} · {} span(s) · wall {} (cumulative {}) · critical {}",
                    b.batch,
                    b.spans,
                    phase_duration(b.wall_ms),
                    phase_duration(b.cumulative_ms),
                    b.critical_id.map_or_else(|| "—".to_string(), |id| format!("#{id}")),
                );
                out.push(line(Dim, clip(&text, width)));
            }
        }
    }

    // ── background jobs (not part of the wall clock) ────────────────
    if !s.jobs.is_empty() {
        out.push(line(Section, "background jobs (not in wall time)"));
        for job in &s.jobs {
            let name = job.job.map_or_else(|| "job".to_string(), |j| format!("j-{}", j.short()));
            let outcome = job.outcome.map_or("open", |o| match o {
                tl::Outcome::Ok => "ok",
                tl::Outcome::Error => "error",
                tl::Outcome::Cancelled => "cancelled",
                tl::Outcome::Timeout => "timeout",
                tl::Outcome::Interrupted => "interrupted",
            });
            let code = job.exit_code.map(|c| format!(" exit {c}")).unwrap_or_default();
            let bytes = job.out_bytes.map(|b| format!(" · {b} B")).unwrap_or_default();
            let text = format!(
                "  {name} {}{code} · {} · {} span(s){bytes}",
                phase_duration(job.ms),
                outcome,
                job.spans
            );
            out.push(line(Body, clip(&text, width)));
        }
    }

    // ── longest spans ───────────────────────────────────────────────
    if !s.top.is_empty() {
        out.push(line(Section, "longest spans"));
        let labels = CommandLabels::load(dir);
        for (i, t) in s.top.iter().take(TIMELINE_TOP).enumerate() {
            let ph = t.ph.label();
            let name = labels.label(t.tool, t.call).unwrap_or_default();
            let mut where_ = Vec::new();
            if let Some(turn) = t.turn {
                where_.push(format!("turn {turn}"));
            }
            if let Some(req) = t.req {
                where_.push(format!("req {req}"));
            }
            if let Some(try_) = t.try_ {
                where_.push(format!("try {try_}"));
            }
            if let Some(call) = t.call {
                where_.push(format!("call {call}"));
            }
            if let Some(batch) = t.batch {
                where_.push(format!("batch {batch}"));
            }
            if !t.closed {
                where_.push("unclosed".into());
            }
            let mut text = format!("{:>2}. {:>9}  {ph:<10}", i + 1, phase_duration(t.ms));
            if !name.is_empty() {
                text.push_str(&format!("  {name}"));
            }
            if !where_.is_empty() {
                text.push_str(&format!("  · {}", where_.join(" · ")));
            }
            if detail {
                if let Some(ob) = t.out_bytes {
                    text.push_str(&format!(" · out {ob} B"));
                }
                if let Some(o) = t.outcome {
                    text.push_str(&format!(" · {}", match o {
                        tl::Outcome::Ok => "ok",
                        tl::Outcome::Error => "error",
                        tl::Outcome::Cancelled => "cancelled",
                        tl::Outcome::Timeout => "timeout",
                        tl::Outcome::Interrupted => "interrupted",
                    }));
                }
            }
            out.push(line(Body, clip(&text, width)));
        }
    }

    if detail {
        out.push(line(Section, "counts"));
        let c = &s.counts;
        out.push(line(
            Dim,
            clip(
                &format!(
                    "  procs {} · turns {} · requests {} · retries {} · tools {} · jobs {} · failed tries {} · lines {}{}",
                    c.procs, c.turns, c.requests, c.retries, c.tools, c.jobs, c.failed_tries, c.lines,
                    if c.dropped > 0 { format!(" · dropped {}", c.dropped) } else { String::new() }
                ),
                width,
            ),
        ));
        if !s.failed_tries.is_empty() {
            for f in &s.failed_tries {
                let diag = [
                    f.status.map(|s| s.to_string()),
                    f.cause.map(|c| c.label().to_string()),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ");
                out.push(line(
                    Dim,
                    clip(
                        &format!(
                            "  failed try req {} try {} · headers {} · body {} · wait {}{}",
                            f.req,
                            f.try_,
                            phase_duration(f.headers_ms),
                            phase_duration(f.body_ms),
                            phase_duration(f.wait_ms),
                            if diag.is_empty() { String::new() } else { format!(" · {diag}") }
                        ),
                        width,
                    ),
                ));
            }
        }
    }
    out
}
