//! Interactive review of a `/backup import` in the TUI.
//!
//! After the password is accepted and the bundle is decrypted and
//! compared with this machine ([`crate::backup::plan_import`]), the TUI
//! opens this overlay instead of asking skip/merge/overwrite as text:
//!
//! 1. **Sections** — one row per group in the backup with its counts
//!    and a `skip | merge | overwrite` selector, then "Review plan".
//! 2. **Details** — the items of one group with their status.
//! 3. **Plan** — totals, rollback/executable/credential notices and the
//!    explicit actions `Back`, `Cancel`, `Import` (focus starts on Back,
//!    so an Enter carried over from the previous screen never imports).
//! 4. **Confirm** — only when something would be overwritten.
//! 5. **Applying** / **Done** — phase, then the result with the absolute
//!    rollback snapshot path and follow-ups. Nothing is reloaded or
//!    activated.
//!
//! The view only ever shows names, kinds and statuses from the plan's
//! redacted API — never config text or credentials. Keys go through
//! [`ImportView::handle_key`]; the TUI acts on the returned [`ImportEvent`].

use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget, Wrap};

use super::overlay::{button, dim, frame};
use crate::backup::{Choice, Group, ImportPlan, ImportReport, ItemStatus, Outcome, PlanItem};

/// Below this width the overlay uses one column per row.
pub(crate) const COMPACT_WIDTH: u16 = 72;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlanButton {
    Back,
    Cancel,
    Import,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Screen {
    Sections,
    Details(Group),
    Plan,
    /// Overwrite confirmation; `true` when "Overwrite & import" has focus.
    Confirm(bool),
    Applying,
    Done,
}

/// What the TUI must do after a key.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ImportEvent {
    /// Redraw only.
    None,
    /// Close the overlay; nothing was written.
    Cancel,
    /// Take the plan with [`ImportView::begin_apply`] and apply it.
    Apply,
    /// The result was seen; close the overlay.
    Close,
}

/// Final state of an apply.
#[derive(Clone, Debug)]
pub(crate) struct Finished {
    pub(crate) ok: bool,
    pub(crate) snapshot: Option<PathBuf>,
    pub(crate) lines: Vec<String>,
    pub(crate) follow_ups: Vec<String>,
}

pub(crate) struct ImportView {
    plan: Option<ImportPlan>,
    file: String,
    snapshot_dir: PathBuf,
    groups: Vec<Group>,
    screen: Screen,
    /// Sections cursor; `groups.len()` is the "Review plan" row.
    cursor: usize,
    scroll: usize,
    focus: PlanButton,
    phase: String,
    follow_ups: Vec<String>,
    finished: Option<Finished>,
}

fn cycle(c: Choice, forward: bool) -> Choice {
    const ORDER: [Choice; 3] = [Choice::Skip, Choice::Merge, Choice::Overwrite];
    let i = ORDER.iter().position(|x| *x == c).unwrap_or(1);
    ORDER[if forward { (i + 1) % 3 } else { (i + 2) % 3 }]
}

impl ImportView {
    pub(crate) fn new(plan: ImportPlan, file: &Path, snapshot_dir: &Path) -> Self {
        let groups = plan.groups();
        let file = file.file_name().map_or_else(|| file.display().to_string(), |n| n.to_string_lossy().into_owned());
        let snapshot_dir = std::path::absolute(snapshot_dir).unwrap_or_else(|_| snapshot_dir.to_owned());
        Self {
            plan: Some(plan),
            file,
            snapshot_dir,
            groups,
            screen: Screen::Sections,
            cursor: 0,
            scroll: 0,
            focus: PlanButton::Back,
            phase: String::new(),
            follow_ups: Vec::new(),
            finished: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn screen(&self) -> &Screen {
        &self.screen
    }

    #[cfg(test)]
    pub(crate) fn focus(&self) -> PlanButton {
        self.focus
    }

    #[cfg(test)]
    pub(crate) fn finished(&self) -> Option<&Finished> {
        self.finished.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn choice(&self, g: Group) -> Option<Choice> {
        self.plan.as_ref().map(|p| p.choice(g))
    }

    /// While applying, keys do nothing and the overlay cannot be cancelled.
    pub(crate) fn busy(&self) -> bool {
        self.screen == Screen::Applying
    }

    fn change(&mut self, g: Group, forward: bool) {
        if let Some(p) = self.plan.as_mut() {
            let next = cycle(p.choice(g), forward);
            p.choose(g, next);
        }
    }

    fn replaces(&self) -> usize {
        self.plan.as_ref().map_or(0, |p| p.totals().replaces)
    }

    pub(crate) fn handle_key(&mut self, k: KeyEvent) -> ImportEvent {
        if k.kind == KeyEventKind::Release {
            return ImportEvent::None;
        }
        // A held Enter must never walk through screens into an import.
        if k.kind == KeyEventKind::Repeat && k.code == KeyCode::Enter {
            return ImportEvent::None;
        }
        if self.busy() {
            return ImportEvent::None;
        }
        let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl_c {
            return if self.screen == Screen::Done { ImportEvent::Close } else { ImportEvent::Cancel };
        }
        let rows = self.groups.len() + 1;
        match self.screen.clone() {
            Screen::Sections => match k.code {
                KeyCode::Up | KeyCode::Char('k') => self.cursor = (self.cursor + rows - 1) % rows,
                KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => self.cursor = (self.cursor + 1) % rows,
                KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.cursor < self.groups.len() => {
                    self.change(self.groups[self.cursor], k.code != KeyCode::Left);
                }
                KeyCode::Enter if self.cursor < self.groups.len() => {
                    self.scroll = 0;
                    self.screen = Screen::Details(self.groups[self.cursor]);
                }
                KeyCode::Enter => self.open_plan(),
                KeyCode::Char('p') => self.open_plan(),
                KeyCode::Esc | KeyCode::Char('q') => return ImportEvent::Cancel,
                _ => {}
            },
            Screen::Details(g) => match k.code {
                KeyCode::Up | KeyCode::Char('k') => self.scroll = self.scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => self.scroll += 1,
                KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(10),
                KeyCode::PageDown => self.scroll += 10,
                KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') => self.change(g, k.code != KeyCode::Left),
                KeyCode::Esc | KeyCode::Enter | KeyCode::Backspace | KeyCode::Char('q') => self.screen = Screen::Sections,
                _ => {}
            },
            Screen::Plan => match k.code {
                KeyCode::Left | KeyCode::BackTab => {
                    self.focus = match self.focus {
                        PlanButton::Back | PlanButton::Cancel => PlanButton::Back,
                        PlanButton::Import => PlanButton::Cancel,
                    }
                }
                KeyCode::Right | KeyCode::Tab => {
                    self.focus = match self.focus {
                        PlanButton::Back => PlanButton::Cancel,
                        PlanButton::Cancel | PlanButton::Import => PlanButton::Import,
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => self.scroll = self.scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => self.scroll += 1,
                KeyCode::Esc | KeyCode::Backspace => self.screen = Screen::Sections,
                KeyCode::Enter => match self.focus {
                    PlanButton::Back => self.screen = Screen::Sections,
                    PlanButton::Cancel => return ImportEvent::Cancel,
                    PlanButton::Import if self.replaces() > 0 => self.screen = Screen::Confirm(false),
                    PlanButton::Import => return ImportEvent::Apply,
                },
                _ => {}
            },
            Screen::Confirm(yes) => match k.code {
                KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => self.screen = Screen::Confirm(!yes),
                KeyCode::Esc => self.screen = Screen::Plan,
                KeyCode::Enter if yes => return ImportEvent::Apply,
                KeyCode::Enter => self.screen = Screen::Plan,
                _ => {}
            },
            Screen::Applying => {}
            Screen::Done => {
                if matches!(k.code, KeyCode::Enter | KeyCode::Esc | KeyCode::Char('q')) {
                    return ImportEvent::Close;
                }
            }
        }
        ImportEvent::None
    }

    fn open_plan(&mut self) {
        self.scroll = 0;
        self.focus = PlanButton::Back;
        self.screen = Screen::Plan;
    }

    /// Hand the plan over for applying; the overlay shows progress.
    pub(crate) fn begin_apply(&mut self) -> Option<ImportPlan> {
        let plan = self.plan.take()?;
        self.follow_ups = follow_ups(&plan);
        self.phase = "Starting…".into();
        self.screen = Screen::Applying;
        Some(plan)
    }

    pub(crate) fn set_phase(&mut self, phase: String) {
        self.phase = phase;
    }

    pub(crate) fn finish(&mut self, result: Result<ImportReport, String>) {
        let finished = match result {
            Ok(r) => Finished { ok: true, snapshot: r.snapshot, lines: r.lines, follow_ups: std::mem::take(&mut self.follow_ups) },
            Err(e) => Finished { ok: false, snapshot: None, lines: vec![format!("backup: {e}")], follow_ups: Vec::new() },
        };
        self.finished = Some(finished);
        self.scroll = 0;
        self.screen = Screen::Done;
    }

    /// Lines for scrollback once the overlay closes.
    pub(crate) fn transcript(&self) -> Vec<String> {
        match &self.finished {
            Some(f) => {
                let mut lines = vec![if f.ok { "Backup import complete.".to_string() } else { "Backup import failed.".to_string() }];
                lines.extend(f.lines.iter().cloned());
                lines.extend(f.follow_ups.iter().map(|l| format!("next: {l}")));
                if f.ok && !f.lines.iter().any(|l| l.contains("not reloaded")) {
                    lines.push("Nothing was reloaded or activated in this session.".into());
                }
                lines
            }
            None => vec!["Backup import cancelled; nothing was written.".into()],
        }
    }

    /// Height the overlay would like for `term_rows`.
    pub(crate) fn wanted_height(term_rows: u16, min: u16) -> u16 {
        super::overlay::wanted_height(term_rows, min)
    }

    // ── drawing ───────────────────────────────────────────────────────

    pub(crate) fn draw(&self, buf: &mut Buffer, area: Rect) {
        let compact = area.width < COMPACT_WIDTH;
        let subtitle = format!("{} · {}", self.file, self.step_label());
        let Some(body) = frame(buf, area, "Backup import", &subtitle, &self.hints(compact)) else { return };
        let (lines, footer) = match &self.screen {
            Screen::Sections => (self.sections_lines(compact), None),
            Screen::Details(g) => (self.details_lines(*g, compact), None),
            Screen::Plan => (self.plan_lines(), Some(self.plan_buttons())),
            Screen::Confirm(yes) => (self.confirm_lines(), Some(confirm_buttons(*yes))),
            Screen::Applying => (vec![Line::raw(""), Line::styled(format!("  ⏳ {}", self.phase), Style::default().fg(Color::Yellow))], None),
            Screen::Done => (self.done_lines(), None),
        };
        let mut body = body;
        if let Some(f) = footer {
            if body.height >= 2 {
                Paragraph::new(f).render(Rect { y: body.bottom() - 1, height: 1, ..body }, buf);
                body.height -= 1;
            }
        }
        let wrap = matches!(self.screen, Screen::Done | Screen::Confirm(_) | Screen::Plan) || (compact && self.screen == Screen::Sections);
        let visible = body.height as usize;
        let max_scroll = lines.len().saturating_sub(visible);
        let scroll = match self.screen {
            // Keep the cursor row visible.
            Screen::Sections => self.sections_scroll(compact, visible),
            _ => self.scroll.min(max_scroll),
        };
        let mut p = Paragraph::new(lines).scroll((scroll as u16, 0));
        if wrap {
            p = p.wrap(Wrap { trim: false });
        }
        p.render(body, buf);
    }

    fn step_label(&self) -> &'static str {
        match self.screen {
            Screen::Sections => "1/3 choose what to import · nothing is written yet",
            Screen::Details(_) => "1/3 details · nothing is written yet",
            Screen::Plan => "2/3 review the plan · nothing is written yet",
            Screen::Confirm(_) => "2/3 confirm overwrite",
            Screen::Applying => "3/3 applying",
            Screen::Done => "3/3 result",
        }
    }

    fn hints(&self, compact: bool) -> String {
        let h = match (&self.screen, compact) {
            (Screen::Sections, false) => "↑↓ move · ←→/Space choice · Enter details/plan · p plan · Esc cancel (nothing written)",
            (Screen::Sections, true) => "↑↓ move · ←→ choice · Enter open · Esc cancel",
            (Screen::Details(_), false) => "↑↓ scroll · ←→/Space change choice · Enter/Esc back to sections",
            (Screen::Details(_), true) => "↑↓ scroll · ←→ choice · Esc back",
            (Screen::Plan, false) => "←→/Tab choose action · Enter activate · ↑↓ scroll · Esc back",
            (Screen::Plan, true) => "←→ action · Enter · Esc back",
            (Screen::Confirm(_), _) => "←→ choose · Enter activate · Esc back",
            (Screen::Applying, _) => "working… please wait",
            (Screen::Done, _) => "Enter/Esc close",
        };
        h.to_string()
    }

    fn sections_scroll(&self, compact: bool, visible: usize) -> usize {
        // Sections: an intro line, then 1 (or 2 when compact) per group.
        let per = if compact { 2 } else { 1 };
        let cursor_line = 2 + self.cursor * per + per;
        cursor_line.saturating_sub(visible)
    }

    fn sections_lines(&self, compact: bool) -> Vec<Line<'static>> {
        let Some(plan) = &self.plan else { return Vec::new() };
        let intro = if compact { "  Choose per section:" } else { "  Choose what to import for each section in this backup:" };
        let mut lines = vec![Line::styled(intro, dim()), Line::raw("")];
        let label_w = self.groups.iter().map(|g| g.label().chars().count()).max().unwrap_or(0);
        for (i, g) in self.groups.iter().enumerate() {
            let on = i == self.cursor;
            let marker = Span::styled(if on { " ▸ " } else { "   " }, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD));
            let label_style = if on { Style::default().add_modifier(Modifier::BOLD) } else { Style::default() };
            let c = plan.counts(*g);
            let mut counts = vec![format!("{} new", c.new), format!("{} conflict", c.conflict), format!("{} identical", c.identical)];
            if c.protected > 0 {
                counts.push(format!("{} protected", c.protected));
            }
            let counts = counts.join(" · ");
            let choice = plan.choice(*g);
            if compact {
                let short = format!("  +{} !{} ={}{}", c.new, c.conflict, c.identical, if c.protected > 0 { format!(" ⊘{}", c.protected) } else { String::new() });
                lines.push(Line::from(vec![marker, Span::styled(g.label().to_string(), label_style), Span::styled(short, dim())]));
                let mut row = vec![Span::raw("     ")];
                row.extend(segmented(choice, on));
                lines.push(Line::from(row));
            } else {
                let mut row = vec![marker, Span::styled(format!("{:<label_w$}  ", g.label()), label_style)];
                row.extend(segmented(choice, on));
                row.push(Span::styled(format!("   {counts}"), dim()));
                lines.push(Line::from(row));
            }
        }
        let on = self.cursor == self.groups.len();
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled(if on { " ▸ " } else { "   " }, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(
                "Review plan →",
                if on { Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD) } else { Style::default().fg(Color::Cyan) },
            ),
        ]));
        if let Some(g) = self.groups.get(self.cursor) {
            let c = plan.counts(*g);
            let what = match plan.choice(*g) {
                Choice::Skip => "skip: nothing from this section is imported".to_string(),
                Choice::Merge => format!("merge: adds {} new; keeps your {} conflicting item(s) unchanged", c.new, c.conflict),
                Choice::Overwrite => format!(
                    "overwrite: adds {} new; REPLACES {} local item(s) (a rollback snapshot is saved first)",
                    c.new, c.conflict
                ),
            };
            lines.push(Line::raw(""));
            lines.push(Line::styled(format!("  {}: {what}", g.label()), choice_style(plan.choice(*g))));
        }
        lines
    }

    fn details_lines(&self, g: Group, compact: bool) -> Vec<Line<'static>> {
        let Some(plan) = &self.plan else { return Vec::new() };
        let mut head = vec![Span::styled(format!("  {}  ", g.label()), Style::default().add_modifier(Modifier::BOLD))];
        head.extend(segmented(plan.choice(g), true));
        let mut lines = vec![Line::from(head)];
        lines.push(Line::styled(
            "  + new  ! conflict  ~ will replace  = identical  ⊘ protected  ⚙ executable  ⚠ no credential",
            dim(),
        ));
        let items = plan.group_items(g);
        let name_w = items.iter().map(|i| i.name.chars().count()).max().unwrap_or(0).min(28);
        for item in &items {
            lines.extend(item_lines(item, name_w, compact));
        }
        if items.is_empty() {
            lines.push(Line::styled("  (nothing in this section)", dim()));
        }
        lines
    }

    fn plan_lines(&self) -> Vec<Line<'static>> {
        let Some(plan) = &self.plan else { return Vec::new() };
        let t = plan.totals();
        let mut lines = vec![Line::from(vec![
            Span::styled(format!("  + {} to add", t.adds), Style::default().fg(Color::Green)),
            Span::raw("   "),
            Span::styled(
                format!("~ {} to replace", t.replaces),
                if t.replaces > 0 { Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD) } else { Style::default() },
            ),
            Span::raw(format!("   = {} kept unchanged   – {} section(s) skipped", t.kept, t.skipped_groups)),
        ])];
        for g in &self.groups {
            let c = plan.choice(*g);
            let items = plan.group_items(*g);
            let n = |o: Outcome| items.iter().filter(|i| i.outcome == o).count();
            let detail = match c {
                Choice::Skip => format!("{} item(s) not imported", items.len()),
                _ => format!("{} add, {} replace, {} kept", n(Outcome::Added), n(Outcome::Replaced), n(Outcome::Kept)),
            };
            lines.push(Line::from(vec![
                Span::raw(format!("    {}: ", g.label())),
                Span::styled(c.as_str().to_string(), choice_style(c)),
                Span::styled(format!(" — {detail}"), dim()),
            ]));
        }
        lines.push(Line::raw(""));
        lines.push(Line::raw("  Nothing local is deleted; unrelated items are left alone."));
        if t.replaces > 0 {
            lines.push(Line::styled(
                format!(
                    "  ⟲ Before anything is replaced, an encrypted rollback snapshot of the {} item(s) is saved in {}",
                    t.replaces,
                    self.snapshot_dir.display()
                ),
                Style::default().fg(Color::Cyan),
            ));
        }
        if plan.installs_executable() {
            lines.push(Line::styled(
                "  ⚠ LIVE executable configuration (skills, MCP servers, profile hooks/extensions/verify) is installed. \
                 Nothing runs now; it takes effect on the next reload/restart. Only import backups you trust.",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
        }
        let missing = plan.missing_credentials();
        if !missing.is_empty() {
            let names: Vec<String> = missing.iter().map(|(k, n)| format!("{k} `{n}`")).collect();
            lines.push(Line::styled(
                format!("  ⚠ Added without a credential (set one afterwards): {}", names.join(", ")),
                Style::default().fg(Color::Yellow),
            ));
        }
        if !plan.includes_secrets() {
            lines.push(Line::styled(
                format!("  ⚠ {}", crate::backup::NO_SECRETS_NOTE.trim()),
                Style::default().fg(Color::Yellow),
            ));
        }
        if plan.writes_profiles() {
            lines.push(Line::styled("  No profile is activated; trust/sudo/memory-disclosure settings are never imported.", dim()));
        }
        for note in plan.notes() {
            lines.push(Line::styled(format!("  {note}"), dim()));
        }
        if t.adds + t.replaces == 0 {
            lines.push(Line::styled("  Nothing would be written with these choices.", Style::default().fg(Color::Yellow)));
        }
        lines
    }

    fn plan_buttons(&self) -> Line<'static> {
        let overwrite = self.replaces() > 0;
        let import = if overwrite { "Import…" } else { "Import" };
        Line::from(vec![
            Span::raw("  "),
            button("Back", self.focus == PlanButton::Back, Color::Cyan),
            Span::raw("  "),
            button("Cancel", self.focus == PlanButton::Cancel, Color::Cyan),
            Span::raw("  "),
            button(import, self.focus == PlanButton::Import, if overwrite { Color::Yellow } else { Color::Green }),
        ])
    }

    fn confirm_lines(&self) -> Vec<Line<'static>> {
        let Some(plan) = &self.plan else { return Vec::new() };
        let replaced: Vec<String> = self
            .groups
            .iter()
            .flat_map(|g| plan.group_items(*g))
            .filter(|i| i.outcome == Outcome::Replaced)
            .map(|i| format!("{} `{}`", i.kind, i.name))
            .collect();
        let mut shown = replaced.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
        if replaced.len() > 8 {
            shown.push_str(&format!(", … ({} more)", replaced.len() - 8));
        }
        vec![
            Line::styled(
                format!("  Replace {} local item(s)?", replaced.len()),
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            ),
            Line::raw(format!("  {shown}")),
            Line::raw(""),
            Line::raw(format!(
                "  Their current versions are first saved as an encrypted rollback snapshot in {}.",
                self.snapshot_dir.display()
            )),
        ]
    }

    fn done_lines(&self) -> Vec<Line<'static>> {
        let Some(f) = &self.finished else { return Vec::new() };
        let mut lines = vec![if f.ok {
            Line::styled("  ✓ Import complete", Style::default().fg(Color::Green).add_modifier(Modifier::BOLD))
        } else {
            Line::styled("  ✗ Import failed", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD))
        }];
        if let Some(p) = &f.snapshot {
            lines.push(Line::styled(format!("  Rollback snapshot: {}", p.display()), Style::default().fg(Color::Cyan)));
        }
        for l in &f.lines {
            if f.snapshot.is_some() && l.starts_with("Rollback snapshot") {
                continue;
            }
            lines.push(Line::raw(format!("  {l}")));
        }
        if !f.follow_ups.is_empty() {
            lines.push(Line::raw(""));
            lines.push(Line::styled("  Next steps:", Style::default().add_modifier(Modifier::BOLD)));
            lines.extend(f.follow_ups.iter().map(|l| Line::raw(format!("   • {l}"))));
        }
        if f.ok && !f.lines.iter().any(|l| l.contains("not reloaded")) {
            lines.push(Line::styled("  Nothing was reloaded or activated in this session.", dim()));
        }
        lines
    }
}

/// Actionable steps after a successful apply of `plan`.
fn follow_ups(plan: &ImportPlan) -> Vec<String> {
    let mut out = Vec::new();
    for (kind, name) in plan.missing_credentials() {
        out.push(match kind {
            "account" => format!("account `{name}` has no key: run /account edit {name}"),
            _ => format!("profile `{name}` has no key file: run /profile edit {name}"),
        });
    }
    if plan.installs_executable() {
        out.push("skills/MCP servers/profile hooks take effect after /reload or a restart".into());
    }
    out
}

fn choice_style(c: Choice) -> Style {
    match c {
        Choice::Skip => dim(),
        Choice::Merge => Style::default().fg(Color::Green),
        Choice::Overwrite => Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    }
}

/// `skip | merge | overwrite`, the current choice highlighted.
fn segmented(current: Choice, active: bool) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for (i, c) in [Choice::Skip, Choice::Merge, Choice::Overwrite].into_iter().enumerate() {
        if i > 0 {
            out.push(Span::styled("│", dim()));
        }
        let text = format!(" {} {} ", if c == current { "●" } else { "○" }, c.as_str());
        let style = if c == current {
            let base = choice_style(c).add_modifier(Modifier::BOLD);
            if active { base.add_modifier(Modifier::REVERSED) } else { base }
        } else {
            dim()
        };
        out.push(Span::styled(text, style));
    }
    out
}

fn confirm_buttons(yes: bool) -> Line<'static> {
    Line::from(vec![
        Span::raw("  "),
        button("Cancel", !yes, Color::Cyan),
        Span::raw("  "),
        button("Overwrite & import", yes, Color::Yellow),
    ])
}

fn item_lines(item: &PlanItem, name_w: usize, compact: bool) -> Vec<Line<'static>> {
    let (icon, status, style) = match (&item.status, item.outcome) {
        (ItemStatus::Conflict, Outcome::Replaced) => ("~", "conflict · will replace".to_string(), Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
        (ItemStatus::Conflict, Outcome::Skipped) => ("!", "conflict · skipped".to_string(), dim()),
        (ItemStatus::Conflict, _) => ("!", "conflict · yours kept".to_string(), Style::default().fg(Color::Magenta)),
        (ItemStatus::New, Outcome::Skipped) => ("+", "new · skipped".to_string(), dim()),
        (ItemStatus::New, _) => ("+", "new · will add".to_string(), Style::default().fg(Color::Green)),
        (ItemStatus::Identical, _) => ("=", "identical · unchanged".to_string(), dim()),
        (ItemStatus::Protected(why), _) => ("⊘", format!("protected · {why}"), dim()),
    };
    let mut flags = String::new();
    if item.executable {
        flags.push_str(" ⚙");
    }
    if item.missing_credential {
        flags.push_str(" ⚠ no credential");
    }
    let note = if item.note.is_empty() || item.outcome == Outcome::Skipped || item.missing_credential { String::new() } else { format!(" — {}", item.note) };
    let name: String = if item.name.chars().count() > 28 { item.name.chars().take(27).chain(['…']).collect() } else { item.name.clone() };
    if compact {
        vec![
            Line::from(vec![
                Span::styled(format!("  {icon} "), style),
                Span::raw(format!("{} {name}", item.kind)),
                Span::styled(flags.clone(), Style::default().fg(Color::Yellow)),
            ]),
            Line::styled(format!("      {status}{note}"), style),
        ]
    } else {
        vec![Line::from(vec![
            Span::styled(format!("  {icon} "), style),
            Span::raw(format!("{:<10} {:<name_w$} ", item.kind, name)),
            Span::styled(status, style),
            Span::styled(flags, Style::default().fg(Color::Yellow)),
            Span::styled(note, dim()),
        ])]
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::backup::cli::{parse_words, Prompt};
    use std::fs;

    const PW: &str = "synthetic-password-1";

    fn write(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// A backup of a home with a default profile, a key-less account, a
    /// skill and a memory entry; a destination where the profile and the
    /// skill already exist with different content.
    pub(crate) struct Fixture {
        _src: tempfile::TempDir,
        _out: tempfile::TempDir,
        pub(crate) dst: tempfile::TempDir,
        pub(crate) cwd: tempfile::TempDir,
        pub(crate) file: PathBuf,
    }

    pub(crate) fn fixture() -> Fixture {
        let src = tempfile::tempdir().unwrap();
        let s = src.path();
        write(&s.join("config.toml"), "model = \"m-imported\"\nbase_url = \"https://x.example.invalid/v1\"\napi_key_file = \"~/.nanopi/api_key\"\n");
        write(&s.join("api_key"), "SYNTHETIC-SECRET-KEY-VALUE");
        write(&s.join("accounts/acme-1.key"), "SYNTHETIC-ACCOUNT-SECRET");
        write(
            &s.join("accounts.toml"),
            "[accounts.acme]\nbase_url = \"https://acme.example.invalid/v1\"\nkey_source = \"file\"\nkey_file = \"accounts/acme-1.key\"\n",
        );
        write(&s.join("skills/alpha/SKILL.md"), "---\nname: alpha\ndescription: synthetic\n---\nimported\n");
        write(&s.join("skills/beta/SKILL.md"), "---\nname: beta\ndescription: synthetic\n---\nbody\n");
        let out = tempfile::tempdir().unwrap();
        let report = crate::backup::export_with_iterations(
            s,
            out.path(),
            "b",
            &crate::backup::ExportOptions::without_secrets(), // no secrets
            PW,
            crate::backup::crypto::MIN_ITERATIONS,
            &mut |_| {},
        )
        .unwrap();
        let dst = tempfile::tempdir().unwrap();
        let d = dst.path();
        write(&d.join("config.toml"), "model = \"mine\"\napi_key_file = \"~/.nanopi/api_key\"\n");
        write(&d.join("api_key"), "LOCAL-KEY");
        write(&d.join("skills/alpha/SKILL.md"), "mine");
        Fixture { _src: src, _out: out, dst, cwd: tempfile::tempdir().unwrap(), file: report.path }
    }

    fn prompt(f: &Fixture) -> Prompt {
        let words = vec!["import".to_string(), f.file.display().to_string()];
        let request = parse_words(&words, f.cwd.path()).unwrap();
        Prompt::new(f.dst.path(), request).with_iterations(crate::backup::crypto::MIN_ITERATIONS).interactive_review()
    }

    pub(crate) fn open(f: &Fixture) -> (Prompt, ImportView) {
        let mut p = prompt(f);
        match p.answer(PW) {
            crate::backup::cli::Reply::Ask(lines) => assert!(lines.is_empty(), "{lines:?}"),
            crate::backup::cli::Reply::Done { lines, .. } => panic!("{lines:?}"),
        }
        let plan = p.take_review().expect("plan handed to the review");
        let view = ImportView::new(plan, &f.file, f.cwd.path());
        (p, view)
    }

    pub(crate) fn render(view: &ImportView, w: u16, h: u16) -> String {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        view.draw(&mut buf, area);
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() { out.extend(tree(&p)); } else { out.push((p.clone(), fs::read(&p).unwrap_or_default())); }
        }
        out.sort();
        out
    }

    fn snapshot_files(dir: &Path) -> Vec<String> {
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn sections_list_counts_and_choices_change_with_arrows() {
        let f = fixture();
        let (_p, mut v) = open(&f);
        let text = render(&v, 110, 20);
        assert!(text.contains("Profiles & accounts") && text.contains("Skills & MCP servers"), "{text}");
        assert!(text.contains("1 new · 1 conflict"), "{text}");
        assert!(text.contains("● merge") && text.contains("Review plan"), "{text}");
        assert!(text.contains("Esc cancel"), "hints visible: {text}");
        assert_eq!(v.choice(Group::Profiles), Some(Choice::Merge));
        v.handle_key(key(KeyCode::Right));
        assert_eq!(v.choice(Group::Profiles), Some(Choice::Overwrite));
        v.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(v.choice(Group::Profiles), Some(Choice::Skip));
        v.handle_key(key(KeyCode::Left));
        assert_eq!(v.choice(Group::Profiles), Some(Choice::Overwrite));
        v.handle_key(key(KeyCode::Down));
        v.handle_key(key(KeyCode::Left));
        assert_eq!(v.choice(Group::Skills), Some(Choice::Skip));
        assert_eq!(v.choice(Group::Profiles), Some(Choice::Overwrite));
        let text = render(&v, 110, 20);
        assert!(text.contains("REPLACES") || text.contains("skip: nothing"), "{text}");
        // Wrapping navigation reaches "Review plan" and back.
        v.handle_key(key(KeyCode::Up));
        v.handle_key(key(KeyCode::Up));
        assert!(render(&v, 110, 20).contains("▸ Review plan"));
    }

    #[test]
    fn details_show_statuses_without_secrets() {
        let f = fixture();
        let (_p, mut v) = open(&f);
        v.handle_key(key(KeyCode::Down)); // Skills
        v.handle_key(key(KeyCode::Enter));
        assert_eq!(v.screen(), &Screen::Details(Group::Skills));
        let text = render(&v, 110, 20);
        assert!(text.contains("! skill") && text.contains("alpha") && text.contains("conflict · yours kept"), "{text}");
        assert!(text.contains("+ skill") && text.contains("beta") && text.contains("new · will add"), "{text}");
        assert!(text.contains("⚙"), "executable flag: {text}");
        v.handle_key(key(KeyCode::Right)); // overwrite from details
        let text = render(&v, 110, 20);
        assert!(text.contains("~ skill") && text.contains("will replace"), "{text}");
        v.handle_key(key(KeyCode::Esc));
        assert_eq!(v.screen(), &Screen::Sections);
        // Profiles: account without a key is flagged; no key or config text anywhere.
        v.handle_key(key(KeyCode::Up));
        v.handle_key(key(KeyCode::Enter));
        let text = render(&v, 110, 20);
        assert!(text.contains("account") && text.contains("acme") && text.contains("⚠ no credential"), "{text}");
        for secret in ["SYNTHETIC-SECRET-KEY-VALUE", "SYNTHETIC-ACCOUNT-SECRET", "LOCAL-KEY", "m-imported", "https://"] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
    }

    #[test]
    fn plan_starts_on_back_and_cancel_writes_nothing() {
        let f = fixture();
        let (_p, mut v) = open(&f);
        let before = tree(f.dst.path());
        v.handle_key(key(KeyCode::Char('p')));
        assert_eq!(v.screen(), &Screen::Plan);
        assert_eq!(v.focus(), PlanButton::Back);
        let text = render(&v, 110, 24);
        assert!(text.contains("[ Back ]") && text.contains("[ Cancel ]") && text.contains("[ Import ]"), "{text}");
        assert!(text.contains("to add") && text.contains("No profile is activated"), "{text}");
        assert!(text.contains("LIVE executable"), "{text}");
        assert!(text.contains("carries no keys"), "secret-less bundle is flagged: {text}");
        assert!(text.contains("Added without a credential") && text.contains("account `acme`"), "{text}");
        // An Enter straight away goes Back, never imports.
        assert_eq!(v.handle_key(key(KeyCode::Enter)), ImportEvent::None);
        assert_eq!(v.screen(), &Screen::Sections);
        v.handle_key(key(KeyCode::Char('p')));
        v.handle_key(key(KeyCode::Right));
        assert_eq!(v.focus(), PlanButton::Cancel);
        assert_eq!(v.handle_key(key(KeyCode::Enter)), ImportEvent::Cancel);
        assert_eq!(v.transcript(), ["Backup import cancelled; nothing was written."]);
        // Esc on the sections screen cancels too.
        let (_p2, mut v2) = open(&f);
        assert_eq!(v2.handle_key(key(KeyCode::Esc)), ImportEvent::Cancel);
        assert_eq!(tree(f.dst.path()), before);
        assert!(snapshot_files(f.cwd.path()).is_empty());
    }

    #[test]
    fn held_enter_never_imports() {
        let f = fixture();
        let (_p, mut v) = open(&f);
        let mut repeat = key(KeyCode::Enter);
        repeat.kind = KeyEventKind::Repeat;
        v.handle_key(key(KeyCode::Char('p')));
        v.handle_key(key(KeyCode::Right));
        v.handle_key(key(KeyCode::Right));
        assert_eq!(v.focus(), PlanButton::Import);
        assert_eq!(v.handle_key(repeat), ImportEvent::None);
        assert_eq!(v.screen(), &Screen::Plan);
    }

    #[test]
    fn overwrite_requires_confirmation_then_applies_with_snapshot() {
        let f = fixture();
        let (mut p, mut v) = open(&f);
        v.handle_key(key(KeyCode::Down));
        v.handle_key(key(KeyCode::Right)); // Skills: overwrite
        v.handle_key(key(KeyCode::Char('p')));
        let text = render(&v, 110, 24);
        assert!(text.contains("[ Import… ]") && text.contains("rollback snapshot"), "{text}");
        v.handle_key(key(KeyCode::Tab));
        v.handle_key(key(KeyCode::Tab));
        assert_eq!(v.handle_key(key(KeyCode::Enter)), ImportEvent::None);
        assert_eq!(v.screen(), &Screen::Confirm(false));
        let text = render(&v, 110, 24);
        assert!(text.contains("Replace 1 local item(s)?") && text.contains("skill `alpha`"), "{text}");
        // Default focus is Cancel: Enter returns to the plan.
        v.handle_key(key(KeyCode::Enter));
        assert_eq!(v.screen(), &Screen::Plan);
        assert_eq!(v.handle_key(key(KeyCode::Enter)), ImportEvent::None, "focus stays on Import");
        assert_eq!(v.screen(), &Screen::Confirm(false));
        v.handle_key(key(KeyCode::Right));
        assert_eq!(v.handle_key(key(KeyCode::Enter)), ImportEvent::Apply);
        let plan = v.begin_apply().unwrap();
        assert!(v.busy());
        assert_eq!(v.handle_key(key(KeyCode::Esc)), ImportEvent::None, "no cancel while applying");
        v.set_phase("Applying the import…".into());
        assert!(render(&v, 80, 10).contains("Applying the import"));
        let result = p.apply_reviewed(plan, &mut |_| {});
        v.finish(result);
        let fin = v.finished().unwrap();
        assert!(fin.ok);
        let snap = fin.snapshot.clone().unwrap();
        assert!(snap.is_absolute() && snap.starts_with(std::path::absolute(f.cwd.path()).unwrap()));
        assert!(fs::read_to_string(f.dst.path().join("skills/alpha/SKILL.md")).unwrap().contains("imported"));
        let text = render(&v, 200, 24);
        assert!(text.contains("✓ Import complete") && text.contains(&snap.display().to_string()), "{text}");
        assert!(text.contains("/account edit acme") && text.contains("not reloaded"), "{text}");
        let t = v.transcript().join("\n");
        assert!(t.contains(&snap.display().to_string()) && t.contains("next: account `acme`"), "{t}");
        assert_eq!(v.handle_key(key(KeyCode::Enter)), ImportEvent::Close);
    }

    #[test]
    fn merge_only_imports_without_confirmation() {
        let f = fixture();
        let (mut p, mut v) = open(&f);
        v.handle_key(key(KeyCode::Char('p')));
        v.handle_key(key(KeyCode::Right));
        v.handle_key(key(KeyCode::Right));
        assert_eq!(v.handle_key(key(KeyCode::Enter)), ImportEvent::Apply);
        let plan = v.begin_apply().unwrap();
        v.finish(p.apply_reviewed(plan, &mut |_| {}));
        let fin = v.finished().unwrap();
        assert!(fin.ok && fin.snapshot.is_none(), "{:?}", fin.lines);
        assert_eq!(fs::read_to_string(f.dst.path().join("skills/alpha/SKILL.md")).unwrap(), "mine");
        assert!(f.dst.path().join("skills/beta/SKILL.md").is_file());
        assert!(snapshot_files(f.cwd.path()).is_empty());
    }

    #[test]
    #[ignore = "prints renderings for review"]
    fn print_renderings() {
        let f = fixture();
        let (_p, mut v) = open(&f);
        let show = |v: &ImportView, w, h, what: &str| println!("── {what} ({w}x{h}) ──\n{}\n", render(v, w, h));
        show(&v, 100, 14, "sections");
        show(&v, 46, 16, "sections compact");
        v.handle_key(key(KeyCode::Down));
        v.handle_key(key(KeyCode::Right));
        v.handle_key(key(KeyCode::Enter));
        show(&v, 100, 10, "details skills (overwrite)");
        v.handle_key(key(KeyCode::Esc));
        v.handle_key(key(KeyCode::Up));
        v.handle_key(key(KeyCode::Enter));
        show(&v, 100, 10, "details profiles");
        show(&v, 46, 12, "details profiles compact");
        v.handle_key(key(KeyCode::Esc));
        v.handle_key(key(KeyCode::Char('p')));
        show(&v, 100, 18, "plan");
        v.handle_key(key(KeyCode::Right));
        v.handle_key(key(KeyCode::Right));
        v.handle_key(key(KeyCode::Enter));
        show(&v, 100, 10, "confirm");
        v.handle_key(key(KeyCode::Right));
        v.handle_key(key(KeyCode::Enter));
        let plan = v.begin_apply().unwrap();
        v.set_phase("Saving the rollback snapshot…".into());
        show(&v, 100, 6, "applying");
        let mut p = _p;
        v.finish(p.apply_reviewed(plan, &mut |_| {}));
        show(&v, 100, 14, "done");
    }

    #[test]
    fn narrow_terminal_uses_compact_layout() {
        let f = fixture();
        let (_p, mut v) = open(&f);
        let text = render(&v, 50, 16);
        let lines: Vec<&str> = text.lines().collect();
        let row = lines.iter().position(|l| l.contains("Profiles & accounts")).unwrap();
        assert!(!lines[row].contains("merge"), "label on its own row: {text}");
        assert!(lines[row + 1].contains("● merge"), "{text}");
        assert!(lines.last().unwrap().contains("Esc cancel"), "{text}");
        v.handle_key(key(KeyCode::Enter));
        let text = render(&v, 50, 16);
        assert!(text.contains("new · will add") || text.contains("conflict"), "{text}");
    }
}
