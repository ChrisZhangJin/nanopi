//! The text of `/mcp`: one pure function from plain data to lines.
//!
//! The TUI only styles and prints what [`report`] returns, so every state
//! the command can show is testable without a terminal, a manager that
//! connects, or a clock. Nothing here can block or touch the network: the
//! input is a snapshot ([`ServerStatus`] rows) the manager already holds.
//!
//! **What may appear.** Server names, the transport, the endpoint exactly
//! as [`manager::endpoint_of`](crate::mcp::manager::endpoint_of) masked
//! it, tool names and a reason. Never an `env` value, never a header
//! name or value, never what a `${VAR}` expands to: the rows do not carry
//! them, so no rendering mistake here can print one.
//!
//! **Tool names are listed the same way in every mode** (the first
//! [`TOOLS_SHOWN`], then "… N more"), because "which tool do I ask for"
//! is the question the list answers and it is the same in solo mode and
//! in orchestrator mode. Orchestrator mode adds one line saying who uses
//! them.

use std::path::Path;

use crate::mcp::manager::{ServerState, ServerStatus};

/// How many tool names a server's row lists before "… N more". `/tools`
/// has the complete inventory with descriptions.
pub const TOOLS_SHOWN: usize = 8;

/// One line of output, tagged so the TUI can colour it without parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    /// The title.
    Heading(String),
    /// A single sentence of context, dim.
    Note(String),
    /// Something wrong with the file as a whole; stands out.
    Warn(String),
    /// A server's row. `summary` is everything after the state badge.
    Row {
        name: String,
        state: ServerState,
        summary: String,
    },
    /// Indented under a row: endpoint or tool names, dim.
    Detail(String),
    /// Indented under a row: why it is not working.
    Reason {
        state: ServerState,
        text: String,
    },
    Blank,
}

impl Line {
    /// The line as plain text, for tests and non-terminal output.
    pub fn plain(&self) -> String {
        match self {
            Line::Heading(t) | Line::Note(t) | Line::Warn(t) => t.clone(),
            Line::Row {
                name,
                state,
                summary,
            } => format!("  {name} [{}] {summary}", state.label())
                .trim_end()
                .to_string(),
            Line::Detail(t) => format!("      {t}"),
            Line::Reason { text, .. } => format!("      {text}"),
            Line::Blank => String::new(),
        }
    }
}

/// Everything `/mcp` needs, as plain data.
pub struct Input<'a> {
    pub rows: &'a [ServerStatus],
    /// File-level problems from `mcp.json` (malformed, unreadable, a
    /// repeated name), each already carrying its path.
    pub config_notes: &'a [String],
    /// Why this session did not read `mcp.json` at all, if it did not.
    pub disabled: Option<&'a str>,
    /// Where `mcp.json` goes, for the not-configured hint.
    pub config_path: Option<&'a Path>,
    /// Orchestrator mode is on: the main agent does not call these tools.
    pub orchestrator: bool,
    /// Terminal width in columns, or 0 for "do not wrap". Lines indented
    /// under a row are wrapped here, with the indent repeated: the
    /// transcript's own wrapping would drop it and make a long tool list
    /// or reason read as if it belonged to the next row.
    pub width: usize,
}

/// Render the report. Never empty.
pub fn report(input: &Input<'_>) -> Vec<Line> {
    let mut out = Vec::new();

    if let Some(reason) = input.disabled {
        out.push(Line::Heading("MCP is off in this session".to_string()));
        push_wrapped(&mut out, input.width, &format!("{reason}."), Line::Note);
        out.push(Line::Blank);
        return out;
    }

    if input.rows.is_empty() {
        if input.config_notes.is_empty() {
            out.push(Line::Heading("No MCP servers configured".to_string()));
            let target = input
                .config_path
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<nanopi home>/mcp.json".to_string());
            push_wrapped(
                &mut out,
                input.width,
                &format!(
                    "Add an \"mcpServers\" object to {target} and restart nanopi \
                     (it is read once, at startup). See docs/mcp.md."
                ),
                Line::Note,
            );
        } else {
            out.push(Line::Heading("No MCP servers are active".to_string()));
            for note in input.config_notes {
                push_wrapped(
                    &mut out,
                    input.width,
                    &format!("mcp.json: {}", one_line(note)),
                    Line::Warn,
                );
            }
        }
        out.push(Line::Blank);
        return out;
    }

    out.push(Line::Heading(format!(
        "MCP servers ({})",
        summary_counts(input.rows)
    )));
    if input.orchestrator {
        push_wrapped(
            &mut out,
            input.width,
            "Orchestrator mode: these tools are used by the agents you dispatch, \
             not by the main agent itself.",
            Line::Note,
        );
    }
    for note in input.config_notes {
        push_wrapped(
            &mut out,
            input.width,
            &format!("mcp.json: {}", one_line(note)),
            Line::Warn,
        );
    }

    let width = input
        .rows
        .iter()
        .map(|r| r.name.chars().count())
        .max()
        .unwrap_or(0)
        .min(24);
    for row in input.rows {
        out.push(Line::Row {
            name: format!("{:<width$}", row.name),
            state: row.state,
            summary: row_summary(row),
        });
        if !row.endpoint.is_empty() {
            out.push(Line::Detail(row.endpoint.clone()));
        }
        if let Some(text) = tools_line(row) {
            for piece in wrap(&text, input.width) {
                out.push(Line::Detail(piece));
            }
        }
        // A connected server carries a reason only when something is
        // wrong (its tool list could not be read); say so rather than
        // show a green row that is quietly empty.
        if let Some(reason) = &row.reason_full {
            let text = match row.state {
                ServerState::Connected => format!("note: {reason}"),
                _ => reason.clone(),
            };
            for piece in wrap(&text, input.width) {
                out.push(Line::Reason {
                    state: row.state,
                    text: piece,
                });
            }
        }
    }
    out.push(Line::Blank);
    out
}

/// "4: 1 connected, 1 failed, 2 skipped" — only the states present.
fn summary_counts(rows: &[ServerStatus]) -> String {
    let count = |s: ServerState| rows.iter().filter(|r| r.state == s).count();
    let mut parts = Vec::new();
    for state in [
        ServerState::Connected,
        ServerState::Connecting,
        ServerState::Failed,
        ServerState::Skipped,
    ] {
        let n = count(state);
        if n > 0 {
            parts.push(format!("{n} {}", state.label()));
        }
    }
    format!("{}: {}", rows.len(), parts.join(", "))
}

/// What follows the state badge: transport and tool count.
fn row_summary(row: &ServerStatus) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(t) = row.transport {
        parts.push(t.label().to_string());
    }
    if row.state == ServerState::Connected {
        parts.push(match row.tool_count {
            1 => "1 tool".to_string(),
            n => format!("{n} tools"),
        });
    }
    parts.join(" · ")
}

/// The tool-name line: the first [`TOOLS_SHOWN`] registered names, then
/// "… N more". Only for a server that has tools.
fn tools_line(row: &ServerStatus) -> Option<String> {
    if row.tool_names.is_empty() {
        return None;
    }
    let shown = row
        .tool_names
        .iter()
        .take(TOOLS_SHOWN)
        .cloned()
        .collect::<Vec<_>>();
    let more = row.tool_names.len().saturating_sub(shown.len());
    let mut line = shown.join(", ");
    if more > 0 {
        line.push_str(&format!(", … {more} more"));
    }
    Some(line)
}

/// Columns an indented line starts at (`Line::plain`'s six spaces).
const INDENT: usize = 6;

/// A sentence under the heading: indented two columns, and four on
/// continuation lines so a wrapped note does not read as a new row.
fn push_wrapped(out: &mut Vec<Line>, width: usize, text: &str, make: fn(String) -> Line) {
    for (i, piece) in wrap_at(text, width, 4).into_iter().enumerate() {
        out.push(make(format!(
            "{}{piece}",
            if i == 0 { "  " } else { "    " }
        )));
    }
}

/// [`wrap_at`] for lines indented under a row.
fn wrap(text: &str, width: usize) -> Vec<String> {
    wrap_at(text, width, INDENT)
}

/// Break `text` at spaces so each piece fits beside `indent` columns of
/// indent in a terminal `width` columns wide. A word longer than the
/// room keeps a line to itself (the terminal wraps it) rather than being
/// cut: a tool name or a path must stay copyable. `width == 0` means no
/// wrapping.
fn wrap_at(text: &str, width: usize, indent: usize) -> Vec<String> {
    if width == 0 {
        return vec![text.to_string()];
    }
    // Leave the last column free: a line that exactly fills the row
    // makes some terminals wrap early.
    let room = width.saturating_sub(indent + 1).max(20);
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in text.split(' ').filter(|w| !w.is_empty()) {
        let need = if cur.is_empty() {
            0
        } else {
            cur.chars().count() + 1
        };
        if !cur.is_empty() && need + word.chars().count() > room {
            out.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    if !cur.is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

/// A note is one line even if a diagnostic grew a newline, so the
/// transcript layout never depends on what an error message contained.
fn one_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_string()
}

#[cfg(test)]
mod tests;
