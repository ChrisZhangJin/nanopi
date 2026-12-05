//! The `ask_user` overlay: the orchestrator's questions as pages, then
//! a review page with Back / Cancel / Submit.
//!
//! - **Question pages**: ↑↓ move, Space picks (single) or toggles
//!   (multi), Enter picks-and-continues (single) or continues (multi),
//!   digits jump to an option, Tab/→ and Shift-Tab/← change page. The
//!   recommended option is marked and gets the cursor first; nothing is
//!   pre-selected. "Other" (when allowed) opens a one-line text field.
//!   The option under the cursor shows its preview beside the list (or
//!   below it on a narrow dock), as plain text — never markdown.
//! - **Review**: every answer, unanswered ones flagged; Submit only
//!   when all are answered (otherwise it jumps to the first gap).
//! - **Esc** cancels; once anything was chosen it asks first.
//!
//! Every string drawn here was sanitized when the tool parsed it
//! (`tool::ask_user::sanitize_text`); typed and pasted "Other" text is
//! sanitized the same way on input. Keys go through
//! [`AskView::handle_key`]; the TUI acts on the returned [`AskEvent`].

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use super::agents_strip::{display_width, truncate_to_width};
use super::overlay::{button, dim, follow, frame};
use crate::tool::ask_user::{sanitize_text, Answer, Question, MAX_OTHER};

/// From this body width the preview sits beside the options.
pub(crate) const SIDE_PREVIEW_WIDTH: u16 = 90;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AskEvent {
    /// Redraw only.
    None,
    /// Send these answers.
    Submit(BTreeMap<String, Answer>),
    /// Send `cancelled`.
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReviewButton {
    Back,
    Cancel,
    Submit,
}

#[derive(Clone, Debug, Default)]
struct QState {
    cursor: usize,
    picked: Vec<bool>,
    other_on: bool,
    other: String,
    editing: bool,
}

pub(crate) struct AskView {
    questions: Vec<Question>,
    states: Vec<QState>,
    /// `questions.len()` is the review page.
    page: usize,
    focus: ReviewButton,
    /// `Some(discard_focused)` while "discard answers?" is shown.
    confirm_cancel: Option<bool>,
    dirty: bool,
    preview_scroll: usize,
    notice: Option<String>,
}

impl AskView {
    pub(crate) fn new(questions: Vec<Question>) -> Self {
        let states = questions
            .iter()
            .map(|q| QState {
                cursor: q.recommended.first().and_then(|r| q.options.iter().position(|o| &o.id == r)).unwrap_or(0),
                picked: vec![false; q.options.len()],
                ..QState::default()
            })
            .collect();
        Self { questions, states, page: 0, focus: ReviewButton::Back, confirm_cancel: None, dirty: false, preview_scroll: 0, notice: None }
    }

    pub(crate) fn wanted_height(term_rows: u16, min: u16) -> u16 {
        super::overlay::wanted_height(term_rows, min)
    }

    fn on_review(&self) -> bool {
        self.page >= self.questions.len()
    }

    /// Whether the Other text field has the keyboard (for paste).
    pub(crate) fn editing(&self) -> bool {
        !self.on_review() && self.confirm_cancel.is_none() && self.states[self.page].editing
    }

    fn rows(&self, qi: usize) -> usize {
        self.questions[qi].options.len() + usize::from(self.questions[qi].allow_other)
    }

    fn answered(&self, qi: usize) -> bool {
        let s = &self.states[qi];
        s.picked.iter().any(|p| *p) || (s.other_on && !s.other.trim().is_empty())
    }

    fn all_answered(&self) -> bool {
        (0..self.questions.len()).all(|i| self.answered(i))
    }

    pub(crate) fn answers(&self) -> BTreeMap<String, Answer> {
        self.questions
            .iter()
            .zip(&self.states)
            .map(|(q, s)| {
                let selected = q.options.iter().zip(&s.picked).filter(|(_, p)| **p).map(|(o, _)| o.id.clone()).collect();
                let text = s.other.trim();
                let other = (s.other_on && !text.is_empty()).then(|| text.to_string());
                (q.id.clone(), Answer { selected, other })
            })
            .collect()
    }

    /// Scrollback lines once the overlay closes.
    pub(crate) fn transcript(&self, submitted: bool) -> Vec<String> {
        if !submitted {
            return vec!["question cancelled; no answer was sent".into()];
        }
        let answers = self.answers();
        self.questions
            .iter()
            .map(|q| {
                let a = &answers[&q.id];
                let mut parts: Vec<String> = a
                    .selected
                    .iter()
                    .filter_map(|id| q.options.iter().find(|o| &o.id == id).map(|o| o.label.clone()))
                    .collect();
                if let Some(o) = &a.other {
                    parts.push(format!("Other: {o}"));
                }
                format!("{} → {}", q.title, parts.join(", "))
            })
            .collect()
    }

    pub(crate) fn paste(&mut self, s: &str) {
        if self.editing() {
            let clean = sanitize_text(&s.replace(['\n', '\r'], " "), false);
            self.push_other(&clean);
        }
    }

    fn push_other(&mut self, s: &str) {
        let st = &mut self.states[self.page];
        for c in s.chars() {
            if st.other.chars().count() >= MAX_OTHER {
                break;
            }
            st.other.push(c);
        }
        self.dirty = true;
    }

    fn go(&mut self, page: usize) {
        self.page = page.min(self.questions.len());
        self.preview_scroll = 0;
        if self.on_review() {
            self.focus = if self.all_answered() { ReviewButton::Submit } else { ReviewButton::Back };
        }
    }

    fn request_cancel(&mut self) -> AskEvent {
        if self.dirty {
            self.confirm_cancel = Some(false);
            AskEvent::None
        } else {
            AskEvent::Cancel
        }
    }

    /// Space on a row: pick (single) / toggle (multi). Returns whether a
    /// single-select pick was made, so Enter can move on.
    fn activate(&mut self, row: usize) -> bool {
        let qi = self.page;
        let multi = self.questions[qi].multi_select;
        let n = self.questions[qi].options.len();
        let s = &mut self.states[qi];
        s.cursor = row;
        self.dirty = true;
        self.notice = None;
        if row < n {
            if multi {
                s.picked[row] = !s.picked[row];
            } else {
                s.picked.iter_mut().for_each(|p| *p = false);
                s.picked[row] = true;
                s.other_on = false;
                s.editing = false;
            }
            !multi
        } else {
            if multi && s.other_on {
                s.other_on = false;
            } else {
                if !multi {
                    s.picked.iter_mut().for_each(|p| *p = false);
                }
                s.other_on = true;
                s.editing = true;
            }
            false
        }
    }

    fn finish_editing(&mut self) {
        let s = &mut self.states[self.page];
        s.editing = false;
        if s.other.trim().is_empty() {
            s.other_on = false;
        }
    }

    pub(crate) fn handle_key(&mut self, k: KeyEvent) -> AskEvent {
        if k.kind == KeyEventKind::Release || (k.kind == KeyEventKind::Repeat && k.code == KeyCode::Enter) {
            return AskEvent::None;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('c') {
            return AskEvent::Cancel;
        }
        if let Some(discard) = self.confirm_cancel {
            match k.code {
                KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => self.confirm_cancel = Some(!discard),
                KeyCode::Enter if discard => return AskEvent::Cancel,
                KeyCode::Char('y') | KeyCode::Char('Y') => return AskEvent::Cancel,
                KeyCode::Enter | KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => self.confirm_cancel = None,
                _ => {}
            }
            return AskEvent::None;
        }
        if self.on_review() {
            return self.review_key(k);
        }
        let qi = self.page;
        if self.states[qi].editing {
            match k.code {
                KeyCode::Enter => {
                    self.finish_editing();
                    let s = &self.states[qi];
                    if !self.questions[qi].multi_select && s.other_on {
                        self.go(qi + 1);
                    }
                }
                KeyCode::Esc => self.finish_editing(),
                KeyCode::Backspace => {
                    self.states[qi].other.pop();
                    self.dirty = true;
                }
                KeyCode::Char('u') if ctrl => {
                    self.states[qi].other.clear();
                    self.dirty = true;
                }
                KeyCode::Char(c) if !ctrl => self.push_other(&sanitize_text(&c.to_string(), false)),
                _ => {}
            }
            return AskEvent::None;
        }
        let rows = self.rows(qi);
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => {
                let s = &mut self.states[qi];
                s.cursor = (s.cursor + rows - 1) % rows;
                self.preview_scroll = 0;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let s = &mut self.states[qi];
                s.cursor = (s.cursor + 1) % rows;
                self.preview_scroll = 0;
            }
            KeyCode::PageDown => self.preview_scroll += 5,
            KeyCode::PageUp => self.preview_scroll = self.preview_scroll.saturating_sub(5),
            KeyCode::Char(c @ '1'..='9') if !ctrl => {
                let row = (c as usize) - ('1' as usize);
                if row < rows {
                    self.preview_scroll = 0;
                    self.activate(row);
                }
            }
            KeyCode::Char(' ') => {
                let row = self.states[qi].cursor;
                self.activate(row);
            }
            KeyCode::Enter => {
                let row = self.states[qi].cursor;
                let on_other = row >= self.questions[qi].options.len();
                if self.questions[qi].multi_select {
                    if on_other && !self.states[qi].other_on {
                        self.activate(row);
                    } else {
                        self.go(qi + 1);
                    }
                } else if self.activate(row) {
                    self.go(qi + 1);
                }
            }
            KeyCode::Tab | KeyCode::Right => self.go(qi + 1),
            KeyCode::BackTab | KeyCode::Left => self.go(qi.saturating_sub(1)),
            KeyCode::Esc => return self.request_cancel(),
            _ => {}
        }
        AskEvent::None
    }

    fn review_key(&mut self, k: KeyEvent) -> AskEvent {
        match k.code {
            KeyCode::Left | KeyCode::BackTab => {
                self.focus = match self.focus {
                    ReviewButton::Back | ReviewButton::Cancel => ReviewButton::Back,
                    ReviewButton::Submit => ReviewButton::Cancel,
                }
            }
            KeyCode::Right | KeyCode::Tab => {
                self.focus = match self.focus {
                    ReviewButton::Back => ReviewButton::Cancel,
                    ReviewButton::Cancel | ReviewButton::Submit => ReviewButton::Submit,
                }
            }
            KeyCode::Backspace => self.go(self.questions.len() - 1),
            KeyCode::Esc => return self.request_cancel(),
            KeyCode::Enter => match self.focus {
                ReviewButton::Back => self.go(self.questions.len() - 1),
                ReviewButton::Cancel => return self.request_cancel(),
                ReviewButton::Submit => {
                    if self.all_answered() {
                        return AskEvent::Submit(self.answers());
                    }
                    let gap = (0..self.questions.len()).find(|i| !self.answered(*i)).unwrap_or(0);
                    self.notice = Some(format!("“{}” needs an answer before submitting", self.questions[gap].title));
                    self.go(gap);
                }
            },
            _ => {}
        }
        AskEvent::None
    }

    // ── drawing ───────────────────────────────────────────────────────

    pub(crate) fn draw(&self, buf: &mut Buffer, area: Rect) {
        let n = self.questions.len();
        let subtitle = if self.on_review() {
            format!("from the orchestrator · review {n} answer(s)")
        } else {
            format!("from the orchestrator · {}/{n} {}", self.page + 1, self.questions[self.page].title)
        };
        let Some(body) = frame(buf, area, "Question", &subtitle, self.hints()) else { return };
        // Page tabs.
        Paragraph::new(self.tabs()).render(Rect { height: 1, ..body }, buf);
        if body.height < 2 {
            return;
        }
        let body = Rect { y: body.y + 1, height: body.height - 1, ..body };
        if let Some(discard) = self.confirm_cancel {
            let lines = vec![
                Line::raw(""),
                Line::styled("  Discard your answers and cancel the question?", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
                Line::styled("  The orchestrator is told the question was cancelled.", dim()),
                Line::raw(""),
                Line::from(vec![Span::raw("  "), button("Keep editing", !discard, Color::Cyan), Span::raw("  "), button("Discard", discard, Color::Red)]),
            ];
            Paragraph::new(lines).render(body, buf);
            return;
        }
        if self.on_review() {
            self.draw_review(buf, body);
        } else {
            self.draw_question(buf, body);
        }
    }

    fn hints(&self) -> &'static str {
        if self.confirm_cancel.is_some() {
            "←→ choose · Enter activate · y discard · n/Esc keep editing"
        } else if self.on_review() {
            "←→/Tab choose action · Enter activate · Esc cancel"
        } else if self.states[self.page].editing {
            "type your answer · Enter done · Esc stop editing · Ctrl-U clear"
        } else if self.questions[self.page].multi_select {
            "↑↓ move · Space toggle · Enter next · ←→ page · PgUp/PgDn preview · Esc cancel"
        } else {
            "↑↓ move · Enter choose · Space select · ←→ page · PgUp/PgDn preview · Esc cancel"
        }
    }

    fn tabs(&self) -> Line<'static> {
        let mut spans = vec![Span::raw(" ")];
        for (i, q) in self.questions.iter().enumerate() {
            let mark = if self.answered(i) { "✓" } else { "·" };
            let text = format!(" {mark} {} ", truncate_to_width(&q.title, 20));
            let style = if i == self.page {
                Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD)
            } else if self.answered(i) {
                Style::default().fg(Color::Green)
            } else {
                dim()
            };
            spans.push(Span::styled(text, style));
            spans.push(Span::raw(" "));
        }
        let style = if self.on_review() { Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD) } else { dim() };
        spans.push(Span::styled(" Review ", style));
        Line::from(spans)
    }

    fn draw_question(&self, buf: &mut Buffer, body: Rect) {
        let qi = self.page;
        let q = &self.questions[qi];
        let s = &self.states[qi];
        let has_preview = q.options.iter().any(|o| o.preview.is_some());
        let side = has_preview && body.width >= SIDE_PREVIEW_WIDTH;
        let (list_area, preview_area) = if side {
            let left = body.width * 55 / 100;
            (Rect { width: left, ..body }, Some(Rect { x: body.x + left, width: body.width - left, ..body }))
        } else if has_preview && body.height >= 10 {
            let top = body.height * 3 / 5;
            (Rect { height: top, ..body }, Some(Rect { y: body.y + top, height: body.height - top, ..body }))
        } else {
            (body, None)
        };

        let w = list_area.width.saturating_sub(4).max(10) as usize;
        let mut lines: Vec<Line<'static>> = vec![Line::raw("")];
        for l in wrap_plain(&q.question, w) {
            lines.push(Line::styled(format!("  {l}"), Style::default().add_modifier(Modifier::BOLD)));
        }
        let kind = if q.multi_select { "  pick any that apply" } else { "  pick one" };
        lines.push(Line::styled(kind, dim()));
        if let Some(n) = &self.notice {
            lines.push(Line::styled(format!("  {n}"), Style::default().fg(Color::Yellow)));
        }
        lines.push(Line::raw(""));
        let mut cursor_line = 0;
        for (i, o) in q.options.iter().enumerate() {
            let on = i == s.cursor;
            if on {
                cursor_line = lines.len();
            }
            let mark = match (q.multi_select, s.picked[i]) {
                (true, true) => "[x]",
                (true, false) => "[ ]",
                (false, true) => "(•)",
                (false, false) => "( )",
            };
            let label_style = if on { Style::default().add_modifier(Modifier::BOLD) } else { Style::default() };
            let mut row = vec![
                Span::styled(if on { " ▸ " } else { "   " }, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                Span::styled(format!("{} {mark} ", i + 1), if s.picked[i] { Style::default().fg(Color::Green) } else { dim() }),
                Span::styled(o.label.clone(), label_style),
            ];
            if q.recommended.contains(&o.id) {
                row.push(Span::styled("  ★ recommended", Style::default().fg(Color::Green)));
            }
            lines.push(Line::from(row));
            if let Some(d) = &o.description {
                for l in wrap_plain(d, w.saturating_sub(6).max(10)) {
                    lines.push(Line::styled(format!("         {l}"), dim()));
                }
            }
        }
        if q.allow_other {
            let i = q.options.len();
            let on = s.cursor == i;
            if on {
                cursor_line = lines.len();
            }
            let mark = match (q.multi_select, s.other_on) {
                (true, true) => "[x]",
                (true, false) => "[ ]",
                (false, true) => "(•)",
                (false, false) => "( )",
            };
            let mut row = vec![
                Span::styled(if on { " ▸ " } else { "   " }, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                Span::styled(format!("{} {mark} ", i + 1), if s.other_on { Style::default().fg(Color::Green) } else { dim() }),
                Span::styled("Other: ", if on { Style::default().add_modifier(Modifier::BOLD) } else { Style::default() }),
            ];
            // Keep the end of the text (where typing happens) in view.
            let room = w.saturating_sub(14).max(8);
            let text = if display_width(&s.other) > room {
                let tail: String = s.other.chars().rev().collect();
                let tail = truncate_to_width(&tail, room.saturating_sub(1));
                format!("…{}", tail.chars().rev().collect::<String>())
            } else {
                s.other.clone()
            };
            if s.editing {
                row.push(Span::styled(text, Style::default().fg(Color::Yellow)));
                row.push(Span::styled("▏", Style::default().fg(Color::Yellow)));
            } else if s.other.is_empty() {
                row.push(Span::styled("(type your own answer)", dim()));
            } else {
                row.push(Span::raw(text));
            }
            lines.push(Line::from(row));
        }
        let top = follow(cursor_line, list_area.height as usize);
        Paragraph::new(lines).scroll((top as u16, 0)).render(list_area, buf);

        if let Some(pa) = preview_area {
            self.draw_preview(buf, pa, side);
        }
    }

    fn draw_preview(&self, buf: &mut Buffer, area: Rect, side: bool) {
        let q = &self.questions[self.page];
        let preview = q.options.get(self.states[self.page].cursor).and_then(|o| o.preview.as_deref());
        let head = if side { "│ Preview" } else { "── Preview ──" };
        let edge = if side { "│ " } else { "" };
        let mut lines = vec![Line::styled(head.to_string(), dim())];
        match preview {
            None => lines.push(Line::styled(format!("{edge}(no preview for this option)"), dim())),
            Some(p) => {
                let all: Vec<&str> = p.lines().collect();
                let visible = (area.height as usize).saturating_sub(2).max(1);
                let start = self.preview_scroll.min(all.len().saturating_sub(1));
                let width = (area.width as usize).saturating_sub(display_width(edge)).max(1);
                for l in all.iter().skip(start).take(visible) {
                    lines.push(Line::from(vec![Span::styled(edge.to_string(), dim()), Span::raw(truncate_to_width(l, width))]));
                }
                let rest = all.len().saturating_sub(start + visible);
                if rest > 0 {
                    lines.push(Line::styled(format!("{edge}… {rest} more line(s) · PgDn"), dim()));
                }
            }
        }
        Paragraph::new(lines).render(area, buf);
    }

    fn draw_review(&self, buf: &mut Buffer, body: Rect) {
        let w = body.width.saturating_sub(6).max(10) as usize;
        let answers = self.answers();
        let mut lines: Vec<Line<'static>> = vec![Line::raw("")];
        for (i, q) in self.questions.iter().enumerate() {
            lines.push(Line::styled(format!("  {}. {}", i + 1, q.title), Style::default().add_modifier(Modifier::BOLD)));
            lines.push(Line::styled(format!("     {}", truncate_to_width(q.question.lines().next().unwrap_or(""), w)), dim()));
            let a = &answers[&q.id];
            if !self.answered(i) {
                lines.push(Line::styled("     — not answered", Style::default().fg(Color::Yellow)));
                continue;
            }
            for id in &a.selected {
                if let Some(o) = q.options.iter().find(|o| &o.id == id) {
                    lines.push(Line::styled(format!("     → {}", truncate_to_width(&o.label, w)), Style::default().fg(Color::Green)));
                }
            }
            if let Some(o) = &a.other {
                lines.push(Line::styled(format!("     → Other: {}", truncate_to_width(o, w.saturating_sub(7))), Style::default().fg(Color::Green)));
            }
        }
        lines.push(Line::raw(""));
        lines.push(Line::styled("  Your answers are sent as choices; they do not approve any action by themselves.", dim()));
        let mut list = body;
        if body.height >= 2 {
            let buttons = Line::from(vec![
                Span::raw("  "),
                button("Back", self.focus == ReviewButton::Back, Color::Cyan),
                Span::raw("  "),
                button("Cancel", self.focus == ReviewButton::Cancel, Color::Red),
                Span::raw("  "),
                button("Submit", self.focus == ReviewButton::Submit, if self.all_answered() { Color::Green } else { Color::DarkGray }),
            ]);
            Paragraph::new(buttons).render(Rect { y: body.bottom() - 1, height: 1, ..body }, buf);
            list.height -= 1;
        }
        Paragraph::new(lines).render(list, buf);
    }
}

/// Wrap plain text to `width` display columns, keeping its newlines.
/// Words longer than a line are split.
fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        for word in para.split(' ') {
            let mut word = word.to_string();
            loop {
                let sep = usize::from(!line.is_empty());
                if display_width(&line) + sep + display_width(&word) <= width {
                    if sep == 1 {
                        line.push(' ');
                    }
                    line.push_str(&word);
                    break;
                }
                if !line.is_empty() {
                    out.push(std::mem::take(&mut line));
                    continue;
                }
                let head = truncate_to_width(&word, width);
                if head.is_empty() {
                    break;
                }
                word = word[head.len()..].to_string();
                out.push(head);
                if word.is_empty() {
                    break;
                }
            }
        }
        out.push(line);
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tool::ask_user::parse_questions;
    use serde_json::json;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn press(v: &mut AskView, codes: &[KeyCode]) -> AskEvent {
        let mut last = AskEvent::None;
        for c in codes {
            last = v.handle_key(key(*c));
        }
        last
    }

    pub(crate) fn view() -> AskView {
        let qs = parse_questions(&json!({"questions": [
            {"id": "db", "title": "Database", "question": "Which database?", "multi_select": false,
             "options": [
                {"id": "pg", "label": "Postgres", "description": "Relational", "preview": "CREATE TABLE t (id int);"},
                {"id": "sq", "label": "SQLite"}
             ], "recommended": "sq", "allow_other": true},
            {"id": "feat", "title": "Features", "question": "Which features?", "multi_select": true,
             "options": [{"id": "a", "label": "Auth"}, {"id": "b", "label": "Billing"}, {"id": "c", "label": "Chat"}],
             "allow_other": true}
        ]}))
        .unwrap();
        AskView::new(qs)
    }

    pub(crate) fn render(v: &AskView, w: u16, h: u16) -> String {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        v.draw(&mut buf, area);
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn single_and_multi_select_through_review_to_submit() {
        let mut v = view();
        // Cursor starts on the recommended option; nothing is picked.
        assert_eq!(v.states[0].cursor, 1);
        assert!(!v.answered(0));
        // Enter picks SQLite and moves on.
        assert_eq!(press(&mut v, &[KeyCode::Enter]), AskEvent::None);
        assert_eq!(v.page, 1);
        // Multi: toggle Auth and Chat, untoggle Auth, toggle Billing.
        press(&mut v, &[KeyCode::Char(' '), KeyCode::Down, KeyCode::Down, KeyCode::Char(' '), KeyCode::Up, KeyCode::Up, KeyCode::Char(' '), KeyCode::Char('2')]);
        assert_eq!(v.states[1].picked, vec![false, true, true]);
        // Enter continues to the review; Submit has focus.
        press(&mut v, &[KeyCode::Enter]);
        assert!(v.on_review());
        assert_eq!(v.focus, ReviewButton::Submit);
        let out = render(&v, 100, 20);
        assert!(out.contains("→ SQLite") && out.contains("→ Billing") && out.contains("→ Chat"), "{out}");
        assert!(out.contains("[ Submit ]"), "{out}");
        match press(&mut v, &[KeyCode::Enter]) {
            AskEvent::Submit(a) => {
                assert_eq!(a["db"], Answer { selected: vec!["sq".into()], other: None });
                assert_eq!(a["feat"], Answer { selected: vec!["b".into(), "c".into()], other: None });
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn other_text_input_single_and_multi() {
        let mut v = view();
        // Single: digit 3 is the Other row; typing goes into it.
        press(&mut v, &[KeyCode::Char('1'), KeyCode::Char('3')]);
        assert!(v.editing());
        assert!(!v.states[0].picked[0], "Other replaces a single-select pick");
        for c in "Mongo\u{1b}DB".chars() {
            v.handle_key(key(KeyCode::Char(c)));
        }
        v.paste("\u{1b}[31m x\ny");
        press(&mut v, &[KeyCode::Backspace]);
        // Enter finishes and moves on (a single-select is answered).
        press(&mut v, &[KeyCode::Enter]);
        assert_eq!(v.page, 1);
        assert_eq!(v.answers()["db"], Answer { selected: vec![], other: Some("MongoDB[31m x".into()) });
        // Multi: Other alongside a pick; an empty Other is dropped.
        press(&mut v, &[KeyCode::Char('1'), KeyCode::Char('4')]);
        press(&mut v, &[KeyCode::Esc]);
        assert!(!v.states[1].other_on, "empty Other is not an answer");
        assert!(v.confirm_cancel.is_none(), "Esc in the text field only stops editing");
        press(&mut v, &[KeyCode::Char('4'), KeyCode::Char('z'), KeyCode::Enter]);
        assert_eq!(v.page, 1, "multi-select stays on its page after editing");
        assert_eq!(v.answers()["feat"], Answer { selected: vec!["a".into()], other: Some("z".into()) });
    }

    #[test]
    fn review_requires_every_answer_and_back_returns() {
        let mut v = view();
        press(&mut v, &[KeyCode::Tab, KeyCode::Tab]);
        assert!(v.on_review());
        assert_eq!(v.focus, ReviewButton::Back, "incomplete: focus starts on Back");
        let out = render(&v, 100, 20);
        assert!(out.contains("not answered"), "{out}");
        // Submit with gaps jumps to the first unanswered question.
        press(&mut v, &[KeyCode::Right, KeyCode::Right]);
        assert_eq!(press(&mut v, &[KeyCode::Enter]), AskEvent::None);
        assert_eq!(v.page, 0);
        assert!(render(&v, 100, 20).contains("needs an answer"));
        // Back from the review returns to the last question.
        press(&mut v, &[KeyCode::Char('1'), KeyCode::Tab, KeyCode::Tab]);
        assert!(v.on_review());
        press(&mut v, &[KeyCode::Left, KeyCode::Left, KeyCode::Enter]);
        assert_eq!(v.page, 1);
    }

    #[test]
    fn esc_cancels_immediately_when_untouched_and_confirms_when_changed() {
        let mut v = view();
        assert_eq!(press(&mut v, &[KeyCode::Esc]), AskEvent::Cancel);
        let mut v = view();
        press(&mut v, &[KeyCode::Char('1')]);
        assert_eq!(press(&mut v, &[KeyCode::Esc]), AskEvent::None);
        assert_eq!(v.confirm_cancel, Some(false));
        assert!(render(&v, 100, 20).contains("Discard your answers"));
        // Enter on "Keep editing" returns to the page with answers kept.
        press(&mut v, &[KeyCode::Enter]);
        assert!(v.confirm_cancel.is_none() && v.answered(0));
        press(&mut v, &[KeyCode::Esc, KeyCode::Right]);
        assert_eq!(press(&mut v, &[KeyCode::Enter]), AskEvent::Cancel);
        // Review's Cancel button asks too; Ctrl-C never asks.
        let mut v = view();
        press(&mut v, &[KeyCode::Char('1')]);
        assert_eq!(v.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)), AskEvent::Cancel);
        // A held Enter never walks through the pages.
        let mut v = view();
        let mut held = key(KeyCode::Enter);
        held.kind = KeyEventKind::Repeat;
        v.handle_key(held);
        assert_eq!(v.page, 0);
    }

    #[test]
    fn preview_and_recommended_marker_render_beside_or_below() {
        let mut v = view();
        press(&mut v, &[KeyCode::Up]);
        let wide = render(&v, 120, 20);
        assert!(wide.contains("★ recommended"), "{wide}");
        assert!(wide.contains("│ Preview") && wide.contains("CREATE TABLE t (id int);"), "{wide}");
        let narrow = render(&v, 60, 24);
        assert!(narrow.contains("── Preview ──") && narrow.contains("CREATE TABLE"), "{narrow}");
        press(&mut v, &[KeyCode::Down]);
        assert!(render(&v, 120, 20).contains("no preview for this option"));
        // Tiny areas never panic.
        for (w, h) in [(1, 1), (5, 2), (20, 3), (30, 5)] {
            render(&v, w, h);
        }
    }

    #[test]
    fn hostile_text_renders_inert() {
        let qs = parse_questions(&json!({"questions": [{
            "id": "x", "title": "T\u{1b}[2J", "question": "Q\u{1b}]0;pwned\u{7} **bold** <b>", "multi_select": false,
            "options": [
                {"id": "a", "label": "A\u{1b}[31m", "preview": "\u{1b}[1;1H\u{9b}6n# heading\n```rust\nfn x() {}\n```"},
                {"id": "b", "label": "B"}
            ]}]}))
        .unwrap();
        let v = AskView::new(qs);
        let area = Rect::new(0, 0, 120, 20);
        let mut buf = Buffer::empty(area);
        v.draw(&mut buf, area);
        for y in 0..20 {
            for x in 0..120 {
                let sym = buf[(x, y)].symbol();
                assert!(!sym.chars().any(|c| c.is_control()), "control char at {x},{y}: {sym:?}");
            }
        }
        let out = render(&v, 120, 20);
        // Markdown stays literal text.
        assert!(out.contains("**bold** <b>") && out.contains("# heading") && out.contains("```rust"), "{out}");
    }

    #[test]
    fn wrap_plain_keeps_newlines_and_splits_long_words() {
        assert_eq!(wrap_plain("a b c", 3), vec!["a b", "c"]);
        assert_eq!(wrap_plain("x\ny", 10), vec!["x", "y"]);
        assert_eq!(wrap_plain("abcdef", 4), vec!["abcd", "ef"]);
    }
}
