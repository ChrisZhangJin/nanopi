//! The Trace panel: the right column of the agent panel's split, showing
//! the session's tool calls (`Tools`) and thinking by turn (`Think`).
//! It only reads [`Trace`]; nothing here reaches scrollback or disk.

use super::*;
use crate::mode::agent_panel::{self as ap, Focus, Scroll};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// Below this width there is no room for two columns: the side with the
/// keyboard takes the whole screen.
pub(super) const TRACE_SPLIT_MIN: u16 = 80;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum TraceTab {
    #[default]
    Tools,
    Think,
}

/// Wrapped rows of one entry, valid for one `(rev, width)`.
type Cached = (u64, usize, Rc<Vec<Line<'static>>>);

#[derive(Default)]
pub(super) struct TraceView {
    pub(super) tab: TraceTab,
    /// `seq` of the selected call; `None` follows the newest.
    selected: Option<u64>,
    expanded: HashSet<u64>,
    tools_scroll: Scroll,
    think_scroll: Scroll,
    /// Bring the selected call into view on the next draw.
    reveal: Cell<bool>,
    cache: RefCell<HashMap<u64, Cached>>,
}

impl TraceView {
    pub(super) fn switch_tab(&mut self) {
        self.tab = match self.tab {
            TraceTab::Tools => TraceTab::Think,
            TraceTab::Think => TraceTab::Tools,
        };
    }

    pub(super) fn scroll_mut(&mut self) -> &mut Scroll {
        match self.tab {
            TraceTab::Tools => &mut self.tools_scroll,
            TraceTab::Think => &mut self.think_scroll,
        }
    }

    /// Position of the selected call. A selection that was evicted falls
    /// back to the oldest call still kept.
    fn selected_at(&self, trace: &Trace) -> Option<usize> {
        let last = trace.calls.len().checked_sub(1)?;
        Some(match self.selected {
            None => last,
            Some(seq) => trace.calls.iter().position(|c| c.seq == seq).unwrap_or(0),
        })
    }

    /// Move the selection to the older (`delta < 0`) or newer call.
    pub(super) fn select(&mut self, trace: &Trace, delta: i32) {
        let Some(at) = self.selected_at(trace) else {
            return;
        };
        let last = trace.calls.len() - 1;
        let next = (at as i64 + i64::from(delta)).clamp(0, last as i64) as usize;
        self.selected = (next != last).then(|| trace.calls[next].seq);
        self.reveal.set(true);
    }

    /// ↑ (`rows > 0`) / ↓: select on `Tools`, scroll on `Think`.
    pub(super) fn lines(&mut self, trace: &Trace, rows: i32) {
        match self.tab {
            TraceTab::Tools => self.select(trace, -rows),
            TraceTab::Think => self.think_scroll.by(rows),
        }
    }

    pub(super) fn home(&mut self, trace: &Trace) {
        match self.tab {
            TraceTab::Tools => {
                self.selected = trace.calls.front().map(|c| c.seq);
                self.tools_scroll.to_top();
            }
            TraceTab::Think => self.think_scroll.to_top(),
        }
    }

    pub(super) fn end(&mut self) {
        if self.tab == TraceTab::Tools {
            self.selected = None;
        }
        self.scroll_mut().to_bottom();
    }

    /// Show / hide the selected call's command and output.
    pub(super) fn toggle_expand(&mut self, trace: &Trace) {
        if self.tab != TraceTab::Tools {
            return;
        }
        let Some(at) = self.selected_at(trace) else {
            return;
        };
        let seq = trace.calls[at].seq;
        // Expanding pins the selection, so a new call does not take it.
        self.selected = Some(seq);
        if !self.expanded.remove(&seq) {
            self.expanded.insert(seq);
        }
        self.reveal.set(true);
    }

    fn cached(
        &self,
        seq: u64,
        rev: u64,
        width: usize,
        build: impl FnOnce() -> Vec<Line<'static>>,
    ) -> Rc<Vec<Line<'static>>> {
        if let Some((r, w, rows)) = self.cache.borrow().get(&seq) {
            if *r == rev && *w == width {
                return rows.clone();
            }
        }
        let rows: Rc<Vec<Line<'static>>> = Rc::new(
            build()
                .iter()
                .flat_map(|l| wrap_scrollback(l, width, Style::default()))
                .map(|row| Line::from(row.into_iter().map(|(span, _)| span).collect::<Vec<_>>()))
                .collect(),
        );
        self.cache
            .borrow_mut()
            .insert(seq, (rev, width, rows.clone()));
        rows
    }

    /// The rows of the current tab, as blocks, plus the row of the
    /// selected call.
    fn blocks(
        &self,
        trace: &Trace,
        width: usize,
    ) -> (Vec<Rc<Vec<Line<'static>>>>, Option<(usize, bool)>) {
        // Forget the wrapped rows of evicted entries.
        let oldest = trace
            .calls
            .front()
            .map_or(u64::MAX, |c| c.seq)
            .min(trace.thinks.front().map_or(u64::MAX, |t| t.seq));
        self.cache.borrow_mut().retain(|seq, _| *seq >= oldest);
        let mut blocks = Vec::new();
        let mut selected_row = None;
        match self.tab {
            TraceTab::Tools => {
                let selected = self.selected_at(trace);
                let mut row = 0;
                for (i, c) in trace.calls.iter().enumerate() {
                    let outcome = match c.done {
                        Some((is_error, elapsed_ms)) => ToolOutcome::Done {
                            is_error,
                            elapsed_ms,
                            reason: "",
                        },
                        None if c.interrupted => ToolOutcome::Interrupted,
                        None => ToolOutcome::Running,
                    };
                    let body = c.body.lines().next().unwrap_or("");
                    let mut line = tool_summary_line(&c.leading, body, outcome, width);
                    if selected == Some(i) {
                        selected_row = Some((row, self.expanded.contains(&c.seq)));
                        for span in &mut line.spans {
                            span.style = span.style.add_modifier(Modifier::REVERSED);
                        }
                    }
                    blocks.push(Rc::new(vec![line]));
                    row += 1;
                    if self.expanded.contains(&c.seq) {
                        let rows = self.cached(c.seq, c.rev, width, || call_detail(c));
                        row += rows.len();
                        blocks.push(rows);
                    }
                }
            }
            TraceTab::Think => {
                for t in &trace.thinks {
                    blocks.push(self.cached(t.seq, t.rev, width, || think_block(t)));
                }
            }
        }
        (blocks, selected_row)
    }
}

fn call_detail(c: &TraceCall) -> Vec<Line<'static>> {
    let command = Style::default().fg(Color::White);
    let dim = Style::default().fg(Color::Gray);
    let mut out: Vec<Line<'static>> = c
        .body
        .lines()
        .map(|l| Line::styled(format!("  {l}"), command))
        .collect();
    if c.cut {
        out.push(Line::styled("  … earlier output not kept", dim));
    }
    out.extend(
        c.output
            .iter()
            .map(|l| Line::styled(format!("  │ {l}"), dim)),
    );
    if c.output.is_empty() {
        out.push(Line::styled("  (no output)", dim));
    }
    out
}

fn think_block(t: &ThinkTurn) -> Vec<Line<'static>> {
    let style = Style::default()
        .fg(Color::Gray)
        .add_modifier(Modifier::ITALIC);
    std::iter::once(Line::styled(
        format!("── turn {} ──", t.turn),
        Style::default().fg(SECTION),
    ))
    .chain(
        t.text
            .trim_end()
            .split('\n')
            .map(|l| Line::styled(l.to_string(), style)),
    )
    .collect()
}

/// Draw the panel into `area` (border included).
pub(super) fn draw_trace_panel(buf: &mut Buffer, area: Rect, app: &App) {
    let Some(view) = app.trace_view.as_ref() else {
        return;
    };
    let focused = app.agent_focus == Focus::Panel;
    let key = focus_key_label(app);
    let toggle = app
        .bindings
        .get(crate::keys::ActionId::ToggleTracePanel)
        .map_or_else(|| "(unbound)".to_string(), |s| s.to_string());
    let scroll = match view.tab {
        TraceTab::Tools => &view.tools_scroll,
        TraceTab::Think => &view.think_scroll,
    };
    let hint = if !focused {
        format!(" {key} focus panel · {toggle} close ")
    } else {
        let keys = match view.tab {
            TraceTab::Tools => "↑↓ select · Enter expand",
            TraceTab::Think => "↑↓ scroll",
        };
        format!(" Tab page · {keys} · PgUp/PgDn · Home/End · {key} console · Esc {toggle} close ")
    };
    let border = if focused {
        Color::Cyan
    } else {
        Color::DarkGray
    };
    let inner = ap::draw_frame(buf, area, focused, border, " Trace ", hint);
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    let current = usize::from(view.tab == TraceTab::Think);
    let bar = ap::tab_bar(
        &[("Tools", "T"), ("Think", "K")],
        current,
        inner.width as usize,
    );
    buf.set_line(inner.x, inner.y, &Line::from(bar), inner.width);
    let body = Rect {
        y: inner.y + 1,
        height: inner.height - 1,
        ..inner
    };
    let height = body.height as usize;
    if height == 0 {
        return;
    }
    let (blocks, selected_row) = view.blocks(&app.trace, body.width as usize);
    let total: usize = blocks.iter().map(|b| b.len()).sum();
    if total == 0 {
        let what = match view.tab {
            TraceTab::Tools => "(no tool calls yet)",
            TraceTab::Think => "(no thinking yet)",
        };
        buf.set_line(
            body.x,
            body.y,
            &Line::styled(what, Style::default().fg(Color::DarkGray)),
            body.width,
        );
        return;
    }
    if view.tab == TraceTab::Tools && view.reveal.take() {
        if let Some((row, expanded)) = selected_row {
            // An expanded call starts at the top, its output below it.
            let (top, _) = scroll.window(total, height);
            let top = if expanded {
                row
            } else {
                top.min(row).max((row + 1).saturating_sub(height))
            };
            scroll.set_top(top, total, height);
        }
    }
    let (top, bottom) = scroll.window(total, height);
    let rows = blocks
        .iter()
        .flat_map(|b| b.iter())
        .skip(top)
        .take(bottom - top);
    for (y, line) in (body.y..).zip(rows) {
        buf.set_line(body.x, y, line, body.width);
    }
}
