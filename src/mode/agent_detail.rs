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

use super::agents_strip::{display_width, format_elapsed, glyph_for, sanitize, truncate_to_width};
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

/// The shape of a registry agent id: `a<N>`, or `p<N>` for an agent re-attached from an earlier process.
pub fn is_agent_id(q: &str) -> bool {
    q.strip_prefix('a')
        .or_else(|| q.strip_prefix('p'))
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// Numeric suffix of an agent id, for ordering (`a10` after `a9`); a
/// re-attached `p<N>` (Q2c) orders by its number too.
fn id_number(id: &str) -> u64 {
    id.strip_prefix('a')
        .or_else(|| id.strip_prefix('p'))
        .and_then(|d| d.parse().ok())
        .unwrap_or(u64::MAX)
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

use crate::util::text::clip as cap_chars;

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
    v.map(|s| s.trim().to_string()).filter(|s| {
        !s.is_empty()
            && !matches!(
                s.as_str(),
                "(none)" | "(unknown)" | "(inherit)" | "(default)"
            )
    })
}

/// First non-blank line of `s`, trimmed, at most `max` characters.
pub(crate) fn first_line(s: &str, max: usize) -> String {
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
        model: text(front_matter_get(brief, "model"))
            .map(|s| s.rsplit('/').next().unwrap_or(&s).to_owned()),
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
                e.finished
                    .map(|f| now.saturating_duration_since(f).as_secs()),
                &brief,
            );
            if let Some(model) = e.route.short_model() {
                row.model = Some(one_line(model));
            }
            row
        })
        .collect();
    order_rows(&mut rows);
    rows
}

/// Agent ids in the picker's order ([`order_rows`]) without reading any
/// file: ordering needs only id, state and finish time, so this is cheap
/// enough for the UI tick and every redraw. Used by the panel's `[` / `]`.
pub fn order_ids(snapshot: &[AgentEntry], now: Instant) -> Vec<String> {
    let mut rows: Vec<AgentRow> = snapshot
        .iter()
        .map(|e| {
            let end = e.finished.unwrap_or(now);
            build_row(
                &e.id,
                e.state,
                end.saturating_duration_since(e.started).as_secs(),
                e.finished
                    .map(|f| now.saturating_duration_since(f).as_secs()),
                "",
            )
        })
        .collect();
    order_rows(&mut rows);
    rows.into_iter().map(|r| r.id).collect()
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
            many.iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        )),
    }
}

/// `done 1m05s` / `running 12s`: the state word and the clock that goes
/// with it.
fn state_clock(row: &AgentRow) -> String {
    format!(
        "{} {}",
        row.state.as_str(),
        format_elapsed(row.elapsed_secs)
    )
}

/// Widest name the picker shows before clipping it.
const PICKER_NAME_COLS: usize = 36;

/// `(label, description, id)` per picker row, in display order: glyph, id
/// and name on the left, state and clock on the right.
pub fn picker_items(rows: &[AgentRow]) -> Vec<(String, String, String)> {
    rows.iter()
        .map(|r| {
            let name = clip(&r.name(), PICKER_NAME_COLS);
            let who = r
                .codename
                .as_deref()
                .map(|c| format!("{c} · "))
                .unwrap_or_default();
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
    for (live, title, color) in [
        (true, "── active ──", Color::Cyan),
        (false, "── finished ──", Color::Green),
    ] {
        let mut group = rows.iter().filter(|r| r.is_live() == live).peekable();
        if group.peek().is_none() {
            continue;
        }
        if !out.is_empty() {
            out.push(Line::default());
        }
        out.push(Line::from(Span::styled(
            title,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )));
        for r in group {
            let id = one_line(&r.id);
            let who = r
                .codename
                .as_deref()
                .map(one_line)
                .filter(|name| !name.is_empty());
            let status = row_summary(r);
            let core = format!("{} {id} · {status}", glyph_for(r.state));
            let name_room = width.saturating_sub(display_width(&core) + 1);
            let identity = match who.as_deref() {
                Some(name) if name_room > 0 => format!(
                    "{} {id} {} · {}",
                    glyph_for(r.state),
                    clip(name, name_room),
                    status
                ),
                _ => core,
            };
            let task_room = width.saturating_sub(display_width(&identity) + 3).min(44);
            let mut line = Line::from(Span::styled(
                identity,
                Style::default().add_modifier(Modifier::BOLD),
            ));
            if let Some(task) = r
                .label
                .as_deref()
                .or(r.task_line.as_deref())
                .filter(|_| task_room > 0)
            {
                line.spans.push(Span::raw(format!(
                    " · {}",
                    clip(&one_line(task), task_room)
                )));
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
    out.push(Line::from(Span::styled(
        "/agents <id> to open the agent panel",
        gray,
    )));
    out
}

// ─────────────────────────────────────────────────────────────────────
// Transcript helpers
// ─────────────────────────────────────────────────────────────────────

/// One transcript argument object as `name(summary)`'s summary: the first of
/// the usual path/command/pattern/query fields, else the arguments as compact
/// JSON.
pub(crate) fn summarize_args(args: Option<&Value>) -> String {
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
    cap_chars(
        &s.split_whitespace().collect::<Vec<_>>().join(" "),
        ENTRY_CHARS,
    )
}

/// Is this message the agent's own `brief.md` (front matter and all)?
pub(crate) fn is_brief(content: &str) -> bool {
    let c = content.trim_start();
    c.starts_with("---") && c.lines().skip(1).take(12).any(|l| l.starts_with("id: "))
}

/// A brief's body: the text after its front matter (routing fields, account
/// and model stay off screen), leading blank lines dropped.
pub(crate) fn brief_body(content: &str) -> &str {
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
    /// Tab-separated cells for the Brief routing table.
    RouteRow,
    Dim,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardLine {
    pub kind: LineKind,
    pub text: String,
}

fn line(kind: LineKind, text: impl Into<String>) -> CardLine {
    CardLine {
        kind,
        text: text.into(),
    }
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
        out.push(line(
            LineKind::Dim,
            format!("  {}", sanitize(&cap_chars(l.trim_end(), ENTRY_CHARS))),
        ));
    }
    if all.len() > max {
        out.push(line(
            LineKind::Dim,
            format!("  … {} more lines{more_note}", all.len() - max),
        ));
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
    let entries: Vec<Value> = lines
        .iter()
        .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
        .collect();
    let str_in =
        |v: &Value, key: &str| v.get(key).and_then(Value::as_str).unwrap_or("").to_string();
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
                            out.push(line(
                                LineKind::Section,
                                format!("▸ prompt · brief · {n} lines"),
                            ));
                            push_prompt_body(
                                &mut out,
                                body,
                                PANEL_BRIEF_LINES,
                                " (full text: brief tab)",
                            );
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
                    out.push(line(
                        LineKind::Dim,
                        took.map_or_else(|| "  done".to_string(), |t| format!("  Took {t}")),
                    ));
                    continue;
                }
                out.push(line(
                    LineKind::Error,
                    took.map_or_else(|| "  ✗ failed".to_string(), |t| format!("  ✗ Took {t}")),
                ));
                let content = str_in(r, "content");
                let tail: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
                for l in &tail[tail.len().saturating_sub(PANEL_ERROR_LINES)..] {
                    out.push(line(
                        LineKind::Error,
                        format!("    {}", sanitize(&cap_chars(l.trim_end(), ENTRY_CHARS))),
                    ));
                }
            }
            "tool_result" if !call_ids.contains(&str_of("tool_call_id")) => {
                // Its call fell out of the window: one line of summary.
                let content = str_of("content");
                if v.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
                    out.push(line(
                        LineKind::Error,
                        format!("✗ {}", sanitize(&first_line(&content, ENTRY_CHARS))),
                    ));
                } else {
                    out.push(line(
                        LineKind::Dim,
                        format!("  ↳ {}", sanitize(&first_line(&content, ENTRY_CHARS))),
                    ));
                }
            }
            _ => {}
        }
    }
    out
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
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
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
    pub fn label(
        &self,
        tool: Option<crate::agent::worker_timeline::ToolKind>,
        call: Option<u32>,
    ) -> Option<String> {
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
        let text = if crate::agent::worker_timeline::ToolKind::from_tool_name(name).is_command() {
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
        Some(format!(
            "{} call(s), {} batch(es)",
            s.counts.tools,
            s.tools.batches.len()
        ))
    } else {
        None
    };
    let headers = if s.counts.requests > 0 {
        let mut note = format!("{} request(s)", s.counts.requests);
        if s.requests.headers_failed_ms > 0 {
            note.push_str(&format!(
                "; failed tries {}",
                phase_duration(s.requests.headers_failed_ms)
            ));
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
            .filter_map(|f| {
                f.status
                    .map(|code| code.to_string())
                    .or_else(|| f.cause.map(|c| c.label().to_string()))
            })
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
        Bucket {
            label: "tools",
            ms: w.tool_ms,
            note: tool,
        },
        Bucket {
            label: "receiving responses",
            ms: w.body_ms,
            note: None,
        },
        Bucket {
            label: "waiting for headers",
            ms: w.headers_ms,
            note: headers,
        },
        Bucket {
            label: "retry waits",
            ms: w.retry_wait_ms,
            note: retries,
        },
        Bucket {
            label: "paused",
            ms: w.pause_ms,
            note: None,
        },
        Bucket {
            label: "context compaction",
            ms: w.compact_ms,
            note: None,
        },
        Bucket {
            label: "queue",
            ms: w.queue_ms,
            note: None,
        },
        Bucket {
            label: "local processing",
            ms: w.local_ms,
            note: None,
        },
        Bucket {
            label: "startup",
            ms: w.startup_ms,
            note: startup,
        },
        Bucket {
            label: "merge",
            ms: w.merge_ms,
            note: None,
        },
        Bucket {
            label: "verify",
            ms: w.verify_ms,
            note: None,
        },
        Bucket {
            label: "unknown",
            ms: s.unknown_ms,
            note: unknown,
        },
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

/// Plan progress as plain facts: `steps 2/4 done` from `plan.json` plus the
/// `steps/NN.md` submissions. No plan → no number is invented; a plan whose
/// steps cannot be counted says so. Unsubmitted steps are unreported, not
/// failed (todo-0.19.1 #2).
pub(crate) fn steps_summary_line(dir: &Path) -> String {
    use crate::agent::brief::{load_plan, submitted_steps};
    let Some(plan) = load_plan(dir) else {
        return "steps: no plan recorded".to_string();
    };
    let total = plan.steps.len();
    let done = submitted_steps(dir, total).count_ones() as usize;
    format!("steps: {done}/{total} done")
}

/// What the worker is doing or waiting for, in plain words (todo-0.19.1 #2).
///
/// Sources, in precedence order: the terminal `run_end` outcome (an archived
/// agent's final state), else the journal's open spans and retry marker via
/// the live view. The live view's ages are clock-projected and can be
/// wrong for another process, so none are shown; what is shown is the state
/// and, for a wait, the recorded reason. A journal with nothing readable says
/// `unknown` rather than guessing.
fn activity_summary_line(dir: &Path, legacy: bool) -> String {
    use crate::agent::worker_timeline::{live_view, LiveState, Phase};
    if legacy {
        return "activity: legacy archive has no live record".to_string();
    }
    let lines = crate::agent::worker_timeline::read_lines(dir);
    if lines.is_empty() {
        return "activity: unknown (nothing recorded)".to_string();
    }
    // Ages are not trustworthy across processes; only `now_mono`'s own
    // worker sees them fresh. Pass the journal's own extent so the ages the
    // reducer derives stay finite but are never displayed.
    let view = live_view(&lines, 0);
    let wait_reason = || {
        view.retry
            .map(|r| match (r.status, r.cause) {
                (Some(status), _) => format!("HTTP {status}"),
                (None, Some(cause)) => cause.label().to_string(),
                (None, None) => "network error".to_string(),
            })
            .unwrap_or_else(|| "the last try failed".to_string())
    };
    let text = match view.state {
        LiveState::Finished => "activity: finished (ok)".to_string(),
        LiveState::Failed => "activity: finished (failed)".to_string(),
        LiveState::Stopped => "activity: finished (stopped)".to_string(),
        LiveState::Interrupted => "activity: finished (interrupted)".to_string(),
        LiveState::Queued => "activity: queued, not started yet".to_string(),
        LiveState::Starting => "activity: starting up".to_string(),
        LiveState::Paused => "activity: paused".to_string(),
        LiveState::Continuing => "activity: cooling down before the next continuation".to_string(),
        LiveState::Compacting => "activity: compacting context".to_string(),
        LiveState::RetryWait => format!("activity: waiting to retry ({})", wait_reason()),
        LiveState::Tool => {
            let mut tools: Vec<&crate::agent::worker_timeline::LiveSpan> = view
                .active
                .iter()
                .filter(|s| matches!(s.ph, Phase::Tool | Phase::Job))
                .collect();
            tools.sort_by_key(|s| std::cmp::Reverse(s.ms));
            let Some(top) = tools.first() else {
                return "activity: running a tool (which one not recorded)".to_string();
            };
            let name = top
                .tool
                .map_or("tool", crate::agent::worker_timeline::ToolKind::label);
            let extra = tools.len() - 1;
            let more = if extra > 0 {
                format!(" (+{extra} more)")
            } else {
                String::new()
            };
            format!("activity: running {name}{more}")
        }
        LiveState::Receiving => "activity: receiving the model response".to_string(),
        LiveState::Headers => match view.retry {
            Some(_) => format!("activity: waiting for response headers ({})", wait_reason()),
            None => "activity: waiting for response headers".to_string(),
        },
        LiveState::Local => "activity: working between model calls".to_string(),
        LiveState::NoData => "activity: unknown (no live record)".to_string(),
    };
    // A journal that never reached a terminal record: the state above was
    // derived from whatever was recorded and the run may have died before
    // it could be written. Say so instead of reading the state as current
    // (todo-0.19.1 #2: an unclosed or unrecorded end is not a failure).
    let terminal_recorded = lines.iter().any(|l| {
        matches!(
            l.k,
            crate::agent::worker_timeline::Kind::RunEnd
                | crate::agent::worker_timeline::Kind::ProcExit
        )
    });
    if terminal_recorded || view.state.is_terminal() {
        return text;
    }
    format!("{text} · end not recorded")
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

    // ── top summary (todo-0.19.1 #2) ────────────────────────────────
    // Two lines ahead of the wall-clock breakdown: plan progress and what
    // the worker is doing or waiting for. Request numbers, batches and
    // critical spans stay behind `detail`.
    out.push(line(
        Body,
        clip(&format!("  {}", steps_summary_line(dir)), width),
    ));
    let Some(s) = tl::summary(dir) else {
        out.push(line(Dim, "  no timeline recorded for this agent"));
        return out;
    };
    let legacy = s.data_quality == tl::DataQuality::Legacy;
    out.push(line(
        Body,
        clip(&format!("  {}", activity_summary_line(dir, legacy)), width),
    ));

    // ── legacy archive (design §1.4) ────────────────────────────────
    if legacy {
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
        &format!(
            "{state} · {procs} · data: {}",
            quality_label(s.data_quality)
        ),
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
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_sign_loss,
            clippy::cast_possible_truncation
        )]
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
    out.push(line(
        Dim,
        clip(&format!("  {}", "─".repeat(inner.saturating_sub(4))), width),
    ));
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
        clip(
            &format!(
                "  {:<label_w$}  {:>9}  100%   {verdict}",
                "total",
                phase_duration(s.elapsed_ms)
            ),
            width,
        ),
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
                    b.critical_id
                        .map_or_else(|| "—".to_string(), |id| format!("#{id}")),
                );
                out.push(line(Dim, clip(&text, width)));
            }
        }
    }

    // ── background jobs (not part of the wall clock) ────────────────
    if !s.jobs.is_empty() {
        out.push(line(Section, "background jobs (not in wall time)"));
        for job in &s.jobs {
            let name = job
                .job
                .map_or_else(|| "job".to_string(), |j| format!("j-{}", j.short()));
            let outcome = job.outcome.map_or("open", |o| match o {
                tl::Outcome::Ok => "ok",
                tl::Outcome::Error => "error",
                tl::Outcome::Cancelled => "cancelled",
                tl::Outcome::Timeout => "timeout",
                tl::Outcome::Interrupted => "interrupted",
            });
            let code = job
                .exit_code
                .map(|c| format!(" exit {c}"))
                .unwrap_or_default();
            let bytes = job
                .out_bytes
                .map(|b| format!(" · {b} B"))
                .unwrap_or_default();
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
            // Request number, try and batch are drill-down detail
            // (todo-0.19.1 #2): a scan should not read like a log line.
            if detail {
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
                    text.push_str(&format!(
                        " · {}",
                        match o {
                            tl::Outcome::Ok => "ok",
                            tl::Outcome::Error => "error",
                            tl::Outcome::Cancelled => "cancelled",
                            tl::Outcome::Timeout => "timeout",
                            tl::Outcome::Interrupted => "interrupted",
                        }
                    ));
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
                            if diag.is_empty() {
                                String::new()
                            } else {
                                format!(" · {diag}")
                            }
                        ),
                        width,
                    ),
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests;
