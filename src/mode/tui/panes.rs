//! Thinking and tool calls outside the transcript.
//!
//! [`Panes`] keep the running turn's thinking for the dock's two-row
//! preview (`draw_preview`); the running tool comes from the pending
//! calls. Both go away when the turn ends. [`Trace`] is the session-long
//! record behind the right-side Trace panel (`trace_view.rs`). Neither
//! reaches scrollback or the session file.

use super::*;
use std::collections::VecDeque;

/// Bytes of thinking text kept (the newest ones).
pub(super) const THINK_CAP: usize = 4096;
/// Rows the dock preview may take: the latest thinking line and the
/// running tool.
pub(super) const PREVIEW_ROWS: u16 = 2;

#[derive(Default)]
pub(super) struct Panes {
    pub(super) think: String,
    /// Preview rows included in the inline viewport's current height.
    pub(super) dock_rows: u16,
}

impl Panes {
    /// Drop the turn's content.
    pub(super) fn clear(&mut self) {
        self.think = String::new();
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
}

/// [`clean_capped`] keeping at most `max` characters.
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
    /// Nothing recorded yet: no calls and no thinking this session.
    pub(super) fn is_empty(&self) -> bool {
        self.calls.is_empty() && self.thinks.is_empty()
    }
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

/// Rows the preview takes above the status row, for a `budget` of rows
/// the dock may grow by: one per source that has something to show.
/// Nothing while idle, under an overlay, or with no room.
pub(super) fn preview_rows(app: &App, budget: u16) -> u16 {
    if app.turn_started_at.is_none()
        || app.turn_was_cancelled
        || app.chat_withdrawn
        || app.trace_view.is_some()
        || dock_taken_over(app)
    {
        return 0;
    }
    let want =
        u16::from(!app.panes.think.trim().is_empty()) + u16::from(running_tool(app).is_some());
    want.min(PREVIEW_ROWS).min(budget)
}

/// The running call, if any: the newest pending bar.
pub(super) fn running_tool(app: &App) -> Option<&PendingBar> {
    app.pending_tool_calls.last().map(|(_, bar)| bar)
}

/// The newest non-empty think line, cut to `width` columns.
fn latest_think_line(app: &App, width: usize) -> Option<String> {
    let line = app
        .panes
        .think
        .trim_end()
        .rsplit('\n')
        .find(|l| !l.trim().is_empty())?;
    Some(fit_width(line.trim(), width))
}

/// The preview's rows: the latest thinking (grey italic) and, while a
/// tool runs, its name, argument and elapsed time. `rows` comes from
/// [`preview_rows`]; the think line goes first.
pub(super) fn draw_preview(buf: &mut Buffer, area: Rect, app: &App, now: std::time::Instant) {
    let rows = area.height.min(PREVIEW_ROWS);
    if rows == 0 {
        return;
    }
    let width = area.width as usize;
    let dim = Style::default().fg(Color::DarkGray);
    let think = latest_think_line(app, width.saturating_sub(2));
    let tool = running_tool(app);
    let mut y = area.y;
    let end = area.y + rows;
    if let Some(text) = think {
        if y < end {
            let line = Line::styled(format!("┊ {text}"), dim.add_modifier(Modifier::ITALIC));
            buf.set_line(area.x, y, &line, area.width);
            y += 1;
        }
    }
    if let Some(bar) = tool {
        if y < end {
            let secs = app
                .tool_started_at
                .map(|t| now.saturating_duration_since(t).as_secs())
                .unwrap_or(0);
            let body = bar.body.split_whitespace().collect::<Vec<_>>().join(" ");
            let head = format!(
                "┊ ▸ {}{} {secs}s",
                bar.leading.trim(),
                if body.is_empty() {
                    String::new()
                } else {
                    format!(" {body}")
                }
            );
            let line = Line::styled(
                fit_width(&head, width),
                Style::default().fg(Color::Indexed(245)),
            );
            buf.set_line(area.x, y, &line, area.width);
        }
    }
}
