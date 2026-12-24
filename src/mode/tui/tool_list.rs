//! `/tools`: a grouped one-line-per-tool inventory, and `/tools <name>`
//! with one tool's full details. Pure: returns lines for scrollback.

use crate::agent::context::ToolSpec;
use crate::mode::agents_strip::{clip_ellipsis, display_safe, display_width, sanitize};
use crate::mode::ask_user::wrap_plain;
use crate::mode::theme::SECTION;
use crate::mode::tui::*;
use crate::tool::ToolSource;

type Entry = (ToolSpec, ToolSource);

/// Built-in groups in print order. A built-in named in none of them is
/// listed under "other", so a new tool cannot drop out of the inventory.
const GROUPS: &[(&str, &[&str])] = &[
    (
        "files",
        &["read", "write", "edit", "apply_patch", "ls", "find", "grep"],
    ),
    (
        "shell and jobs",
        &[
            "bash",
            "job_start",
            "job_output",
            "job_wait",
            "job_cancel",
            "job_list",
        ],
    ),
    (
        "agents",
        &[
            "agent",
            "list_agents",
            "stop_agent",
            "send_message",
            "pause_agent",
            "resume_agent",
            "agent_transfer",
            "step_done",
        ],
    ),
    (
        "memory and session",
        &["memory_search", "remember", "forget", "session_recall"],
    ),
];
const OTHER: &str = "other";
const NAME_COLUMN: usize = 20;

fn heading() -> Style {
    Style::default().fg(SECTION).add_modifier(Modifier::BOLD)
}

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

/// The source tag of a tool that is not built in.
fn source_tag(source: &ToolSource) -> Option<String> {
    match source {
        ToolSource::Builtin => None,
        ToolSource::Plugin { name, .. } => Some(format!("[plugin:{}]", sanitize(name))),
        ToolSource::Mcp { server, .. } => Some(format!("[mcp:{}]", sanitize(server))),
    }
}

/// The plugin path, or the MCP command line / masked URL.
fn origin(source: &ToolSource) -> Option<String> {
    let raw = match source {
        ToolSource::Builtin => return None,
        ToolSource::Plugin { path, .. } => path,
        ToolSource::Mcp { endpoint, .. } => endpoint,
    };
    // Every part stays visible: this is what the user is running.
    Some(sanitize(&raw.replace(['\n', '\r'], " ")))
}

/// The first sentence of a description's first non-blank line.
fn summary(description: &str) -> String {
    let line = description
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default();
    let line = display_safe(line);
    let end = line
        .char_indices()
        .find(|&(i, c)| match c {
            '。' => true,
            '.' => {
                let before = &line[..i];
                let after = &line[i + 1..];
                (after.is_empty() || after.starts_with(' '))
                    && !["e.g", "i.e", "vs"].iter().any(|a| before.ends_with(a))
            }
            _ => false,
        })
        .map_or(line.len(), |(i, _)| i);
    line[..end].to_string()
}

/// One row of styled segments, cut to `width` display columns as a whole.
fn fitted(segments: Vec<(String, Style)>, width: usize) -> Line<'static> {
    let total: usize = segments.iter().map(|(s, _)| display_width(s)).sum();
    let mut left = width;
    let mut spans = Vec::new();
    for (text, style) in segments {
        if total > width && display_width(&text) >= left {
            // This segment reaches the edge: end it in an ellipsis.
            let cut = clip_ellipsis(&format!("{text}…"), left);
            spans.push(Span::styled(cut, style));
            break;
        }
        left = left.saturating_sub(display_width(&text));
        spans.push(Span::styled(text, style));
    }
    Line::from(spans)
}

/// `text` wrapped under `indent` columns of indent.
fn wrapped(text: &str, indent: usize, width: usize, style: Style) -> Vec<Line<'static>> {
    let indent = indent.min(width / 2);
    wrap_plain(text, width.saturating_sub(indent))
        .into_iter()
        .map(|row| Line::from(Span::styled(format!("{}{row}", " ".repeat(indent)), style)))
        .collect()
}

/// The usable width: the last column stays free.
fn usable(width: usize) -> usize {
    width.saturating_sub(1).max(1)
}

/// The `/tools` inventory.
pub(super) fn inventory_lines(entries: &[Entry], width: usize) -> Vec<Line<'static>> {
    let width = usable(width);
    let plugins = entries
        .iter()
        .filter(|(_, s)| matches!(s, ToolSource::Plugin { .. }))
        .count();
    let mcp = entries
        .iter()
        .filter(|(_, s)| matches!(s, ToolSource::Mcp { .. }))
        .count();
    // Silent about MCP when none is configured: it is opt-in.
    let mcp = if mcp > 0 {
        format!(", {mcp} from MCP")
    } else {
        String::new()
    };
    let mut lines = vec![
        fitted(
            vec![(
                format!(
                    "Callable tools ({}, {plugins} from plugins{mcp})",
                    entries.len()
                ),
                heading(),
            )],
            width,
        ),
        fitted(vec![("  /tools <name> for details".into(), dim())], width),
    ];

    let pad = entries
        .iter()
        .map(|(spec, _)| display_width(&sanitize(&spec.name)))
        .max()
        .unwrap_or(0)
        .min(NAME_COLUMN);
    let row = |(spec, source): &Entry| {
        let name = sanitize(&spec.name);
        let gap = pad.saturating_sub(display_width(&name)) + 1;
        let mut segments = vec![(
            format!("  {name}{}", " ".repeat(gap)),
            Style::default().fg(Color::Cyan),
        )];
        if let Some(tag) = source_tag(source) {
            segments.push((format!("{tag} "), dim()));
        }
        segments.push((summary(&spec.description), Style::default().fg(Color::Gray)));
        fitted(segments, width)
    };

    let group_of = |name: &str| {
        GROUPS
            .iter()
            .find(|(_, names)| names.contains(&name))
            .map_or(OTHER, |(group, _)| group)
    };
    for group in GROUPS.iter().map(|(g, _)| *g).chain([OTHER]) {
        let members: Vec<_> = entries
            .iter()
            .filter(|(spec, source)| {
                *source == ToolSource::Builtin && group_of(&spec.name) == group
            })
            .collect();
        if members.is_empty() {
            continue;
        }
        lines.push(fitted(vec![(group.to_string(), heading())], width));
        lines.extend(members.into_iter().map(row));
    }

    let external: Vec<_> = entries
        .iter()
        .filter(|(_, source)| *source != ToolSource::Builtin)
        .collect();
    if !external.is_empty() {
        lines.push(fitted(
            vec![("plugin and MCP tools".into(), heading())],
            width,
        ));
        for entry in external {
            lines.push(row(entry));
            if let Some(origin) = origin(&entry.1) {
                lines.extend(wrapped(
                    &origin,
                    6,
                    width,
                    dim().add_modifier(Modifier::DIM),
                ));
            }
        }
    }
    if plugins == 0 {
        lines.extend(wrapped(
            "No plugin tools. Declare [[extensions]] in config.toml \
             (needs a build with --features wasm).",
            2,
            width,
            dim(),
        ));
    }
    lines
}

/// `/tools <name>`: everything about one tool, or an error with the
/// closest name.
pub(super) fn detail_lines(entries: &[Entry], name: &str, width: usize) -> Vec<Line<'static>> {
    let width = usable(width);
    let Some((spec, source)) = entries.iter().find(|(spec, _)| spec.name == name) else {
        let known: Vec<&str> = entries.iter().map(|(spec, _)| spec.name.as_str()).collect();
        let red = Style::default().fg(Color::Red);
        let mut lines = wrapped(&format!("Unknown tool: {}", sanitize(name)), 0, width, red);
        if let Some(close) = closest_command(name, &known) {
            let hint = format!("Did you mean /tools {}?", sanitize(&close));
            lines.extend(wrapped(&hint, 2, width, dim()));
        }
        lines.extend(wrapped("Type /tools to list them.", 2, width, dim()));
        return lines;
    };

    let gray = Style::default().fg(Color::Gray);
    let tag = source_tag(source).unwrap_or_else(|| "[builtin]".into());
    let mut lines = wrapped(
        &format!("{} {tag}", sanitize(&spec.name)),
        0,
        width,
        heading(),
    );
    if let Some(origin) = origin(source) {
        lines.extend(wrapped(&format!("origin: {origin}"), 2, width, dim()));
    }
    let clean = |text: &str| text.lines().map(sanitize).collect::<Vec<_>>().join("\n");
    lines.extend(wrapped(&clean(&spec.description), 2, width, gray));

    let properties = spec.parameters["properties"]
        .as_object()
        .filter(|p| !p.is_empty());
    let Some(properties) = properties else {
        lines.extend(wrapped("No parameters.", 0, width, dim()));
        return lines;
    };
    lines.extend(wrapped("Parameters", 0, width, heading()));
    let required = spec.parameters["required"].as_array();
    for (key, schema) in properties {
        let kind = match &schema["type"] {
            serde_json::Value::String(kind) => kind.clone(),
            serde_json::Value::Array(kinds) => kinds
                .iter()
                .filter_map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join("|"),
            _ => "any".into(),
        };
        let need = if required.is_some_and(|r| r.iter().any(|v| v == key.as_str())) {
            "required"
        } else {
            "optional"
        };
        lines.extend(wrapped(
            &sanitize(&format!("{key} ({kind}, {need})")),
            2,
            width,
            Style::default().fg(Color::Cyan),
        ));
        if let Some(text) = schema["description"].as_str() {
            lines.extend(wrapped(&clean(text), 6, width, gray));
        }
    }
    lines
}

/// Palette rows for `/tools <partial>`, with the text they complete.
pub(super) fn name_candidates(
    line: &str,
    entries: &[Entry],
) -> Option<(String, Vec<MenuItem<SlashCmd>>)> {
    let partial = line.strip_prefix("/tools ")?.trim_start();
    if partial.contains(char::is_whitespace) {
        return None;
    }
    let items: Vec<_> = entries
        .iter()
        .filter(|(spec, _)| spec.name.starts_with(partial))
        .map(|(spec, _)| {
            MenuItem::new(
                sanitize(&spec.name),
                clip_ellipsis(&summary(&spec.description), 80),
                SlashCmd::ListTools,
            )
        })
        .collect();
    (!items.is_empty()).then(|| ("/tools ".into(), items))
}

#[cfg(test)]
mod tests;
