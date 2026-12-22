//! Thinking and tool calls outside the transcript.
//!
//! [`Panes`] are the two live panes above the input: dock-only views of
//! the running turn that go away when it ends. [`Trace`] is the
//! session-long record behind the right-side Trace panel
//! (`trace_view.rs`). Neither reaches scrollback or the session file.

use super::*;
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
    /// Pane rows included in the inline viewport's current height.
    pub(super) dock_rows: u16,
}

impl Panes {
    /// Drop the turn's content.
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
    clean_capped(s, TOOL_LINE_CHARS)
}

/// [`clean_line`] keeping at most `max` characters.
fn clean_capped(s: &str, max: usize) -> String {
    let s = s.rsplit('\r').find(|p| !p.is_empty()).unwrap_or("");
    let mut out = String::new();
    let mut chars = s.chars().take(max * 4);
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
        .take(max)
        .collect()
}

/// A full-dock view owns every row: no room for panes.
pub(super) fn dock_taken_over(app: &App) -> bool {
    dock_overlay_open(app)
        || app.account_editor.is_some()
        || app.backup_import.is_some()
        || app.profile_editor.is_some()
        || app.account_panel.is_some()
        || app.ask_user.is_some()
}

/// Bytes of text the session trace keeps; the oldest entries go first.
pub(super) const TRACE_CAP: usize = 4 * 1024 * 1024;
/// Bytes of output kept per traced call (the newest ones).
pub(super) const TRACE_OUTPUT_CAP: usize = 256 * 1024;
/// Characters kept per traced line.
const TRACE_LINE_CHARS: usize = 4000;

pub(super) struct TraceCall {
    /// Session-wide order, and the identity the view selects by.
    pub(super) seq: u64,
    /// Bumped on every change, for the view's wrap cache.
    pub(super) rev: u64,
    id: String,
    pub(super) leading: String,
    pub(super) body: String,
    /// `None` while unfinished; `(is_error, elapsed_ms)` once reported.
    pub(super) done: Option<(bool, u64)>,
    /// The turn ended before a result arrived.
    pub(super) interrupted: bool,
    pub(super) output: Vec<String>,
    /// Earlier output was dropped to fit [`TRACE_OUTPUT_CAP`].
    pub(super) cut: bool,
}

impl TraceCall {
    fn bytes(&self) -> usize {
        let output: usize = self.output.iter().map(|l| l.len() + 1).sum();
        self.id.len() + self.leading.len() + self.body.len() + output
    }
}

/// The thinking of one turn.
pub(super) struct ThinkTurn {
    pub(super) seq: u64,
    pub(super) rev: u64,
    pub(super) turn: u32,
    pub(super) text: String,
}

/// Every tool call and thought of the session, in memory only.
#[derive(Default)]
pub(super) struct Trace {
    pub(super) calls: VecDeque<TraceCall>,
    pub(super) thinks: VecDeque<ThinkTurn>,
    turn: u32,
    bytes: usize,
}

/// Process-unique, so a replaced trace (`/fork`, `/import`) never matches
/// what the view cached for the old one.
fn next_seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Command text made safe to draw, keeping its line breaks.
fn clean_block(s: &str) -> String {
    s.lines()
        .map(|l| clean_capped(l, TRACE_LINE_CHARS))
        .collect::<Vec<_>>()
        .join("\n")
}

impl Trace {
    /// The trace of a stored session (resume, fork, import). Thinking is
    /// never stored, so only the calls come back.
    pub(super) fn from_entries(entries: &[session::SessionEntry]) -> Self {
        let mut t = Self::default();
        for entry in entries {
            match entry {
                session::SessionEntry::Message { role, .. } if role == "user" => t.new_turn(),
                session::SessionEntry::ToolCall {
                    id,
                    tool_name,
                    arguments,
                    ..
                } => {
                    let (leading, body) = tool_call_bar_text(tool_name, arguments);
                    t.call(id, &leading, &body);
                }
                session::SessionEntry::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                    ..
                } => t.result(tool_call_id, content, *is_error, 0),
                _ => {}
            }
        }
        t.end_turn();
        t
    }

    /// A user prompt starts a turn.
    pub(super) fn new_turn(&mut self) {
        self.end_turn();
        self.turn += 1;
    }

    /// Calls still unfinished will never report.
    pub(super) fn end_turn(&mut self) {
        for c in self.calls.iter_mut() {
            if c.done.is_none() && !c.interrupted {
                c.interrupted = true;
                c.rev += 1;
            }
        }
    }

    pub(super) fn call(&mut self, id: &str, leading: &str, body: &str) {
        let call = TraceCall {
            seq: next_seq(),
            rev: 0,
            id: id.to_string(),
            leading: leading.to_string(),
            body: clean_block(body),
            done: None,
            interrupted: false,
            output: Vec::new(),
            cut: false,
        };
        self.bytes += call.bytes();
        self.calls.push_back(call);
        self.evict();
    }

    /// The newest unfinished call with `id` (ids can repeat in a session).
    fn open_call(&mut self, id: &str) -> Option<&mut TraceCall> {
        self.calls
            .iter_mut()
            .rev()
            .find(|c| c.id == id && c.done.is_none())
    }

    pub(super) fn rewrite(&mut self, id: &str, leading: &str, body: &str) {
        let body = clean_block(body);
        let Some(c) = self.open_call(id) else { return };
        let before = c.bytes();
        c.leading = leading.to_string();
        c.body = body;
        c.rev += 1;
        let after = c.bytes();
        self.bytes = self.bytes - before + after;
        self.evict();
    }

    pub(super) fn result(&mut self, id: &str, content: &str, is_error: bool, elapsed_ms: u64) {
        let mut kept = 0;
        let mut cut = false;
        let mut output = Vec::new();
        for line in content.trim_end().lines().rev() {
            let line = clean_capped(line, TRACE_LINE_CHARS);
            kept += line.len() + 1;
            if kept > TRACE_OUTPUT_CAP {
                cut = true;
                break;
            }
            output.push(line);
        }
        output.reverse();
        let Some(c) = self.open_call(id) else { return };
        let before = c.bytes();
        c.done = Some((is_error, elapsed_ms));
        c.interrupted = false;
        c.output = output;
        c.cut = cut;
        c.rev += 1;
        let after = c.bytes();
        self.bytes = self.bytes - before + after;
        self.evict();
    }

    /// Append a thinking delta to the current turn.
    pub(super) fn push_think(&mut self, text: &str, new_run: bool) {
        if self.thinks.back().is_none_or(|t| t.turn != self.turn) {
            self.thinks.push_back(ThinkTurn {
                seq: next_seq(),
                rev: 0,
                turn: self.turn,
                text: String::new(),
            });
        }
        let Some(t) = self.thinks.back_mut() else {
            return;
        };
        let before = t.text.len();
        if new_run && !t.text.is_empty() && !t.text.ends_with('\n') {
            t.text.push('\n');
        }
        for (i, part) in text.split('\n').enumerate() {
            if i > 0 {
                t.text.push('\n');
            }
            t.text.push_str(&agents_strip::sanitize(&expand_tabs(part)));
        }
        t.rev += 1;
        self.bytes = self.bytes - before + t.text.len();
        self.evict();
    }

    /// Drop the oldest entries until the text fits [`TRACE_CAP`]; a single
    /// oversized thought loses its beginning.
    fn evict(&mut self) {
        while self.bytes > TRACE_CAP && self.calls.len() + self.thinks.len() > 1 {
            let call = self.calls.front().map_or(u64::MAX, |c| c.seq);
            let think = self.thinks.front().map_or(u64::MAX, |t| t.seq);
            let freed = if call < think {
                self.calls.pop_front().map_or(0, |c| c.bytes())
            } else {
                self.thinks.pop_front().map_or(0, |t| t.text.len())
            };
            self.bytes -= freed;
        }
        if self.bytes > TRACE_CAP {
            if let Some(t) = self.thinks.front_mut() {
                let mut cut = (self.bytes - TRACE_CAP).min(t.text.len());
                while !t.text.is_char_boundary(cut) {
                    cut += 1;
                }
                t.text.drain(..cut);
                t.rev += 1;
                self.bytes -= cut;
            }
        }
    }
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
    let tools_open = tools == 1;
    let think_open = think == 1;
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

fn draw_header(buf: &mut Buffer, area: Rect, title: &str) {
    let mut text = format!("── {title} ");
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
    draw_header(buf, area, "thinking");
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
    draw_header(buf, area, "tools");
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
