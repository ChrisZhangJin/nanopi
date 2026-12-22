//! The two live panes above the input: the model's thinking and the
//! turn's tool calls. Both are dock-only views of the running turn:
//! nothing here reaches scrollback or the session file, and both go away
//! when the turn ends. Committed console lines cannot be retracted, so
//! detailed tool output lives here (and behind Ctrl+O) instead.

use super::*;
use crate::keys::ActionId;
use std::collections::VecDeque;

/// Content rows of an expanded pane. Fixed while the pane is up, so a
/// stream of deltas never resizes the dock.
pub(super) const PANE_ROWS: u16 = 5;
/// Bytes of thinking text kept (the newest ones).
pub(super) const THINK_CAP: usize = 4096;
/// Tool calls kept in the per-turn log.
pub(super) const TOOL_LOG_CAP: usize = 16;
/// Output lines kept per tool call.
pub(super) const TOOL_TAIL_LINES: usize = 20;
/// Characters kept per output line.
const TOOL_LINE_CHARS: usize = 400;

pub(super) struct ToolEntry {
    pub(super) id: String,
    pub(super) leading: String,
    pub(super) body: String,
    /// `None` while running; `(is_error, elapsed_ms)` once reported.
    pub(super) done: Option<(bool, u64)>,
    pub(super) tail: Vec<String>,
}

#[derive(Default)]
pub(super) struct Panes {
    pub(super) think: String,
    pub(super) tools: VecDeque<ToolEntry>,
    /// Collapse state: a user preference, kept across turns.
    pub(super) think_collapsed: bool,
    pub(super) tools_collapsed: bool,
    /// Pane rows included in the inline viewport's current height.
    pub(super) dock_rows: u16,
}

impl Panes {
    /// Drop the turn's content; the collapse preferences stay.
    pub(super) fn clear(&mut self) {
        self.think = String::new();
        self.tools.clear();
    }

    /// Append a thinking delta. `new_run` separates it from an earlier
    /// run of the same turn.
    pub(super) fn push_think(&mut self, text: &str, new_run: bool) {
        if new_run && !self.think.is_empty() && !self.think.ends_with('\n') {
            self.think.push('\n');
        }
        for (i, part) in text.split('\n').enumerate() {
            if i > 0 {
                self.think.push('\n');
            }
            self.think.push_str(&agents_strip::sanitize(part));
        }
        if self.think.len() > THINK_CAP {
            let mut cut = self.think.len() - THINK_CAP;
            while !self.think.is_char_boundary(cut) {
                cut += 1;
            }
            self.think.drain(..cut);
        }
    }

    pub(super) fn call(&mut self, id: &str, leading: &str, body: &str) {
        if self.tools.len() == TOOL_LOG_CAP {
            self.tools.pop_front();
        }
        self.tools.push_back(ToolEntry {
            id: id.to_string(),
            leading: leading.to_string(),
            body: body.to_string(),
            done: None,
            tail: Vec::new(),
        });
    }

    pub(super) fn rewrite(&mut self, id: &str, leading: &str, body: &str) {
        if let Some(e) = self.tools.iter_mut().find(|e| e.id == id) {
            e.leading = leading.to_string();
            e.body = body.to_string();
        }
    }

    /// Record a result and move its call to the bottom, where the
    /// newest output is (parallel calls finish in any order).
    pub(super) fn result(&mut self, id: &str, content: &str, is_error: bool, elapsed_ms: u64) {
        let Some(at) = self.tools.iter().position(|e| e.id == id) else {
            return;
        };
        let Some(mut e) = self.tools.remove(at) else {
            return;
        };
        e.done = Some((is_error, elapsed_ms));
        e.tail = content
            .trim_end()
            .lines()
            .rev()
            .take(TOOL_TAIL_LINES)
            .map(clean_line)
            .collect();
        e.tail.reverse();
        self.tools.push_back(e);
    }
}

/// One line of tool output made safe to draw: the last `\r` frame of a
/// progress line, without ANSI sequences, controls or bidi overrides.
pub(super) fn clean_line(s: &str) -> String {
    let s = s.rsplit('\r').find(|p| !p.is_empty()).unwrap_or("");
    let mut out = String::new();
    let mut chars = s.chars().take(TOOL_LINE_CHARS * 4);
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // CSI ends at its final byte, OSC at BEL or ST.
            Some('[') => {
                chars.find(|c| ('@'..='~').contains(c));
            }
            Some(']') => {
                if chars.find(|c| matches!(c, '\u{7}' | '\u{1b}')) == Some('\u{1b}') {
                    chars.next();
                }
            }
            _ => {}
        }
    }
    agents_strip::sanitize(&expand_tabs(&out))
        .chars()
        .take(TOOL_LINE_CHARS)
        .collect()
}

/// A full-dock view owns every row: no room for panes.
fn dock_taken_over(app: &App) -> bool {
    dock_overlay_open(app)
        || app.account_editor.is_some()
        || app.backup_import.is_some()
        || app.profile_editor.is_some()
        || app.account_panel.is_some()
        || app.ask_user.is_some()
}

/// Total rows (header included) of the think and tools panes, given the
/// `budget` of rows the dock may grow by. Headers come first (tools
/// before think), then content rows are shared by the expanded panes.
pub(super) fn pane_heights(app: &App, budget: u16) -> (u16, u16) {
    if app.turn_started_at.is_none()
        || app.turn_was_cancelled
        || app.chat_withdrawn
        || dock_taken_over(app)
    {
        return (0, 0);
    }
    let tools = u16::from(!app.panes.tools.is_empty() && budget >= 1);
    let think = u16::from(!app.panes.think.trim().is_empty() && budget > tools);
    let rest = budget.saturating_sub(tools + think);
    let tools_open = tools == 1 && !app.panes.tools_collapsed;
    let think_open = think == 1 && !app.panes.think_collapsed;
    let tools_rows = if !tools_open {
        0
    } else if think_open {
        (rest - rest / 2).min(PANE_ROWS)
    } else {
        rest.min(PANE_ROWS)
    };
    let think_rows = if think_open {
        (rest - tools_rows).min(PANE_ROWS)
    } else {
        0
    };
    (think + think_rows, tools + tools_rows)
}

/// The last `rows` screen rows of `lines` (given newest first), wrapped
/// to `width`, in reading order.
fn tail_rows(
    lines: impl Iterator<Item = Line<'static>>,
    width: usize,
    rows: usize,
) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    for line in lines {
        if out.len() >= rows {
            break;
        }
        let wrapped = wrap_scrollback(&line, width, Style::default());
        out.extend(
            wrapped
                .into_iter()
                .rev()
                .map(|row| Line::from(row.into_iter().map(|(span, _)| span).collect::<Vec<_>>())),
        );
    }
    out.truncate(rows);
    out.reverse();
    out
}

fn draw_header(buf: &mut Buffer, area: Rect, app: &App, title: &str, action: ActionId) {
    let collapsed = match action {
        ActionId::ToggleThinkPane => app.panes.think_collapsed,
        _ => app.panes.tools_collapsed,
    };
    let (mark, verb) = if collapsed {
        ("▸", "expand")
    } else {
        ("▾", "collapse")
    };
    let hint = app
        .bindings
        .get(action)
        .map(|k| format!(" · {k} to {verb}"))
        .unwrap_or_default();
    let mut text = format!("── {mark} {title}{hint} ");
    let used = agents_strip::display_width(&text);
    text.push_str(&"─".repeat((area.width as usize).saturating_sub(used)));
    buf.set_line(
        area.x,
        area.y,
        &Line::styled(
            fit_width(&text, area.width as usize),
            Style::default().fg(SECTION),
        ),
        area.width,
    );
}

fn draw_body(buf: &mut Buffer, area: Rect, lines: impl Iterator<Item = Line<'static>>) {
    let rows = area.height.saturating_sub(1);
    let shown = tail_rows(lines, area.width as usize, rows as usize);
    for (y, line) in (area.y + 1..).zip(shown) {
        buf.set_line(area.x, y, &line, area.width);
    }
}

pub(super) fn draw_think_pane(buf: &mut Buffer, area: Rect, app: &App) {
    if area.height == 0 {
        return;
    }
    draw_header(buf, area, app, "thinking", ActionId::ToggleThinkPane);
    let style = Style::default()
        .fg(Color::DarkGray)
        .add_modifier(Modifier::ITALIC);
    draw_body(
        buf,
        area,
        app.panes
            .think
            .trim_end()
            .rsplit('\n')
            .map(|l| Line::styled(l.to_string(), style)),
    );
}

pub(super) fn draw_tools_pane(buf: &mut Buffer, area: Rect, app: &App) {
    if area.height == 0 {
        return;
    }
    draw_header(buf, area, app, "tools", ActionId::ToggleToolsPane);
    let width = area.width as usize;
    let dim = Style::default().fg(Color::Gray);
    let lines = app.panes.tools.iter().rev().flat_map(|e| {
        let outcome = match e.done {
            None => ToolOutcome::Running,
            Some((is_error, elapsed_ms)) => ToolOutcome::Done {
                is_error,
                elapsed_ms,
                reason: "",
            },
        };
        e.tail
            .iter()
            .rev()
            .map(move |l| Line::styled(format!("  {l}"), dim))
            .chain(std::iter::once(tool_summary_line(
                &e.leading, &e.body, outcome, width,
            )))
    });
    draw_body(buf, area, lines);
}
