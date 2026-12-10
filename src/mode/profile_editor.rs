//! Interactive `/profile edit|create` in the TUI.
//!
//! Replaces the paged "numbers/ranges/ids/filter" text prompts with a
//! dock overlay in the style of the `/backup import` review:
//!
//! 1. **Home** — one row per section with its current (draft) summary,
//!    then "Review changes". Esc leaves; with unsaved edits it asks first.
//! 2. **Orchestrator** — searchable single-select model picker grouped by
//!    account. Typing filters; Tab shows dated snapshots (an exact id
//!    always finds one).
//! 3. **Workers** / **Disabled models** — the same picker as a checklist:
//!    Space toggles, Ctrl+A selects / Ctrl+R clears what the filter shows,
//!    Enter keeps, Esc discards. An empty worker pool inherits the
//!    orchestrator. Disabled models also offer `account/*` rows and any
//!    typed `account/model` rule.
//! 4. **Work preference** — Auto / Fast / High Quality radio.
//! 5. **Decision service** — URL, model, key env var and timeout fields,
//!    validated inline with [`DecisionService::validate`]; `Remove`.
//! 6. **Review** — old → new diff, warnings, `Back` `Cancel` `Save`
//!    (focus starts on Back). Saving is done by the TUI with the same
//!    validation and write path as the text setup
//!    ([`crate::wizard::save_profile_setup`]).
//! 7. **Done** — saved path, endpoint check and activation note.
//!
//! The overlay never shows secrets: only the *name* of the decision key
//! variable, and URL userinfo is masked. Keys go through
//! [`ProfileEditor::handle_key`]; the TUI acts on the returned
//! [`EditorEvent`].

use std::collections::BTreeMap;
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget, Wrap};

use super::overlay::{button, dim, follow, frame};
use crate::config::{DecisionService, WorkPreference};
use crate::mode::agents_strip::{display_width, sanitize, truncate_to_width};
use crate::provider::latency::Stats;
use crate::wizard::{ProfileAnswers, ProfileCurrent};
use crate::worker_routing::WorkerModel;

/// Below this width rows drop the metrics column and hints shorten.
pub(crate) const COMPACT_WIDTH: u16 = 72;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Section {
    Orchestrator,
    Workers,
    Preference,
    Decision,
    Disabled,
}

const SECTIONS: [Section; 5] = [Section::Orchestrator, Section::Workers, Section::Preference, Section::Decision, Section::Disabled];

impl Section {
    fn label(self) -> &'static str {
        match self {
            Self::Orchestrator => "Orchestrator model",
            Self::Workers => "Workers",
            Self::Preference => "Work preference",
            Self::Decision => "Decision service",
            Self::Disabled => "Disabled models",
        }
    }
}

const PREFERENCES: [(WorkPreference, &str); 3] = [
    (WorkPreference::Auto, "random among eligible workers, or the decision service picks when configured"),
    (WorkPreference::Fast, "lowest measured response time first; unmeasured models sort after"),
    (WorkPreference::HighQuality, "curated Frontier models first, then all others"),
];

const FIELDS: [&str; 4] = ["Base URL", "Model", "Key env var", "Timeout ms"];
/// Decision form focus positions after the four fields.
const F_APPLY: usize = 4;
const F_REMOVE: usize = 5;
const F_BACK: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReviewButton {
    Back,
    Cancel,
    Save,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Screen {
    Home,
    /// Orchestrator, Workers or Disabled.
    Pick(Section),
    Preference,
    Decision,
    Review,
    /// Discard unsaved changes? `true` when "Discard" has focus.
    Discard(bool),
    Done,
}

/// What the TUI must do after a key.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EditorEvent {
    /// Redraw only.
    None,
    /// Close the overlay; nothing was written.
    Cancel,
    /// Validate and write [`ProfileEditor::answers`], then call
    /// [`ProfileEditor::finish`].
    Save,
    /// The result was seen; close the overlay.
    Close,
}

/// Outcome of a successful save, for the Done screen.
#[derive(Clone, Debug)]
pub(crate) struct Saved {
    pub(crate) path: PathBuf,
    /// The orchestrator id whose account and key were resolved before
    /// writing; `None` when the orchestrator was unchanged.
    pub(crate) checked: Option<String>,
    /// The profile is the active one, so this session reloads from it.
    pub(crate) active: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    Header { account: String, count: usize },
    Model(usize),
    /// `account/*`, a typed rule or an entry not in the catalogue.
    Rule(String),
}

impl Row {
    fn selectable(&self) -> bool {
        !matches!(self, Row::Header { .. })
    }
}

#[derive(Default)]
struct Picker {
    query: String,
    show_hidden: bool,
    /// Index into the selectable rows.
    cursor: usize,
    /// Orchestrator: the highlighted choice. Multi: the working set.
    chosen: Vec<String>,
}

#[derive(Default)]
struct Form {
    fields: [String; 4],
    focus: usize,
    error: Option<String>,
}

impl Form {
    fn from(d: Option<&DecisionService>) -> Self {
        let mut f = Self::default();
        if let Some(d) = d {
            f.fields = [
                d.base_url.clone(),
                d.model.clone().unwrap_or_default(),
                d.key_env.clone().unwrap_or_default(),
                d.timeout_ms.map(|t| t.to_string()).unwrap_or_default(),
            ];
        }
        f
    }

    fn empty(&self) -> bool {
        self.fields.iter().all(|f| f.trim().is_empty())
    }

    /// The service the fields describe; `Ok(None)` when all are empty.
    fn build(&self) -> Result<Option<DecisionService>, String> {
        if self.empty() {
            return Ok(None);
        }
        let [url, model, key, timeout] = self.fields.each_ref().map(|f| f.trim());
        let timeout_ms = if timeout.is_empty() {
            None
        } else {
            Some(timeout.parse::<u64>().map_err(|_| "Timeout must be whole milliseconds (50-30000), or empty for the default".to_string())?)
        };
        let d = DecisionService {
            base_url: url.into(),
            model: (!model.is_empty()).then(|| model.to_string()),
            key_env: (!key.is_empty()).then(|| key.to_string()),
            timeout_ms,
        };
        d.validate().map_err(|e| e.replace("[orchestrator.decision] ", "Decision service "))?;
        Ok(Some(d))
    }
}

pub(crate) struct ProfileEditor {
    name: String,
    create: bool,
    models: Vec<WorkerModel>,
    hidden: Vec<bool>,
    latency: BTreeMap<String, Stats>,
    current: ProfileCurrent,
    // Draft.
    model: Option<String>,
    pool: Vec<String>,
    preference: WorkPreference,
    decision: Option<DecisionService>,
    disabled: Vec<String>,
    // View.
    screen: Screen,
    cursor: usize,
    picker: Picker,
    form: Form,
    pref_cursor: usize,
    focus: ReviewButton,
    scroll: usize,
    error: Option<String>,
    saved: Option<Saved>,
}

fn ctrl(k: &KeyEvent, c: char) -> bool {
    k.code == KeyCode::Char(c) && k.modifiers.contains(KeyModifiers::CONTROL)
}

/// Typed text: a character without Ctrl/Alt.
fn typed(k: &KeyEvent) -> Option<char> {
    match k.code {
        KeyCode::Char(c) if !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) && !c.is_control() => Some(c),
        _ => None,
    }
}

/// `scheme://user:pass@host/…` → `scheme://•••@host/…`: never echo
/// credentials someone pasted into the URL field.
fn mask_userinfo(url: &str) -> String {
    let Some(start) = url.find("://").map(|i| i + 3) else { return url.to_string() };
    let rest = &url[start..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..end].rfind('@') {
        Some(at) => format!("{}•••{}", &url[..start], &rest[at..]),
        None => url.to_string(),
    }
}

fn same_set(a: &[String], b: &[String]) -> bool {
    let mut a: Vec<&String> = a.iter().collect();
    let mut b: Vec<&String> = b.iter().collect();
    a.sort();
    a.dedup();
    b.sort();
    b.dedup();
    a == b
}

fn list_summary(items: &[String], max: usize) -> String {
    let shown: Vec<String> = items.iter().take(max).map(|s| sanitize(s)).collect();
    let more = items.len().saturating_sub(max);
    if more > 0 { format!("{} +{more} more", shown.join(", ")) } else { shown.join(", ") }
}

fn rule_matches(rule: &str, m: &WorkerModel) -> bool {
    rule == m.id || rule.parse::<crate::account::ModelRef>().is_ok_and(|r| r.matches(&m.account, &m.model, ""))
}

impl ProfileEditor {
    pub(crate) fn new(name: String, create: bool, models: Vec<WorkerModel>, current: ProfileCurrent) -> Self {
        let (models, hidden) = crate::wizard::ordered_catalogue(models);
        let model = current.model.clone();
        let pool = current.pool.clone().unwrap_or_default();
        let preference = current.preference.unwrap_or(WorkPreference::Auto);
        let decision = current.decision.clone();
        let disabled = current.disabled.clone();
        Self {
            name,
            create,
            models,
            hidden,
            latency: BTreeMap::new(),
            current,
            model,
            pool,
            preference,
            decision,
            disabled,
            screen: Screen::Home,
            cursor: 0,
            picker: Picker::default(),
            form: Form::default(),
            pref_cursor: 0,
            focus: ReviewButton::Back,
            scroll: 0,
            error: None,
            saved: None,
        }
    }

    pub(crate) fn with_latency(mut self, stats: BTreeMap<String, Stats>) -> Self {
        self.latency = stats;
        self
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn create(&self) -> bool {
        self.create
    }

    #[cfg(test)]
    pub(crate) fn screen(&self) -> &Screen {
        &self.screen
    }

    #[cfg(test)]
    pub(crate) fn focus(&self) -> ReviewButton {
        self.focus
    }

    /// Height the overlay would like for `term_rows`.
    pub(crate) fn wanted_height(term_rows: u16, min: u16) -> u16 {
        super::overlay::wanted_height(term_rows, min)
    }

    // ── draft state ──────────────────────────────────────────────────

    fn pool_changed(&self) -> bool {
        !same_set(&self.pool, self.current.pool.as_deref().unwrap_or_default())
    }

    fn changed(&self, s: Section) -> bool {
        match s {
            Section::Orchestrator => self.model != self.current.model,
            Section::Workers => self.pool_changed(),
            // An unset preference saves as Auto; only a real choice is an edit.
            Section::Preference => self.preference != self.current.preference.unwrap_or(WorkPreference::Auto),
            Section::Decision => self.decision != self.current.decision,
            Section::Disabled => !same_set(&self.disabled, &self.current.disabled),
        }
    }

    /// Unsaved edits that Esc would discard.
    pub(crate) fn dirty(&self) -> bool {
        SECTIONS.iter().any(|&s| self.changed(s))
    }

    /// Problems that block saving.
    fn errors(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.model.is_none() {
            out.push("Choose an orchestrator model".into());
        }
        out
    }

    /// Non-blocking notes shown on the review screen.
    fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.decision.is_some() && self.preference != WorkPreference::Auto {
            out.push(format!("The decision service is kept but only consulted with Auto (preference is {}).", self.preference.label()));
        }
        let disabled_by = |id: &str| -> Option<&String> {
            let m = self.models.iter().find(|m| m.id == id)?;
            self.disabled.iter().find(|r| rule_matches(r, m))
        };
        if let Some(model) = &self.model {
            if let Some(rule) = disabled_by(model) {
                out.push(format!("The orchestrator {} matches disabled rule {}.", sanitize(model), sanitize(rule)));
            }
        }
        let blocked: Vec<String> = self.pool.iter().filter(|id| disabled_by(id).is_some()).cloned().collect();
        if !blocked.is_empty() {
            out.push(format!("Disabled rules block worker(s) {}; they are never picked.", list_summary(&blocked, 4)));
        }
        let unknown: Vec<String> = self.pool.iter().filter(|id| !id.ends_with("/*") && !self.models.iter().any(|m| &m.id == *id)).cloned().collect();
        if !unknown.is_empty() {
            out.push(format!("Not in current discovery (kept as typed): {}.", list_summary(&unknown, 4)));
        }
        if self.pool.is_empty() {
            out.push("No worker pool: workers inherit the orchestrator model only.".into());
        }
        out
    }

    /// The answers to save, with the same keep/replace semantics as the
    /// text setup: `None` keeps a stored value.
    pub(crate) fn answers(&self) -> Result<ProfileAnswers, String> {
        if let Some(e) = self.errors().into_iter().next() {
            return Err(e);
        }
        let model = if self.create || self.changed(Section::Orchestrator) { self.model.clone() } else { None };
        let pool = (self.create || self.pool_changed()).then(|| self.pool.clone());
        let decision = self.changed(Section::Decision).then(|| self.decision.clone());
        let disabled = self.changed(Section::Disabled).then(|| {
            let mut d = self.disabled.clone();
            d.sort();
            d.dedup();
            d
        });
        Ok(ProfileAnswers { model, pool, decision, preference: self.preference, disabled })
    }

    /// Catalogue order, then entries the catalogue does not list.
    fn ordered(&self, set: &[String]) -> Vec<String> {
        let mut out: Vec<String> = self.models.iter().filter(|m| set.contains(&m.id)).map(|m| m.id.clone()).collect();
        for s in set {
            if !out.contains(s) {
                out.push(s.clone());
            }
        }
        out
    }

    // ── keys ─────────────────────────────────────────────────────────

    pub(crate) fn handle_key(&mut self, k: KeyEvent) -> EditorEvent {
        if k.kind == KeyEventKind::Release {
            return EditorEvent::None;
        }
        // A held Enter must never walk through screens into a save.
        if k.kind == KeyEventKind::Repeat && k.code == KeyCode::Enter {
            return EditorEvent::None;
        }
        if ctrl(&k, 'c') {
            return if self.screen == Screen::Done { EditorEvent::Close } else { EditorEvent::Cancel };
        }
        match self.screen.clone() {
            Screen::Home => return self.home_key(k),
            Screen::Pick(s) => self.pick_key(s, k),
            Screen::Preference => self.preference_key(k),
            Screen::Decision => self.decision_key(k),
            Screen::Review => return self.review_key(k),
            Screen::Discard(yes) => match k.code {
                KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => self.screen = Screen::Discard(!yes),
                KeyCode::Esc => self.screen = Screen::Home,
                KeyCode::Enter if yes => return EditorEvent::Cancel,
                KeyCode::Enter => self.screen = Screen::Home,
                _ => {}
            },
            Screen::Done => {
                if matches!(k.code, KeyCode::Enter | KeyCode::Esc | KeyCode::Char('q')) {
                    return EditorEvent::Close;
                }
            }
        }
        EditorEvent::None
    }

    fn home_key(&mut self, k: KeyEvent) -> EditorEvent {
        let rows = SECTIONS.len() + 1;
        match k.code {
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => self.cursor = (self.cursor + rows - 1) % rows,
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => self.cursor = (self.cursor + 1) % rows,
            KeyCode::Enter if self.cursor < SECTIONS.len() => self.open(SECTIONS[self.cursor]),
            KeyCode::Enter | KeyCode::Char('r') => self.open_review(),
            KeyCode::Esc | KeyCode::Char('q') => {
                if self.dirty() {
                    self.screen = Screen::Discard(false);
                } else {
                    return EditorEvent::Cancel;
                }
            }
            _ => {}
        }
        EditorEvent::None
    }

    fn open(&mut self, s: Section) {
        self.error = None;
        match s {
            Section::Orchestrator | Section::Workers | Section::Disabled => {
                let chosen = match s {
                    Section::Orchestrator => self.model.iter().cloned().collect(),
                    Section::Workers => self.pool.clone(),
                    _ => self.disabled.clone(),
                };
                self.picker = Picker { chosen, ..Picker::default() };
                // Start on what is configured today, not on model #1.
                let rows = self.rows(s);
                let first = self.selectable(&rows).iter().position(|&r| match &rows[r] {
                    Row::Model(i) => self.picker.chosen.contains(&self.models[*i].id),
                    Row::Rule(rule) => self.picker.chosen.contains(rule),
                    Row::Header { .. } => false,
                });
                self.picker.cursor = first.unwrap_or(0);
                self.screen = Screen::Pick(s);
            }
            Section::Preference => {
                self.pref_cursor = PREFERENCES.iter().position(|(p, _)| *p == self.preference).unwrap_or(0);
                self.screen = Screen::Preference;
            }
            Section::Decision => {
                self.form = Form::from(self.decision.as_ref());
                self.screen = Screen::Decision;
            }
        }
    }

    fn open_review(&mut self) {
        self.scroll = 0;
        self.focus = ReviewButton::Back;
        self.error = None;
        self.screen = Screen::Review;
    }

    fn back_home(&mut self) {
        self.error = None;
        self.screen = Screen::Home;
    }

    fn picker_multi(s: Section) -> bool {
        s != Section::Orchestrator
    }

    fn pick_key(&mut self, s: Section, k: KeyEvent) {
        let multi = Self::picker_multi(s);
        let rows = self.rows(s);
        let sel = self.selectable(&rows);
        let n = sel.len();
        let at = sel.get(self.picker.cursor.min(n.saturating_sub(1))).map(|&r| rows[r].clone());
        if ctrl(&k, 'u') {
            self.set_query(String::new());
            return;
        }
        if multi && ctrl(&k, 'a') {
            for r in &rows {
                if let Row::Model(i) = r {
                    let id = self.models[*i].id.clone();
                    if !self.picker.chosen.contains(&id) {
                        self.picker.chosen.push(id);
                    }
                }
            }
            return;
        }
        if multi && ctrl(&k, 'r') {
            let shown: Vec<String> = rows.iter().filter_map(|r| self.row_key(r)).collect();
            self.picker.chosen.retain(|c| !shown.contains(c));
            return;
        }
        match k.code {
            KeyCode::Up => self.picker.cursor = self.picker.cursor.min(n.saturating_sub(1)).saturating_sub(1),
            KeyCode::Down => self.picker.cursor = (self.picker.cursor + 1).min(n.saturating_sub(1)),
            KeyCode::PageUp => self.picker.cursor = self.picker.cursor.saturating_sub(10),
            KeyCode::PageDown => self.picker.cursor = (self.picker.cursor + 10).min(n.saturating_sub(1)),
            KeyCode::Home => self.picker.cursor = 0,
            KeyCode::End => self.picker.cursor = n.saturating_sub(1),
            KeyCode::Tab => {
                self.picker.show_hidden = !self.picker.show_hidden;
                self.picker.cursor = 0;
            }
            KeyCode::Backspace => {
                let mut q = self.picker.query.clone();
                q.pop();
                self.set_query(q);
            }
            KeyCode::Esc if !self.picker.query.is_empty() => self.set_query(String::new()),
            KeyCode::Esc => self.back_home(),
            KeyCode::Char(' ') if multi && k.modifiers.is_empty() => {
                if let Some(key) = at.as_ref().and_then(|r| self.row_key(r)) {
                    match self.picker.chosen.iter().position(|c| *c == key) {
                        Some(p) => {
                            self.picker.chosen.remove(p);
                        }
                        None => self.picker.chosen.push(key),
                    }
                }
            }
            KeyCode::Enter if multi => {
                let chosen = self.ordered(&self.picker.chosen);
                if s == Section::Workers {
                    self.pool = chosen;
                } else {
                    self.disabled = chosen;
                }
                self.back_home();
            }
            KeyCode::Enter | KeyCode::Char(' ') => match at {
                Some(Row::Model(i)) => {
                    self.model = Some(self.models[i].id.clone());
                    self.back_home();
                }
                _ => self.error = Some("Move to a model, then press Enter".into()),
            },
            _ => {
                if let Some(c) = typed(&k) {
                    let mut q = self.picker.query.clone();
                    q.push(c);
                    self.set_query(q);
                }
            }
        }
    }

    fn set_query(&mut self, q: String) {
        self.picker.query = q;
        self.picker.cursor = 0;
        self.error = None;
    }

    /// The string a selectable row stands for.
    fn row_key(&self, r: &Row) -> Option<String> {
        match r {
            Row::Model(i) => Some(self.models[*i].id.clone()),
            Row::Rule(s) => Some(s.clone()),
            Row::Header { .. } => None,
        }
    }

    fn selectable(&self, rows: &[Row]) -> Vec<usize> {
        rows.iter().enumerate().filter(|(_, r)| r.selectable()).map(|(i, _)| i).collect()
    }

    /// Visible catalogue indices for the current filter.
    fn visible(&self) -> Vec<usize> {
        let q = self.picker.query.trim().to_lowercase();
        let hit = |i: usize| q.is_empty() || self.models[i].id.to_lowercase().contains(&q);
        let exact = |i: usize| !q.is_empty() && (self.models[i].id.to_lowercase() == q || self.models[i].model.to_lowercase() == q);
        let n = self.models.len();
        let shown: Vec<usize> = (0..n).filter(|&i| hit(i) && (!self.hidden[i] || self.picker.show_hidden || exact(i))).collect();
        if shown.is_empty() && !q.is_empty() {
            // Only snapshots match: show them rather than nothing.
            return (0..n).filter(|&i| hit(i)).collect();
        }
        shown
    }

    fn rows(&self, s: Section) -> Vec<Row> {
        let visible = self.visible();
        let q = self.picker.query.trim().to_lowercase();
        let mut out = Vec::new();
        let mut listed: Vec<String> = Vec::new();
        let mut last: Option<&str> = None;
        for &i in &visible {
            let account = self.models[i].account.as_str();
            if last != Some(account) {
                let count = visible.iter().filter(|&&j| self.models[j].account == account).count();
                out.push(Row::Header { account: account.to_string(), count });
                if s == Section::Disabled {
                    let rule = format!("{account}/*");
                    listed.push(rule.clone());
                    out.push(Row::Rule(rule));
                }
                last = Some(account);
            }
            listed.push(self.models[i].id.clone());
            out.push(Row::Model(i));
        }
        if s == Section::Orchestrator {
            return out;
        }
        // Entries the catalogue does not list (wildcards, stale ids) stay
        // visible so they can be kept or removed; a typed account/model
        // can be added.
        let mut other: Vec<String> = self
            .picker
            .chosen
            .iter()
            .filter(|c| !listed.contains(c) && !self.models.iter().any(|m| &m.id == *c))
            .filter(|c| q.is_empty() || c.to_lowercase().contains(&q))
            .cloned()
            .collect();
        let typed = self.picker.query.trim();
        if typed.parse::<crate::account::ModelRef>().is_ok_and(|r| r.account().is_some())
            && !listed.iter().any(|l| l == typed)
            && !other.iter().any(|o| o == typed)
        {
            other.push(typed.to_string());
        }
        if !other.is_empty() {
            out.push(Row::Header { account: "other / typed".into(), count: other.len() });
            out.extend(other.into_iter().map(Row::Rule));
        }
        out
    }

    fn preference_key(&mut self, k: KeyEvent) {
        let n = PREFERENCES.len();
        match k.code {
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => self.pref_cursor = (self.pref_cursor + n - 1) % n,
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => self.pref_cursor = (self.pref_cursor + 1) % n,
            KeyCode::Enter | KeyCode::Char(' ') => {
                self.preference = PREFERENCES[self.pref_cursor].0;
                self.back_home();
            }
            KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('q') => self.back_home(),
            _ => {}
        }
    }

    fn decision_key(&mut self, k: KeyEvent) {
        let f = &mut self.form;
        let on_field = f.focus < FIELDS.len();
        if ctrl(&k, 'u') && on_field {
            f.fields[f.focus].clear();
            f.error = None;
            return;
        }
        match k.code {
            KeyCode::Esc => self.back_home(),
            KeyCode::Up | KeyCode::BackTab => f.focus = (f.focus + F_BACK) % (F_BACK + 1),
            KeyCode::Down | KeyCode::Tab => f.focus = (f.focus + 1) % (F_BACK + 1),
            KeyCode::Left if !on_field => f.focus = (f.focus - 1).max(F_APPLY),
            KeyCode::Right if !on_field => f.focus = (f.focus + 1).min(F_BACK),
            KeyCode::Backspace if on_field => {
                f.fields[f.focus].pop();
                f.error = None;
            }
            KeyCode::Enter if on_field => f.focus += 1,
            KeyCode::Enter if f.focus == F_APPLY => match f.build() {
                Ok(d) => {
                    self.decision = d;
                    self.back_home();
                }
                Err(e) => f.error = Some(e),
            },
            KeyCode::Enter if f.focus == F_REMOVE => {
                self.decision = None;
                self.back_home();
            }
            KeyCode::Enter => self.back_home(),
            _ => {
                if let (true, Some(c)) = (on_field, typed(&k)) {
                    f.fields[f.focus].push(c);
                    f.error = None;
                }
            }
        }
    }

    fn review_key(&mut self, k: KeyEvent) -> EditorEvent {
        match k.code {
            KeyCode::Left | KeyCode::BackTab => {
                self.focus = match self.focus {
                    ReviewButton::Back | ReviewButton::Cancel => ReviewButton::Back,
                    ReviewButton::Save => ReviewButton::Cancel,
                }
            }
            KeyCode::Right | KeyCode::Tab => {
                self.focus = match self.focus {
                    ReviewButton::Back => ReviewButton::Cancel,
                    ReviewButton::Cancel | ReviewButton::Save => ReviewButton::Save,
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll += 1,
            KeyCode::Esc | KeyCode::Backspace => self.back_home(),
            KeyCode::Enter => match self.focus {
                ReviewButton::Back => self.back_home(),
                ReviewButton::Cancel => return EditorEvent::Cancel,
                ReviewButton::Save => match self.errors().into_iter().next() {
                    Some(e) => self.error = Some(e),
                    None => return EditorEvent::Save,
                },
            },
            _ => {}
        }
        EditorEvent::None
    }

    /// Bracketed paste: into the filter or the focused form field (first
    /// line only, control characters dropped).
    pub(crate) fn paste(&mut self, text: &str) {
        let line: String = text.lines().next().unwrap_or("").chars().filter(|c| !c.is_control()).collect();
        match self.screen {
            Screen::Pick(_) => {
                let q = format!("{}{}", self.picker.query, line.trim());
                self.set_query(q);
            }
            Screen::Decision if self.form.focus < FIELDS.len() => {
                self.form.fields[self.form.focus].push_str(line.trim());
                self.form.error = None;
            }
            _ => {}
        }
    }

    /// Record the save result: success shows Done; a failure returns to
    /// the review with the reason.
    pub(crate) fn finish(&mut self, result: Result<Saved, String>) {
        match result {
            Ok(saved) => {
                self.saved = Some(saved);
                self.screen = Screen::Done;
            }
            Err(e) => {
                self.error = Some(e);
                self.focus = ReviewButton::Back;
                self.screen = Screen::Review;
            }
        }
    }

    /// Lines for scrollback once the overlay closes.
    pub(crate) fn transcript(&self) -> Vec<String> {
        let name = &self.name;
        match &self.saved {
            Some(s) => {
                let mut lines = vec![format!("Profile `{name}` saved to {}", s.path.display())];
                if !s.active {
                    lines.push(format!("Activate it with /profile use {name}"));
                }
                lines
            }
            None if self.create => vec![format!("Profile `{name}` not created; nothing saved.")],
            None => vec!["Profile selection/edit cancelled; nothing saved.".into()],
        }
    }

    // ── drawing ──────────────────────────────────────────────────────

    pub(crate) fn draw(&self, buf: &mut Buffer, area: Rect) {
        let compact = area.width < COMPACT_WIDTH;
        let tag = if self.create { "New profile" } else { "Edit profile" };
        let subtitle = format!("{} · {}", sanitize(&self.name), self.step_label());
        let Some(mut body) = frame(buf, area, tag, &subtitle, &self.hints(compact)) else { return };
        if let Screen::Pick(s) = self.screen {
            self.draw_picker(s, buf, body, compact);
            return;
        }
        let footer = match self.screen {
            Screen::Review => Some(self.review_buttons()),
            Screen::Discard(yes) => Some(Line::from(vec![
                Span::raw("  "),
                button("Keep editing", !yes, Color::Cyan),
                Span::raw("  "),
                button("Discard changes", yes, Color::Yellow),
            ])),
            Screen::Decision => Some(self.form_buttons()),
            _ => None,
        };
        if let Some(f) = footer {
            if body.height >= 2 {
                Paragraph::new(f).render(Rect { y: body.bottom() - 1, height: 1, ..body }, buf);
                body.height -= 1;
            }
        }
        let (lines, cursor_line) = match self.screen {
            Screen::Home => self.home_lines(compact),
            Screen::Preference => self.preference_lines(compact),
            Screen::Decision => (self.decision_lines(compact), None),
            Screen::Review => (self.review_lines(), None),
            Screen::Discard(_) => (self.discard_lines(), None),
            Screen::Done => (self.done_lines(), None),
            Screen::Pick(_) => unreachable!("drawn above"),
        };
        let visible = body.height as usize;
        let scroll = match cursor_line {
            Some(c) => follow(c, visible),
            None => self.scroll.min(lines.len().saturating_sub(visible)),
        };
        let mut p = Paragraph::new(lines).scroll((scroll as u16, 0));
        if matches!(self.screen, Screen::Review | Screen::Done | Screen::Discard(_)) || compact {
            p = p.wrap(Wrap { trim: false });
        }
        p.render(body, buf);
    }

    fn step_label(&self) -> &'static str {
        match self.screen {
            Screen::Home => "choose a section · nothing is written yet",
            Screen::Pick(Section::Orchestrator) => "orchestrator model",
            Screen::Pick(Section::Workers) => "worker pool",
            Screen::Pick(_) => "disabled models",
            Screen::Preference => "work preference",
            Screen::Decision => "decision service (Auto only)",
            Screen::Review => "review changes · nothing is written yet",
            Screen::Discard(_) => "discard changes?",
            Screen::Done => "saved",
        }
    }

    fn hints(&self, compact: bool) -> String {
        let h = match (&self.screen, compact) {
            (Screen::Home, false) => "↑↓ move · Enter edit section / review · r review · Esc close (asks if unsaved)",
            (Screen::Home, true) => "↑↓ move · Enter open · r review · Esc close",
            (Screen::Pick(Section::Orchestrator), false) => "type to filter · ↑↓ move · Enter choose · Tab snapshots · Ctrl+U clear · Esc back",
            (Screen::Pick(Section::Orchestrator), true) => "type filter · ↑↓ · Enter choose · Tab snap · Esc",
            (Screen::Pick(_), false) => "type to filter · ↑↓ · Space toggle · ^A select shown · ^R clear shown · Tab snapshots · Enter done · Esc discard",
            (Screen::Pick(_), true) => "filter · Space toggle · ^A/^R shown · Enter done · Esc",
            (Screen::Preference, _) => "↑↓ move · Enter/Space choose · Esc back",
            (Screen::Decision, false) => "Tab/↑↓ field · type to edit · Ctrl+U clear field · Enter next/activate · Esc back (discard)",
            (Screen::Decision, true) => "Tab field · Enter next · ^U clear · Esc back",
            (Screen::Review, false) => "←→/Tab choose action · Enter activate · ↑↓ scroll · Esc back",
            (Screen::Review, true) => "←→ action · Enter · Esc back",
            (Screen::Discard(_), _) => "←→ choose · Enter activate · Esc keep editing",
            (Screen::Done, _) => "Enter/Esc close",
        };
        h.to_string()
    }

    fn summary(&self, s: Section) -> String {
        match s {
            Section::Orchestrator => self.model.as_deref().map_or_else(|| "not chosen".into(), sanitize),
            Section::Workers if self.pool.is_empty() => "inherit orchestrator (no pool)".into(),
            Section::Workers => format!("{} selected: {}", self.pool.len(), list_summary(&self.pool, 3)),
            Section::Preference => self.preference.label().into(),
            Section::Decision => {
                let base = match &self.decision {
                    None => "none (Auto picks at random)".to_string(),
                    Some(d) => format!(
                        "{}{}",
                        sanitize(&d.display()),
                        d.key_env.as_deref().map(|k| format!(" · key ${}", sanitize(k))).unwrap_or_default()
                    ),
                };
                if self.preference != WorkPreference::Auto && self.decision.is_some() { format!("{base} · unused unless Auto") } else { base }
            }
            Section::Disabled if self.disabled.is_empty() => "none".into(),
            Section::Disabled => format!("{}: {}", self.disabled.len(), list_summary(&self.disabled, 3)),
        }
    }

    fn home_lines(&self, compact: bool) -> (Vec<Line<'static>>, Option<usize>) {
        let intro = if self.create { "  Set up the new profile, then review and save:" } else { "  Choose a section to edit, then review and save:" };
        let mut lines = vec![Line::styled(intro, dim()), Line::raw("")];
        let mut cursor_line = 0;
        let label_w = SECTIONS.iter().map(|s| s.label().len()).max().unwrap_or(0);
        for (i, s) in SECTIONS.iter().enumerate() {
            let on = i == self.cursor;
            if on {
                cursor_line = lines.len() + usize::from(compact);
            }
            let marker = Span::styled(if on { " ▸ " } else { "   " }, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD));
            let changed = self.changed(*s);
            let mark = Span::styled(if changed { "● " } else { "  " }, Style::default().fg(Color::Yellow));
            let label_style = if on { Style::default().add_modifier(Modifier::BOLD) } else { Style::default() };
            let summary_style = if self.model.is_none() && *s == Section::Orchestrator { Style::default().fg(Color::Yellow) } else { dim() };
            if compact {
                lines.push(Line::from(vec![marker, mark, Span::styled(s.label().to_string(), label_style)]));
                lines.push(Line::styled(format!("       {}", self.summary(*s)), summary_style));
            } else {
                lines.push(Line::from(vec![
                    marker,
                    mark,
                    Span::styled(format!("{:<label_w$}  ", s.label()), label_style),
                    Span::styled(self.summary(*s), summary_style),
                ]));
            }
        }
        let on = self.cursor == SECTIONS.len();
        lines.push(Line::raw(""));
        if on {
            cursor_line = lines.len();
        }
        lines.push(Line::from(vec![
            Span::styled(if on { " ▸ " } else { "   " }, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(
                "Review changes →",
                if on { Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD) } else { Style::default().fg(Color::Cyan) },
            ),
        ]));
        if self.dirty() {
            lines.push(Line::styled("  ● edited, not saved yet", Style::default().fg(Color::Yellow)));
        }
        (lines, Some(cursor_line))
    }

    /// Marks for a model row: what it is configured as today and in the
    /// draft; inside a checklist, its working set counts as the draft.
    fn marks(&self, m: &WorkerModel, s: Section) -> Vec<Span<'static>> {
        let pool = if s == Section::Workers { &self.picker.chosen } else { &self.pool };
        let disabled = if s == Section::Disabled { &self.picker.chosen } else { &self.disabled };
        let mut out = Vec::new();
        let mut push = |t: &str, c: Color| {
            out.push(Span::styled(format!(" {t}"), Style::default().fg(c)));
        };
        if self.current.model.as_deref() == Some(m.id.as_str()) {
            push("current", Color::Cyan);
        }
        if self.model.as_deref() == Some(m.id.as_str()) && self.model != self.current.model {
            push("new orchestrator", Color::Cyan);
        }
        if s != Section::Workers && pool.contains(&m.id) {
            push("worker", Color::Green);
        }
        if let Some(rule) = disabled.iter().find(|r| rule_matches(r, m)) {
            if rule == &m.id { push("disabled", Color::Red) } else { push(&format!("disabled via {}", sanitize(rule)), Color::Red) }
        }
        out
    }

    fn metrics(&self, m: &WorkerModel) -> String {
        let mut s = crate::models::picker_metrics(&m.model, m.tags, self.latency.get(&m.id).and_then(Stats::mean_complete_us));
        if let Some(n) = m.context {
            s.push_str(&if n >= 1000 { format!(" · {}k ctx", n / 1000) } else { format!(" · {n} ctx") });
        }
        let caps: Vec<&str> = [(m.tags.tools, "tools"), (m.tags.vision, "vision"), (m.tags.reasoning, "reasoning")]
            .into_iter()
            .filter_map(|(v, l)| (v == Some(true)).then_some(l))
            .collect();
        if !caps.is_empty() {
            s.push_str(&format!(" · {}", caps.join(", ")));
        }
        s
    }

    fn draw_picker(&self, s: Section, buf: &mut Buffer, body: Rect, compact: bool) {
        let multi = Self::picker_multi(s);
        let rows = self.rows(s);
        let sel = self.selectable(&rows);
        let cursor = self.picker.cursor.min(sel.len().saturating_sub(1));
        let cursor_row = sel.get(cursor).copied();
        // Pinned top: filter and selection.
        let shown = rows.iter().filter(|r| matches!(r, Row::Model(_))).count();
        let hidden = self.hidden.iter().filter(|h| **h).count();
        let mut filter = vec![
            Span::styled("  Filter: ", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(format!("{}▏", sanitize(&self.picker.query)), Style::default().fg(Color::Cyan)),
            Span::styled(format!("  {shown} of {} models", self.models.len()), dim()),
        ];
        if hidden > 0 && !compact {
            let what = if self.picker.show_hidden { format!(" · {hidden} dated snapshots shown (Tab hides)") } else { format!(" · {hidden} dated snapshots hidden (Tab shows)") };
            filter.push(Span::styled(what, dim()));
        }
        let pinned = if multi {
            let n = self.picker.chosen.len();
            let what = match (s, n) {
                (Section::Workers, 0) => "none → workers inherit the orchestrator model".to_string(),
                (Section::Disabled, 0) => "none → nothing is disabled".to_string(),
                _ => list_summary(&self.ordered(&self.picker.chosen), if compact { 2 } else { 4 }),
            };
            Line::from(vec![
                Span::styled(format!("  Selected: {n}"), Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)),
                Span::styled(format!(" · {what}"), dim()),
            ])
        } else {
            let cur = self.current.model.as_deref().map_or_else(|| "none".into(), sanitize);
            let new = self.model.as_deref().map_or_else(|| "not chosen".into(), sanitize);
            Line::from(vec![
                Span::styled("  Current: ", Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(cur, Style::default().fg(Color::Cyan)),
                Span::styled(format!("  → draft: {new}"), dim()),
            ])
        };
        let mut y = body.y;
        let bottom = body.bottom();
        let put = |line: Line<'static>, y: &mut u16, buf: &mut Buffer| {
            if *y < bottom {
                Paragraph::new(line).render(Rect { y: *y, height: 1, ..body }, buf);
                *y += 1;
            }
        };
        put(Line::from(filter), &mut y, buf);
        put(pinned, &mut y, buf);
        // Pinned bottom: details of the highlighted row (or an error).
        let detail = if let Some(e) = &self.error {
            Line::styled(format!("  {e}"), Style::default().fg(Color::Red))
        } else {
            match cursor_row.map(|r| &rows[r]) {
                Some(Row::Model(i)) => {
                    let m = &self.models[*i];
                    Line::from(vec![
                        Span::styled(format!("  {}", sanitize(&m.id)), Style::default().add_modifier(Modifier::BOLD)),
                        Span::styled(format!("  {}", self.metrics(m)), dim()),
                    ])
                }
                Some(Row::Rule(r)) if r.ends_with("/*") => Line::styled(format!("  {} — every model of this account", sanitize(r)), dim()),
                Some(Row::Rule(r)) => Line::styled(format!("  {} — not in current discovery; kept as typed", sanitize(r)), dim()),
                _ if self.picker.query.is_empty() => Line::styled("  No models discovered. Add an account with /account add, then /model refresh.", dim()),
                _ => Line::styled("  No model matches the filter (Ctrl+U clears it).", Style::default().fg(Color::Yellow)),
            }
        };
        let list_h = bottom.saturating_sub(y).saturating_sub(1);
        if list_h == 0 {
            put(detail, &mut y, buf);
            return;
        }
        let name_w = rows
            .iter()
            .filter_map(|r| match r {
                Row::Model(i) => Some(display_width(&self.models[*i].model)),
                _ => None,
            })
            .max()
            .unwrap_or(0)
            .min(if compact { 24 } else { 36 });
        let mut lines: Vec<Line<'static>> = Vec::with_capacity(rows.len());
        let mut cursor_line = 0;
        for (ri, r) in rows.iter().enumerate() {
            let on = Some(ri) == cursor_row;
            if on {
                cursor_line = lines.len();
            }
            let marker = Span::styled(if on { " ▸ " } else { "   " }, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD));
            let row_style = if on { Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED) } else { Style::default() };
            let check = |key: &str| -> Span<'static> {
                let picked = self.picker.chosen.iter().any(|c| c == key);
                let text = match (multi, picked) {
                    (true, true) => "[x] ",
                    (true, false) => "[ ] ",
                    (false, true) => "(•) ",
                    (false, false) => "( ) ",
                };
                Span::styled(text, if picked { Style::default().fg(Color::Green).add_modifier(Modifier::BOLD) } else { dim() })
            };
            match r {
                Row::Header { account, count } => lines.push(Line::styled(
                    format!("  [{}] {count} model{}", sanitize(account), if *count == 1 { "" } else { "s" }),
                    Style::default().fg(Color::Magenta),
                )),
                Row::Rule(rule) => {
                    let label = if rule.ends_with("/*") { format!("{} (all models)", sanitize(rule)) } else { sanitize(rule) };
                    lines.push(Line::from(vec![marker, check(rule), Span::styled(label, row_style)]));
                }
                Row::Model(i) => {
                    let m = &self.models[*i];
                    let name = sanitize(&m.model);
                    let name = if display_width(&name) > name_w { format!("{}…", truncate_to_width(&name, name_w.saturating_sub(1))) } else { name };
                    let pad = name_w.saturating_sub(display_width(&name));
                    let mut spans = vec![marker, check(&m.id), Span::styled(format!("{name}{}", " ".repeat(pad)), row_style)];
                    if self.hidden[*i] {
                        spans.push(Span::styled(" snapshot", dim()));
                    }
                    if !compact {
                        spans.push(Span::styled(format!("  {}", self.metrics(m)), dim()));
                    }
                    spans.extend(self.marks(m, s));
                    lines.push(Line::from(spans));
                }
            }
        }
        let list_area = Rect { y, height: list_h, ..body };
        let scroll = follow(cursor_line, list_h as usize);
        Paragraph::new(lines).scroll((scroll as u16, 0)).render(list_area, buf);
        let mut y = list_area.bottom();
        put(detail, &mut y, buf);
    }

    fn preference_lines(&self, compact: bool) -> (Vec<Line<'static>>, Option<usize>) {
        let mut lines = vec![Line::styled("  How workers are picked for delegated tasks (the orchestrator is never chosen by this):", dim()), Line::raw("")];
        let mut cursor_line = 0;
        for (i, (p, why)) in PREFERENCES.iter().enumerate() {
            let on = i == self.pref_cursor;
            if on {
                cursor_line = lines.len();
            }
            let picked = *p == self.preference;
            let marker = Span::styled(if on { " ▸ " } else { "   " }, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD));
            let radio = Span::styled(if picked { "(•) " } else { "( ) " }, if picked { Style::default().fg(Color::Green) } else { dim() });
            let label = Span::styled(format!("{:<13}", p.label()), if on { Style::default().add_modifier(Modifier::BOLD) } else { Style::default() });
            if compact {
                lines.push(Line::from(vec![marker, radio, label]));
                lines.push(Line::styled(format!("       {why}"), dim()));
            } else {
                lines.push(Line::from(vec![marker, radio, label, Span::styled(format!(" {why}"), dim())]));
            }
        }
        if self.decision.is_some() {
            lines.push(Line::raw(""));
            lines.push(Line::styled("  A decision service is configured; it is only consulted with Auto.", dim()));
        }
        (lines, Some(cursor_line))
    }

    fn decision_lines(&self, compact: bool) -> Vec<Line<'static>> {
        let f = &self.form;
        let mut lines = vec![Line::styled(
            if compact { "  Optional SystemOne picker for Auto." } else { "  Optional SystemOne service that picks among eligible workers when the preference is Auto." },
            dim(),
        )];
        let label_w = FIELDS.iter().map(|l| l.len()).max().unwrap_or(0);
        for (i, label) in FIELDS.iter().enumerate() {
            let on = f.focus == i;
            let raw = &f.fields[i];
            let value = if i == 0 { mask_userinfo(raw) } else { raw.clone() };
            let value = sanitize(&value);
            let placeholder = match i {
                0 => "https://decision.example",
                1 => "optional; leave empty (a self-hosted SystemOne rejects other ids)",
                2 => "optional, e.g. DECISION_API_KEY (the name, never the key)",
                _ => "optional, 50-30000 (default 3000)",
            };
            let mut spans = vec![
                Span::styled(if on { " ▸ " } else { "   " }, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                Span::styled(format!("{label:<label_w$}  "), if on { Style::default().add_modifier(Modifier::BOLD) } else { Style::default() }),
            ];
            if value.is_empty() && !on {
                spans.push(Span::styled(placeholder.to_string(), dim()));
            } else {
                spans.push(Span::styled(value, Style::default().fg(Color::Cyan)));
                if on {
                    spans.push(Span::styled("▏", Style::default().fg(Color::Cyan)));
                }
            }
            if i == 2 && !raw.trim().is_empty() && !compact {
                let set = std::env::var_os(raw.trim()).is_some();
                spans.push(Span::styled(if set { "  (set in this environment)" } else { "  (not set in this environment)" }, dim()));
            }
            lines.push(Line::from(spans));
        }
        lines.push(Line::raw(""));
        let status = match (&f.error, f.build()) {
            (Some(e), _) => Line::styled(format!("  ✗ {e}"), Style::default().fg(Color::Red)),
            (None, Err(e)) => Line::styled(format!("  … {e}"), Style::default().fg(Color::Yellow)),
            (None, Ok(None)) => Line::styled("  Empty: Apply (or Remove) leaves no decision service; Auto picks at random.", dim()),
            (None, Ok(Some(d))) => Line::styled(format!("  ✓ valid: {}", sanitize(&d.display())), Style::default().fg(Color::Green)),
        };
        lines.push(status);
        if self.preference != WorkPreference::Auto {
            lines.push(Line::styled(format!("  Note: preference is {}; this is only used with Auto.", self.preference.label()), dim()));
        }
        lines
    }

    fn form_buttons(&self) -> Line<'static> {
        let f = self.form.focus;
        Line::from(vec![
            Span::raw("  "),
            button("Apply", f == F_APPLY, Color::Green),
            Span::raw("  "),
            button("Remove service", f == F_REMOVE, Color::Yellow),
            Span::raw("  "),
            button("Back", f == F_BACK, Color::Cyan),
        ])
    }

    fn decision_text(d: Option<&DecisionService>) -> String {
        d.map_or_else(
            || "none".into(),
            |d| {
                let mut s = sanitize(&d.display());
                if let Some(k) = &d.key_env {
                    s.push_str(&format!(" · key ${}", sanitize(k)));
                }
                if let Some(t) = d.timeout_ms {
                    s.push_str(&format!(" · {t} ms"));
                }
                s
            },
        )
    }

    fn review_lines(&self) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let none = || "none".to_string();
        let diffs: Vec<(Section, String, String)> = vec![
            (Section::Orchestrator, self.current.model.as_deref().map_or_else(none, sanitize), self.model.as_deref().map_or_else(none, sanitize)),
            (
                Section::Workers,
                self.current.pool.as_deref().filter(|p| !p.is_empty()).map_or_else(|| "inherit orchestrator".into(), |p| list_summary(p, 6)),
                if self.pool.is_empty() { "inherit orchestrator".into() } else { list_summary(&self.pool, 6) },
            ),
            (Section::Preference, self.current.preference.map_or_else(|| "unset (Auto)".into(), |p| p.label().into()), self.preference.label().into()),
            (Section::Decision, Self::decision_text(self.current.decision.as_ref()), Self::decision_text(self.decision.as_ref())),
            (
                Section::Disabled,
                if self.current.disabled.is_empty() { none() } else { list_summary(&self.current.disabled, 6) },
                if self.disabled.is_empty() { none() } else { list_summary(&self.disabled, 6) },
            ),
        ];
        let mut changed = 0;
        for (s, old, new) in diffs {
            let differs = self.changed(s);
            if differs || self.create {
                changed += usize::from(differs);
                lines.push(Line::from(vec![
                    Span::styled(format!("  {}: ", s.label()), Style::default().add_modifier(Modifier::BOLD)),
                    Span::styled(if self.create { String::new() } else { format!("{old} → ") }, dim()),
                    Span::styled(new, Style::default().fg(if differs { Color::Yellow } else { Color::Reset })),
                ]));
            } else {
                lines.push(Line::from(vec![Span::styled(format!("  {}: ", s.label()), dim()), Span::styled(format!("{new} (unchanged)"), dim())]));
            }
        }
        lines.push(Line::raw(""));
        if changed == 0 && !self.create {
            lines.push(Line::styled("  No changes. Save rewrites the same routing (and reloads it if this profile is active).", dim()));
        }
        for e in self.errors() {
            lines.push(Line::styled(format!("  ✗ {e} (Back → Orchestrator model)"), Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)));
        }
        for w in self.warnings() {
            lines.push(Line::styled(format!("  ⚠ {w}"), Style::default().fg(Color::Yellow)));
        }
        lines.push(Line::styled(
            "  Save checks the orchestrator's account and key (no network probe), then writes the profile's routing keys.",
            dim(),
        ));
        if self.create {
            lines.push(Line::styled("  The new profile is not activated; use /profile use afterwards.", dim()));
        }
        if let Some(e) = &self.error {
            lines.push(Line::raw(""));
            lines.push(Line::styled(format!("  ✗ Not saved: {e}"), Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)));
        }
        lines
    }

    fn review_buttons(&self) -> Line<'static> {
        let blocked = !self.errors().is_empty();
        Line::from(vec![
            Span::raw("  "),
            button("Back", self.focus == ReviewButton::Back, Color::Cyan),
            Span::raw("  "),
            button("Cancel", self.focus == ReviewButton::Cancel, Color::Cyan),
            Span::raw("  "),
            button("Save", self.focus == ReviewButton::Save, if blocked { Color::DarkGray } else { Color::Green }),
        ])
    }

    fn discard_lines(&self) -> Vec<Line<'static>> {
        let edited: Vec<&str> = SECTIONS.iter().filter(|s| self.changed(**s)).map(|s| s.label()).collect();
        vec![
            Line::styled("  Discard unsaved changes?", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
            Line::raw(format!("  Edited: {}", edited.join(", "))),
            Line::raw(""),
            Line::styled("  Nothing has been written to disk.", dim()),
        ]
    }

    fn done_lines(&self) -> Vec<Line<'static>> {
        let Some(s) = &self.saved else { return Vec::new() };
        let mut lines = vec![
            Line::styled(format!("  ✓ Profile `{}` saved", sanitize(&self.name)), Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)),
            Line::styled(format!("  Path: {}", s.path.display()), Style::default().fg(Color::Cyan)),
        ];
        lines.push(Line::raw(match &s.checked {
            Some(m) => format!("  Endpoint check: {} resolves to a configured account and key (no network probe).", sanitize(m)),
            None => "  Endpoint check: orchestrator unchanged; not rechecked.".into(),
        }));
        lines.push(Line::raw(if s.active {
            "  Active profile: this session reloads its endpoint and routing (details in the transcript).".to_string()
        } else {
            format!("  Not active in this session. Activate it with /profile use {}", sanitize(&self.name))
        }));
        lines
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl_key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn typ(e: &mut ProfileEditor, s: &str) {
        for c in s.chars() {
            e.handle_key(key(KeyCode::Char(c)));
        }
    }

    fn wm(id: &str, tier: Option<crate::models::Tier>) -> WorkerModel {
        let (account, model) = id.split_once('/').unwrap();
        let mut tags = crate::models::Tags::EMPTY;
        tags.tier = tier;
        tags.tools = Some(true);
        WorkerModel { id: id.into(), account: account.into(), model: model.into(), tags, context: Some(200_000), max_difficulty: crate::worker_routing::default_max_difficulty(model) }
    }

    pub(crate) fn catalogue() -> Vec<WorkerModel> {
        use crate::models::Tier;
        vec![
            wm("office/claude-opus-5-5-20261130", Some(Tier::Frontier)),
            wm("office/claude-opus-5-5", None),
            wm("office/gpt-4.1", Some(Tier::Mid)),
            wm("office/claude-haiku-4-5", Some(Tier::Small)),
            wm("home/qwen3-max", Some(Tier::Mid)),
            wm("home/glm-5", Some(Tier::Mid)),
        ]
    }

    pub(crate) fn editor() -> ProfileEditor {
        ProfileEditor::new(
            "work".into(),
            false,
            catalogue(),
            ProfileCurrent {
                model: Some("office/claude-opus-5-5".into()),
                pool: Some(vec!["home/qwen3-max".into()]),
                decision: None,
                preference: Some(WorkPreference::Auto),
                disabled: vec![],
            },
        )
    }

    pub(crate) fn render(e: &ProfileEditor, w: u16, h: u16) -> String {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        e.draw(&mut buf, area);
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn home_lists_sections_with_summaries_and_hints() {
        let e = editor();
        let text = render(&e, 110, 20);
        for want in ["Orchestrator model", "office/claude-opus-5-5", "Workers", "1 selected: home/qwen3-max", "Work preference", "Auto",
            "Decision service", "none (Auto picks at random)", "Disabled models", "Review changes", "Esc close"] {
            assert!(text.contains(want), "missing {want:?}:\n{text}");
        }
        assert!(!e.dirty());
        // Narrow terminals stack summaries and keep the hints.
        let narrow = render(&e, 44, 20);
        assert!(narrow.contains("Orchestrator model") && narrow.contains("Esc close"), "{narrow}");
        assert!(narrow.lines().all(|l| display_width(l) <= 44));
    }

    #[test]
    fn clean_esc_cancels_but_dirty_esc_asks_first() {
        let mut e = editor();
        assert_eq!(e.handle_key(key(KeyCode::Esc)), EditorEvent::Cancel);
        // Edit the preference: Down×2 to Work preference, Enter, Down (Fast), Enter.
        e.handle_key(key(KeyCode::Down));
        e.handle_key(key(KeyCode::Down));
        e.handle_key(key(KeyCode::Enter));
        assert_eq!(e.screen(), &Screen::Preference);
        e.handle_key(key(KeyCode::Down));
        e.handle_key(key(KeyCode::Enter));
        assert_eq!(e.screen(), &Screen::Home);
        assert!(e.dirty());
        assert!(render(&e, 110, 20).contains("● edited"));
        assert_eq!(e.handle_key(key(KeyCode::Esc)), EditorEvent::None);
        assert_eq!(e.screen(), &Screen::Discard(false));
        // Enter on the default "Keep editing" returns home.
        e.handle_key(key(KeyCode::Enter));
        assert_eq!(e.screen(), &Screen::Home);
        e.handle_key(key(KeyCode::Esc));
        e.handle_key(key(KeyCode::Right));
        assert_eq!(e.handle_key(key(KeyCode::Enter)), EditorEvent::Cancel);
        assert_eq!(e.transcript(), vec!["Profile selection/edit cancelled; nothing saved.".to_string()]);
    }

    #[test]
    fn orchestrator_picker_filters_by_typing_and_hides_snapshots() {
        let mut e = editor();
        e.handle_key(key(KeyCode::Enter));
        assert_eq!(e.screen(), &Screen::Pick(Section::Orchestrator));
        let text = render(&e, 120, 24);
        assert!(text.contains("[office]") && text.contains("[home]"), "{text}");
        assert!(text.contains("(•) claude-opus-5-5") && text.contains("current"), "{text}");
        assert!(text.contains("Frontier") && text.contains("200k ctx"), "{text}");
        assert!(!text.contains("claude-opus-5-5-20261130"), "snapshot hidden: {text}");
        assert!(text.contains("1 dated snapshots hidden"), "{text}");
        // Tab reveals snapshots; an exact id finds one too.
        e.handle_key(key(KeyCode::Tab));
        assert!(render(&e, 120, 24).contains("claude-opus-5-5-20261130"));
        e.handle_key(key(KeyCode::Tab));
        typ(&mut e, "claude-opus-5-5-20261130");
        let text = render(&e, 120, 24);
        assert!(text.contains("claude-opus-5-5-20261130") && text.contains("1 of 6 models"), "{text}");
        // Filter by typing, Enter chooses — no numbers involved.
        e.handle_key(ctrl_key('u'));
        typ(&mut e, "glm");
        let text = render(&e, 120, 24);
        assert!(text.contains("glm-5") && !text.contains("qwen3-max"), "{text}");
        e.handle_key(key(KeyCode::Enter));
        assert_eq!(e.screen(), &Screen::Home);
        assert!(render(&e, 120, 24).contains("home/glm-5"));
        let a = e.answers().unwrap();
        assert_eq!(a.model.as_deref(), Some("home/glm-5"));
        assert!(a.pool.is_none() && a.decision.is_none() && a.disabled.is_none());
    }

    #[test]
    fn untouched_editor_keeps_everything() {
        let e = editor();
        let a = e.answers().unwrap();
        assert!(a.model.is_none() && a.pool.is_none() && a.decision.is_none() && a.disabled.is_none());
        assert_eq!(a.preference, WorkPreference::Auto);
    }

    #[test]
    fn workers_checklist_toggles_bulk_actions_and_discards_on_esc() {
        let mut e = editor();
        e.handle_key(key(KeyCode::Down));
        e.handle_key(key(KeyCode::Enter));
        assert_eq!(e.screen(), &Screen::Pick(Section::Workers));
        let text = render(&e, 120, 24);
        assert!(text.contains("Selected: 1") && text.contains("[x] qwen3-max"), "{text}");
        // The cursor opens on the selected worker; Space unticks it.
        e.handle_key(key(KeyCode::Char(' ')));
        assert!(render(&e, 120, 24).contains("Selected: 0 · none → workers inherit the orchestrator model"));
        // Select every shown model of a filter, then clear the filter.
        typ(&mut e, "claude");
        e.handle_key(ctrl_key('a'));
        assert!(render(&e, 120, 24).contains("Selected: 2"), "opus + haiku (snapshot hidden)");
        e.handle_key(ctrl_key('u'));
        let text = render(&e, 120, 24);
        assert!(text.contains("[x] claude-opus-5-5") && text.contains("[x] claude-haiku-4-5") && text.contains("[ ] gpt-4.1"), "{text}");
        // Esc with no filter discards the working set.
        e.handle_key(key(KeyCode::Esc));
        assert_eq!(e.screen(), &Screen::Home);
        assert!(!e.dirty());
        // Again, and keep it with Enter.
        e.handle_key(key(KeyCode::Enter));
        typ(&mut e, "claude");
        e.handle_key(ctrl_key('a'));
        e.handle_key(key(KeyCode::Esc)); // clears the filter only
        assert_eq!(e.screen(), &Screen::Pick(Section::Workers));
        e.handle_key(key(KeyCode::Enter));
        let a = e.answers().unwrap();
        assert_eq!(a.pool.unwrap(), vec!["office/claude-opus-5-5", "office/claude-haiku-4-5", "home/qwen3-max"]);
        // Ctrl+R on an empty filter clears the pool → inherit orchestrator.
        e.handle_key(key(KeyCode::Enter));
        e.handle_key(ctrl_key('r'));
        e.handle_key(key(KeyCode::Enter));
        assert_eq!(e.answers().unwrap().pool, Some(vec![]));
        assert!(render(&e, 120, 24).contains("inherit orchestrator (no pool)"));
    }

    #[test]
    fn workers_keep_entries_outside_the_catalogue() {
        let mut e = editor();
        e.current.pool = Some(vec!["home/qwen3-max".into(), "lab/*".into()]);
        e.pool = e.current.pool.clone().unwrap();
        e.handle_key(key(KeyCode::Down));
        e.handle_key(key(KeyCode::Enter));
        let text = render(&e, 120, 30);
        assert!(text.contains("[other / typed]") && text.contains("[x] lab/* (all models)"), "{text}");
        e.handle_key(key(KeyCode::Enter));
        assert!(!e.dirty(), "nothing changed");
    }

    #[test]
    fn disabled_models_offer_account_wildcards_and_typed_rules() {
        let mut e = editor();
        for _ in 0..4 {
            e.handle_key(key(KeyCode::Down));
        }
        e.handle_key(key(KeyCode::Enter));
        assert_eq!(e.screen(), &Screen::Pick(Section::Disabled));
        let text = render(&e, 120, 30);
        assert!(text.contains("[ ] office/* (all models)") && text.contains("[ ] home/* (all models)"), "{text}");
        // Cursor starts on the first row: office/*.
        e.handle_key(key(KeyCode::Char(' ')));
        let text = render(&e, 120, 30);
        assert!(text.contains("disabled via office/*"), "{text}");
        typ(&mut e, "lab/old-model");
        let text = render(&e, 120, 30);
        assert!(text.contains("[ ] lab/old-model"), "{text}");
        e.handle_key(key(KeyCode::Char(' ')));
        e.handle_key(key(KeyCode::Esc));
        e.handle_key(key(KeyCode::Enter));
        let a = e.answers().unwrap();
        assert_eq!(a.disabled.unwrap(), vec!["lab/old-model", "office/*"]);
        // The orchestrator is caught by office/*: warned on review.
        e.handle_key(key(KeyCode::Char('r')));
        let text = render(&e, 120, 30);
        assert!(text.contains("matches disabled rule office/*"), "{text}");
    }

    #[test]
    fn decision_form_validates_inline_and_never_echoes_credentials() {
        let mut e = editor();
        for _ in 0..3 {
            e.handle_key(key(KeyCode::Down));
        }
        e.handle_key(key(KeyCode::Enter));
        assert_eq!(e.screen(), &Screen::Decision);
        typ(&mut e, "https://user:hunter2@decide.example");
        let text = render(&e, 120, 24);
        assert!(!text.contains("hunter2") && text.contains("https://•••@decide.example"), "{text}");
        assert!(text.contains("must not contain credentials"), "{text}");
        e.handle_key(ctrl_key('u'));
        typ(&mut e, "https://decide.example");
        e.handle_key(key(KeyCode::Enter)); // → model
        typ(&mut e, "jev-1");
        e.handle_key(key(KeyCode::Enter)); // → key env
        typ(&mut e, "sk-not-a-name!");
        e.handle_key(key(KeyCode::Enter)); // → timeout
        typ(&mut e, "200");
        e.handle_key(key(KeyCode::Enter)); // → Apply
        e.handle_key(key(KeyCode::Enter));
        assert_eq!(e.screen(), &Screen::Decision, "invalid key env blocks Apply");
        assert!(render(&e, 120, 24).contains("key_env must name an environment variable"));
        // Fix the key env name.
        e.handle_key(key(KeyCode::Up));
        e.handle_key(key(KeyCode::Up));
        e.handle_key(ctrl_key('u'));
        typ(&mut e, "DECIDE_KEY");
        assert!(render(&e, 120, 24).contains("✓ valid: jev-1 @ decide.example"));
        e.handle_key(key(KeyCode::Tab));
        e.handle_key(key(KeyCode::Tab));
        e.handle_key(key(KeyCode::Enter));
        assert_eq!(e.screen(), &Screen::Home);
        let a = e.answers().unwrap();
        let d = a.decision.unwrap().unwrap();
        assert_eq!((d.base_url.as_str(), d.model(), d.key_env.as_deref(), d.timeout_ms), ("https://decide.example", Some("jev-1"), Some("DECIDE_KEY"), Some(200)));
        // Remove it again.
        e.handle_key(key(KeyCode::Enter));
        for _ in 0..5 {
            e.handle_key(key(KeyCode::Down));
        }
        e.handle_key(key(KeyCode::Enter));
        assert!(e.answers().unwrap().decision.is_none(), "back to the stored (none)");
    }

    #[test]
    fn decision_form_model_is_optional() {
        let f = |fields: [&str; 4]| Form { fields: fields.map(String::from), focus: 0, error: None };
        let d = f(["https://decide.example", "", "SYSTEMONE_TOKEN", ""]).build().unwrap().unwrap();
        assert_eq!((d.model.as_deref(), d.key_env.as_deref(), d.display().as_str()), (None, Some("SYSTEMONE_TOKEN"), "decide.example"));
        let d = f(["https://decide.example", "  ", "", "30000"]).build().unwrap().unwrap();
        assert_eq!((d.model, d.timeout_ms), (None, Some(30_000)));
        assert!(f(["https://decide.example", "", "", "30001"]).build().unwrap_err().contains("between 50 and 30000"));
        // A stored service without a model opens with an empty model field and round-trips.
        let stored = DecisionService { base_url: "http://h".into(), model: None, key_env: None, timeout_ms: None };
        let form = Form::from(Some(&stored));
        assert_eq!(form.fields[1], "");
        assert_eq!(form.build().unwrap(), Some(stored));
    }

    #[test]
    fn review_shows_diff_starts_on_back_and_saves() {
        let mut e = editor();
        e.handle_key(key(KeyCode::Enter));
        typ(&mut e, "glm");
        e.handle_key(key(KeyCode::Enter));
        e.handle_key(key(KeyCode::Char('r')));
        assert_eq!(e.screen(), &Screen::Review);
        assert_eq!(e.focus(), ReviewButton::Back);
        let text = render(&e, 120, 24);
        assert!(text.contains("office/claude-opus-5-5 → home/glm-5"), "{text}");
        assert!(text.contains("[ Back ]") && text.contains("[ Save ]"), "{text}");
        // Enter on Back never saves.
        assert_eq!(e.handle_key(key(KeyCode::Enter)), EditorEvent::None);
        assert_eq!(e.screen(), &Screen::Home);
        e.handle_key(key(KeyCode::Char('r')));
        e.handle_key(key(KeyCode::Right));
        e.handle_key(key(KeyCode::Right));
        // A held Enter is ignored.
        let mut held = key(KeyCode::Enter);
        held.kind = KeyEventKind::Repeat;
        assert_eq!(e.handle_key(held), EditorEvent::None);
        assert_eq!(e.handle_key(key(KeyCode::Enter)), EditorEvent::Save);
        // A failed save returns to the review with the reason.
        e.finish(Err("account `home` has no key".into()));
        assert_eq!(e.screen(), &Screen::Review);
        assert!(render(&e, 120, 24).contains("Not saved: account `home` has no key"));
        e.finish(Ok(Saved { path: "/tmp/p/config.toml".into(), checked: Some("home/glm-5".into()), active: false }));
        let text = render(&e, 120, 24);
        assert!(text.contains("Path: /tmp/p/config.toml") && text.contains("Endpoint check: home/glm-5") && text.contains("/profile use work"), "{text}");
        assert_eq!(e.handle_key(key(KeyCode::Enter)), EditorEvent::Close);
        assert_eq!(e.transcript()[0], "Profile `work` saved to /tmp/p/config.toml");
    }

    #[test]
    fn create_requires_an_orchestrator_before_save() {
        let mut e = ProfileEditor::new("fresh".into(), true, catalogue(), ProfileCurrent::default());
        let text = render(&e, 110, 20);
        assert!(text.contains("New profile") && text.contains("not chosen"), "{text}");
        e.handle_key(key(KeyCode::Char('r')));
        e.handle_key(key(KeyCode::Right));
        e.handle_key(key(KeyCode::Right));
        assert_eq!(e.handle_key(key(KeyCode::Enter)), EditorEvent::None);
        assert!(render(&e, 110, 24).contains("Choose an orchestrator model"));
        assert!(e.answers().is_err());
        e.handle_key(key(KeyCode::Esc));
        e.cursor = 0;
        e.handle_key(key(KeyCode::Enter));
        typ(&mut e, "qwen");
        e.handle_key(key(KeyCode::Enter));
        let a = e.answers().unwrap();
        assert_eq!(a.model.as_deref(), Some("home/qwen3-max"));
        assert_eq!(a.pool, Some(vec![]), "create writes the pool like the text setup");
        assert_eq!(e.transcript(), vec!["Profile `fresh` not created; nothing saved.".to_string()]);
    }

    #[test]
    fn picker_stays_usable_in_narrow_short_terminals() {
        let mut e = editor();
        e.handle_key(key(KeyCode::Down));
        e.handle_key(key(KeyCode::Enter));
        let text = render(&e, 50, 10);
        assert!(text.contains("Filter:") && text.contains("Selected: 1") && text.contains("Space toggle"), "{text}");
        assert!(text.lines().all(|l| display_width(l) <= 50));
        // The cursor row stays on screen at either end of the list.
        e.handle_key(key(KeyCode::Home));
        let text = render(&e, 50, 10);
        assert!(text.contains("▸ [ ] claude-opus-5-5"), "{text}");
        e.handle_key(key(KeyCode::End));
        let text = render(&e, 50, 10);
        assert!(text.contains("▸ [x] qwen3-max"), "{text}");
    }

    #[test]
    fn ctrl_c_cancels_and_paste_goes_to_the_focused_input() {
        let mut e = editor();
        e.handle_key(key(KeyCode::Enter));
        e.paste("qwen\nignored");
        assert!(render(&e, 120, 24).contains("Filter: qwen▏"));
        assert_eq!(e.handle_key(ctrl_key('c')), EditorEvent::Cancel);
    }
}
