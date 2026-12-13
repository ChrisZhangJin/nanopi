//! `/account` settings overlay: the account list on the left and, for the
//! selected account, three tabs — Settings (global switch, endpoint,
//! credentials, balance), Models (per-model switch and token quota) and
//! Stats. Every change is written to `accounts.toml` at once through
//! `AccountStore::set_*`, then the store is re-read.

use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use super::overlay::{dim, follow, frame};
use crate::account::{AccountStore, BALANCE_PERIODS};
use crate::mode::agents_strip::{sanitize, truncate_to_width};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tab {
    Settings,
    Models,
    Stats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Focus {
    List,
    Content,
}

/// What the TUI must do after a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PanelEvent {
    None,
    /// Close the overlay.
    Close,
    /// `accounts.toml` was written: refresh routing.
    Changed,
    /// `e`: close and open `/account edit <id>`.
    EditAccount(String),
}

/// One account in the left list plus its read-only Settings facts.
pub(crate) struct AccountRow {
    pub id: String,
    pub enabled: bool,
    pub chat_models: usize,
    pub balance: (String, Color),
    pub endpoint: String,
    pub protocol: String,
    pub credentials: &'static str,
}

/// One chat model of the selected account (Models tab).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelRow {
    pub id: String,
    pub enabled: bool,
    /// 0 = unlimited.
    pub token_limit: u64,
    pub period: String,
    /// Input + output tokens since the period start.
    pub used: u64,
}

/// Inline token_limit / period edit of one model row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelEdit {
    pub model: String,
    pub input: String,
    pub period: String,
}

pub(crate) struct AccountPanel {
    home: PathBuf,
    store: AccountStore,
    pub(crate) accounts: Vec<AccountRow>,
    pub(crate) sel: usize,
    pub(crate) focus: Focus,
    pub(crate) tab: Tab,
    pub(crate) models: Vec<ModelRow>,
    pub(crate) model_cursor: usize,
    pub(crate) edit: Option<ModelEdit>,
    pub(crate) error: Option<String>,
    note: Option<String>,
}

/// `20M`, `500k`, `1.5m`, `1_000`, `0` → tokens.
pub(crate) fn parse_tokens(s: &str) -> Result<u64, String> {
    let t: String = s.trim().chars().filter(|c| !matches!(c, '_' | ',')).collect();
    let bad = || format!("invalid token limit `{}`: use a number like 0, 500k or 20M", sanitize(s.trim()));
    if t.is_empty() {
        return Err(bad());
    }
    let (num, mult) = match t.chars().last().map(|c| c.to_ascii_lowercase()) {
        Some('k') => (&t[..t.len() - 1], 1e3),
        Some('m') => (&t[..t.len() - 1], 1e6),
        Some('g' | 'b') => (&t[..t.len() - 1], 1e9),
        _ => (t.as_str(), 1.0),
    };
    if num.is_empty() || !num.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return Err(bad());
    }
    let v: f64 = num.parse().map_err(|_| bad())?;
    let v = (v * mult).round();
    if !v.is_finite() || v < 0.0 || v > u64::MAX as f64 {
        return Err(bad());
    }
    Ok(v as u64)
}

/// Compact token count: `20M`, `1.5M`, `500k`, `999`.
pub(crate) fn human_tokens(n: u64) -> String {
    let f = |v: f64, unit: &str| {
        let s = format!("{v:.1}");
        format!("{}{unit}", s.strip_suffix(".0").unwrap_or(&s))
    };
    match n {
        n if n >= 1_000_000_000 => f(n as f64 / 1e9, "G"),
        n if n >= 1_000_000 => f(n as f64 / 1e6, "M"),
        n if n >= 1_000 => f(n as f64 / 1e3, "k"),
        n => n.to_string(),
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl AccountPanel {
    /// Load `home`'s accounts and kick off one background balance refresh.
    pub(crate) fn open(home: &Path) -> Result<Self, String> {
        let store = AccountStore::load_in(home)?;
        crate::provider::balance::refresh_in_background(home, &store);
        let mut p = Self {
            home: home.to_owned(),
            store,
            accounts: Vec::new(),
            sel: 0,
            focus: Focus::List,
            tab: Tab::Settings,
            models: Vec::new(),
            model_cursor: 0,
            edit: None,
            error: None,
            note: None,
        };
        p.rebuild();
        Ok(p)
    }

    pub(crate) fn wanted_height(term_rows: u16, min: u16) -> u16 {
        super::overlay::wanted_height(term_rows, min)
    }

    pub(crate) fn selected_id(&self) -> Option<&str> {
        self.accounts.get(self.sel).map(|a| a.id.as_str())
    }

    /// Re-read the store from disk and rebuild every row.
    fn reload(&mut self) -> Result<(), String> {
        self.store = AccountStore::load_in(&self.home)?;
        self.rebuild();
        Ok(())
    }

    fn rebuild(&mut self) {
        let labels = crate::provider::balance::labels(&self.home);
        let statuses = crate::account_ui::account_statuses(&self.home, &self.store, None, None).unwrap_or_default();
        self.accounts = self
            .store
            .accounts()
            .iter()
            .map(|(id, a)| {
                let chat = crate::discovery::snapshot(&self.home, id, a).models.iter().filter(|m| m.is_chat()).count();
                let st = statuses.iter().find(|s| &s.id == id);
                AccountRow {
                    id: id.clone(),
                    enabled: a.is_enabled(),
                    chat_models: chat,
                    balance: labels.get(id).cloned().unwrap_or_else(|| ("balance: not configured".into(), Color::DarkGray)),
                    endpoint: crate::account_ui::visible_origin(&a.base_url),
                    protocol: st.map_or_else(|| "unknown".into(), |s| s.protocol.clone()),
                    credentials: crate::account_ui::credential_source(a),
                }
            })
            .collect();
        self.sel = self.sel.min(self.accounts.len().saturating_sub(1));
        self.load_models();
    }

    /// Chat models of the selected account (discovery snapshot, plus any
    /// model that only has settings in `accounts.toml`).
    fn load_models(&mut self) {
        self.models.clear();
        let Some(id) = self.selected_id().map(str::to_owned) else { return };
        let Some(account) = self.store.accounts().get(&id) else { return };
        let mut ids: Vec<String> = crate::discovery::snapshot(&self.home, &id, account)
            .models
            .into_iter()
            .filter(|m| m.is_chat())
            .map(|m| m.id)
            .collect();
        for m in account.models.keys() {
            if !ids.contains(m) {
                ids.push(m.clone());
            }
        }
        let path = crate::stats::db_path_in(&self.home);
        let db = path
            .exists()
            .then(|| crate::stats::tool_durations::Store::open_with_timeout(&path, std::time::Duration::from_millis(200)).ok())
            .flatten();
        let now = now_secs();
        self.models = ids
            .into_iter()
            .map(|m| {
                let s = account.model_settings(&m).cloned().unwrap_or_default();
                let since = crate::provider::balance::period_start_day(s.period(), now);
                let used = db
                    .as_ref()
                    .and_then(|db| db.usage_since_model(&id, &m, &since).ok())
                    .map_or(0, |t| t.input.saturating_add(t.output));
                ModelRow { enabled: s.is_enabled(), token_limit: s.token_limit(), period: s.period().to_owned(), used, id: m }
            })
            .collect();
        self.model_cursor = self.model_cursor.min(self.models.len().saturating_sub(1));
    }

    /// After a write: re-read, or report why it failed.
    fn saved(&mut self, result: Result<(), String>, note: String) -> PanelEvent {
        match result.and_then(|()| self.reload()) {
            Ok(()) => {
                self.error = None;
                self.note = Some(note);
                PanelEvent::Changed
            }
            Err(e) => {
                self.error = Some(format!("save failed: {e}"));
                self.note = None;
                PanelEvent::None
            }
        }
    }

    fn toggle_account(&mut self) -> PanelEvent {
        let Some(a) = self.accounts.get(self.sel) else { return PanelEvent::None };
        let (id, on) = (a.id.clone(), !a.enabled);
        let r = AccountStore::set_account_enabled(&self.home, &id, on);
        self.saved(r, format!("{id} {}", if on { "enabled" } else { "disabled" }))
    }

    fn toggle_model(&mut self) -> PanelEvent {
        let (Some(id), Some(m)) = (self.selected_id().map(str::to_owned), self.models.get(self.model_cursor)) else {
            return PanelEvent::None;
        };
        let (model, on) = (m.id.clone(), !m.enabled);
        let r = AccountStore::set_model_settings(&self.home, &id, &model, Some(on), None, None);
        self.saved(r, format!("{model} {}", if on { "enabled" } else { "disabled" }))
    }

    fn save_edit(&mut self) -> PanelEvent {
        let Some(e) = self.edit.clone() else { return PanelEvent::None };
        let Some(id) = self.selected_id().map(str::to_owned) else { return PanelEvent::None };
        let limit = match parse_tokens(&e.input) {
            Ok(n) => n,
            Err(err) => {
                self.error = Some(err);
                return PanelEvent::None;
            }
        };
        let r = AccountStore::set_model_settings(&self.home, &id, &e.model, None, Some(limit), Some(e.period.clone()));
        let ev = self.saved(r, format!("{}: {} per {}", e.model, if limit == 0 { "unlimited".into() } else { human_tokens(limit) }, e.period));
        if ev == PanelEvent::Changed {
            self.edit = None;
        }
        ev
    }

    pub(crate) fn paste(&mut self, s: &str) {
        if let Some(e) = self.edit.as_mut() {
            e.input.extend(s.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ',')));
        }
    }

    pub(crate) fn handle_key(&mut self, k: KeyEvent) -> PanelEvent {
        if k.kind == KeyEventKind::Release {
            return PanelEvent::None;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('c') {
            return PanelEvent::Close;
        }
        if let Some(e) = self.edit.as_mut() {
            match k.code {
                KeyCode::Esc => {
                    self.edit = None;
                    self.error = None;
                }
                KeyCode::Enter => return self.save_edit(),
                KeyCode::Tab | KeyCode::BackTab => {
                    let i = BALANCE_PERIODS.iter().position(|p| *p == e.period).unwrap_or(2);
                    let n = BALANCE_PERIODS.len();
                    let j = if k.code == KeyCode::Tab { (i + 1) % n } else { (i + n - 1) % n };
                    e.period = BALANCE_PERIODS[j].to_owned();
                }
                KeyCode::Backspace => {
                    e.input.pop();
                }
                KeyCode::Char(c) if !ctrl && (c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ',')) => e.input.push(c),
                _ => {}
            }
            return PanelEvent::None;
        }
        match k.code {
            KeyCode::Esc => return PanelEvent::Close,
            KeyCode::Char('1') => self.tab = Tab::Settings,
            KeyCode::Char('2') => self.tab = Tab::Models,
            KeyCode::Char('3') => self.tab = Tab::Stats,
            KeyCode::Char('e') => {
                if let Some(id) = self.selected_id() {
                    return PanelEvent::EditAccount(id.to_owned());
                }
            }
            KeyCode::Left => self.focus = Focus::List,
            KeyCode::Right => self.focus = Focus::Content,
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = if self.focus == Focus::List { Focus::Content } else { Focus::List };
            }
            KeyCode::Up | KeyCode::Down => {
                let down = k.code == KeyCode::Down;
                match (self.focus, self.tab) {
                    (Focus::List, _) => {
                        let n = self.accounts.len();
                        let old = self.sel;
                        self.sel = if down { (self.sel + 1).min(n.saturating_sub(1)) } else { self.sel.saturating_sub(1) };
                        if old != self.sel {
                            self.model_cursor = 0;
                            self.error = None;
                            self.note = None;
                            self.load_models();
                        }
                    }
                    (Focus::Content, Tab::Models) => {
                        let n = self.models.len();
                        self.model_cursor =
                            if down { (self.model_cursor + 1).min(n.saturating_sub(1)) } else { self.model_cursor.saturating_sub(1) };
                    }
                    _ => {}
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let space = k.code == KeyCode::Char(' ');
                match (self.focus, self.tab) {
                    (Focus::List, _) if !space => self.focus = Focus::Content,
                    (Focus::List, _) => {}
                    (Focus::Content, Tab::Settings) => return self.toggle_account(),
                    (Focus::Content, Tab::Models) if space => return self.toggle_model(),
                    (Focus::Content, Tab::Models) => {
                        if let Some(m) = self.models.get(self.model_cursor) {
                            let input = if m.token_limit == 0 { String::new() } else { human_tokens(m.token_limit) };
                            self.edit = Some(ModelEdit { model: m.id.clone(), input, period: m.period.clone() });
                            self.error = None;
                        }
                    }
                    (Focus::Content, Tab::Stats) => {}
                }
            }
            _ => {}
        }
        PanelEvent::None
    }

    // ── drawing ──────────────────────────────────────────────────────

    fn hints(&self) -> &'static str {
        if self.edit.is_some() {
            return "type limit (0, 500k, 20M) · Tab period · Enter save · Esc cancel";
        }
        match (self.focus, self.tab) {
            (Focus::List, _) => "↑↓ account · →/Tab/Enter content · 1/2/3 tab · e edit · Esc close",
            (Focus::Content, Tab::Settings) => "Enter/Space toggle account · ←/Tab list · 1/2/3 tab · e edit · Esc close",
            (Focus::Content, Tab::Models) => "↑↓ model · Space toggle · Enter edit quota · ←/Tab list · 1/2/3 tab · Esc close",
            (Focus::Content, Tab::Stats) => "←/Tab list · 1/2/3 tab · Esc close",
        }
    }

    pub(crate) fn draw(&self, buf: &mut Buffer, area: Rect) {
        let tab = match self.tab {
            Tab::Settings => "settings",
            Tab::Models => "models",
            Tab::Stats => "stats",
        };
        let subtitle = match self.selected_id() {
            Some(id) => format!("{} · {tab} · changes are saved at once", sanitize(id)),
            None => "no accounts".into(),
        };
        let Some(mut body) = frame(buf, area, "Accounts", &subtitle, self.hints()) else { return };
        let status = match (&self.error, &self.note) {
            (Some(e), _) => Some(Line::styled(format!(" {}", sanitize(e)), Style::default().fg(Color::Red))),
            (None, Some(n)) => Some(Line::styled(format!(" ✓ {}", sanitize(n)), Style::default().fg(Color::Green))),
            _ => None,
        };
        if let Some(s) = status {
            if body.height >= 2 {
                Paragraph::new(s).render(Rect { y: body.bottom() - 1, height: 1, ..body }, buf);
                body.height -= 1;
            }
        }
        if self.accounts.is_empty() {
            Paragraph::new(vec![
                Line::raw(" No accounts configured."),
                Line::styled(" /account add [id] creates one.", dim()),
            ])
            .render(body, buf);
            return;
        }
        let left_w = (body.width / 3).clamp(16, 34).min(body.width.saturating_sub(10));
        let left = Rect { width: left_w, ..body };
        let sep = Rect { x: body.x + left_w, width: 1, ..body };
        let right = Rect { x: body.x + left_w + 2, width: body.width.saturating_sub(left_w + 2), ..body };
        self.draw_list(buf, left);
        for y in sep.top()..sep.bottom() {
            buf[(sep.x, y)].set_symbol("│").set_style(dim());
        }
        self.draw_content(buf, right);
    }

    fn draw_list(&self, buf: &mut Buffer, area: Rect) {
        let w = area.width as usize;
        let mut lines = Vec::new();
        for (i, a) in self.accounts.iter().enumerate() {
            let cur = i == self.sel;
            let mark = if cur { "▸ " } else { "  " };
            let mut style = Style::default();
            if !a.enabled {
                style = dim();
            }
            if cur {
                style = style.add_modifier(Modifier::BOLD);
                if self.focus == Focus::List {
                    style = style.fg(Color::Black).bg(Color::Cyan);
                }
            }
            let head = format!("{mark}{} {} · {} models", sanitize(&a.id), if a.enabled { "on" } else { "off" }, a.chat_models);
            lines.push(Line::styled(truncate_to_width(&head, w), style));
            let (label, color) = &a.balance;
            lines.push(Line::styled(truncate_to_width(&format!("    {}", sanitize(label)), w), Style::default().fg(*color)));
        }
        let visible = area.height as usize;
        let scroll = follow(self.sel * 2 + 1, visible);
        Paragraph::new(lines).scroll((scroll as u16, 0)).render(area, buf);
    }

    fn tab_bar(&self) -> Line<'static> {
        let mut spans = Vec::new();
        for (n, t, name) in [(1, Tab::Settings, "Settings"), (2, Tab::Models, "Models"), (3, Tab::Stats, "Stats")] {
            let style = if t == self.tab {
                let s = Style::default().add_modifier(Modifier::BOLD).fg(Color::Cyan);
                if self.focus == Focus::Content { s.add_modifier(Modifier::UNDERLINED) } else { s }
            } else {
                dim()
            };
            spans.push(Span::styled(format!("{n} {name}"), style));
            spans.push(Span::raw("   "));
        }
        Line::from(spans)
    }

    fn draw_content(&self, buf: &mut Buffer, area: Rect) {
        if area.height == 0 || area.width == 0 {
            return;
        }
        Paragraph::new(self.tab_bar()).render(Rect { height: 1, ..area }, buf);
        let body = Rect { y: area.y + 1, height: area.height.saturating_sub(1), ..area };
        let (lines, cursor) = match self.tab {
            Tab::Settings => (self.settings_lines(), None),
            Tab::Models => self.model_lines(body.width as usize),
            // The Stats tab is filled in by the next step.
            Tab::Stats => (vec![Line::raw(""), Line::styled("stats: coming in the next step", dim())], None),
        };
        let scroll = cursor.map_or(0, |c| follow(c, body.height as usize));
        Paragraph::new(lines).scroll((scroll as u16, 0)).render(body, buf);
    }

    fn settings_lines(&self) -> Vec<Line<'static>> {
        let Some(a) = self.accounts.get(self.sel) else { return Vec::new() };
        let focused = self.focus == Focus::Content;
        let toggle = format!("[{}] Enabled", if a.enabled { "x" } else { " " });
        let toggle_style = if focused {
            Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::default().add_modifier(Modifier::BOLD)
        };
        let field = |k: &str, v: String, style: Style| Line::from(vec![Span::styled(format!("{k:<13}"), dim()), Span::styled(v, style)]);
        let mut out = vec![
            Line::raw(""),
            Line::from(vec![
                Span::styled(toggle, toggle_style),
                Span::styled(
                    if a.enabled { "  account on in every profile" } else { "  account off: none of its models take work" },
                    if a.enabled { dim() } else { Style::default().fg(Color::Yellow) },
                ),
            ]),
            Line::raw(""),
            field("Endpoint", sanitize(&a.endpoint), Style::default()),
            field("Protocol", sanitize(&a.protocol), Style::default()),
            field("Credentials", a.credentials.to_string(), Style::default()),
            field("Chat models", a.chat_models.to_string(), Style::default()),
            field("Balance", sanitize(&a.balance.0), Style::default().fg(a.balance.1)),
            Line::raw(""),
        ];
        out.push(Line::styled(format!("e: edit endpoint/credentials (/account edit {})", sanitize(&a.id)), dim()));
        out
    }

    fn model_lines(&self, width: usize) -> (Vec<Line<'static>>, Option<usize>) {
        let Some(a) = self.accounts.get(self.sel) else { return (Vec::new(), None) };
        let mut out = Vec::new();
        if !a.enabled {
            out.push(Line::styled("account disabled: all models off", Style::default().fg(Color::Yellow)));
        }
        if self.models.is_empty() {
            out.push(Line::styled("no chat models known (run /model refresh)", dim()));
            return (out, None);
        }
        let id_w = self.models.iter().map(|m| m.id.chars().count()).max().unwrap_or(0).clamp(8, 40).min(width.saturating_sub(34).max(8));
        out.push(Line::styled(format!("  {:<id_w$}  {:<4}  {:>9}  {:<6}  {}", "model", "on", "limit", "period", "used"), dim()));
        let head = out.len();
        for (i, m) in self.models.iter().enumerate() {
            let cur = i == self.model_cursor && self.focus == Focus::Content;
            let name = truncate_to_width(&sanitize(&m.id), id_w);
            let limit = if m.token_limit == 0 { "unlimited".to_string() } else { human_tokens(m.token_limit) };
            let used = if m.token_limit == 0 {
                human_tokens(m.used)
            } else {
                format!("{} / {}", human_tokens(m.used), human_tokens(m.token_limit))
            };
            let text = format!(
                "{}{name:<id_w$}  {:<4}  {limit:>9}  {:<6}  {used}",
                if cur { "▸ " } else { "  " },
                if m.enabled { "on" } else { "off" },
                m.period
            );
            let mut style = Style::default();
            if !a.enabled || !m.enabled {
                style = dim();
            } else if m.token_limit > 0 && m.used >= m.token_limit {
                style = Style::default().fg(Color::Red);
            }
            if cur {
                style = style.add_modifier(Modifier::BOLD | Modifier::REVERSED);
            }
            out.push(Line::styled(text, style));
            if let Some(e) = self.edit.as_ref().filter(|e| e.model == m.id) {
                out.push(Line::from(vec![
                    Span::styled("    token_limit: ", dim()),
                    Span::styled(format!("{}▏", sanitize(&e.input)), Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                    Span::styled("   period: ", dim()),
                    Span::styled(format!("< {} >", e.period), Style::default().fg(Color::Cyan)),
                ]));
            }
        }
        let extra = self.edit.as_ref().map_or(0, |_| 1);
        (out, Some(head + self.model_cursor + extra))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn typ(p: &mut AccountPanel, s: &str) {
        for c in s.chars() {
            p.handle_key(key(KeyCode::Char(c)));
        }
    }

    const TOML: &str = "# my accounts\n[accounts.office]\nbase_url = \"https://a.example:8443/v1\"\nkey_env = \"OFFICE_KEY\"\n\n[accounts.home]\nbase_url = \"https://b.example/v1\"\nkey_env = \"HOME_KEY\"\n";

    /// A temp home with two accounts; `office` has a cached listing with
    /// two chat models and one embedding model.
    pub(crate) fn fixture() -> (tempfile::TempDir, AccountPanel) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("accounts.toml"), TOML).unwrap();
        let store = AccountStore::load_in(dir.path()).unwrap();
        let office = store.accounts().get("office").unwrap();
        crate::discovery::seed_cache(dir.path(), "office", office, &["gpt-4.1", "glm-5", "text-embedding-3-small"]);
        let mut p = AccountPanel::open(dir.path()).unwrap();
        p.sel = p.accounts.iter().position(|a| a.id == "office").unwrap();
        p.load_models();
        (dir, p)
    }

    pub(crate) fn render(p: &AccountPanel, w: u16, h: u16) -> String {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        p.draw(&mut buf, area);
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn file(dir: &tempfile::TempDir) -> String {
        std::fs::read_to_string(dir.path().join("accounts.toml")).unwrap()
    }

    #[test]
    fn parses_token_suffixes() {
        assert_eq!(parse_tokens("20M"), Ok(20_000_000));
        assert_eq!(parse_tokens("500k"), Ok(500_000));
        assert_eq!(parse_tokens("1.5m"), Ok(1_500_000));
        assert_eq!(parse_tokens("1_000"), Ok(1000));
        assert_eq!(parse_tokens("0"), Ok(0));
        for bad in ["", "k", "1.2.3", "abc", "-5"] {
            assert!(parse_tokens(bad).is_err(), "{bad}");
        }
        assert_eq!(human_tokens(20_000_000), "20M");
        assert_eq!(human_tokens(1_500_000), "1.5M");
        assert_eq!(human_tokens(500_000), "500k");
        assert_eq!(human_tokens(42), "42");
    }

    #[test]
    fn settings_tab_shows_list_origin_credentials_and_balance() {
        let (_d, p) = fixture();
        let text = render(&p, 120, 22);
        for want in [
            "Accounts", "home on · 0 models", "office on · 2 models", "balance: not configured", "1 Settings", "2 Models", "3 Stats",
            "[x] Enabled", "https://a.example:8443", "environment variable", "e: edit endpoint/credentials (/account edit office)", "Esc close",
        ] {
            assert!(text.contains(want), "missing {want:?}:\n{text}");
        }
        assert!(!text.contains("8443/v1"), "only the origin is shown:\n{text}");
    }

    #[test]
    fn toggling_the_account_writes_the_file_and_refreshes() {
        let (dir, mut p) = fixture();
        assert_eq!(p.handle_key(key(KeyCode::Right)), PanelEvent::None);
        assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
        let body = file(&dir);
        assert!(body.contains("enabled = false") && body.starts_with("# my accounts"), "{body}");
        assert!(!AccountStore::load_in(dir.path()).unwrap().accounts()["office"].is_enabled());
        let text = render(&p, 120, 22);
        assert!(text.contains("office off") && text.contains("[ ] Enabled"), "{text}");
        assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
        assert_eq!(file(&dir), TOML, "re-enabling removes the key");
    }

    #[test]
    fn models_tab_lists_chat_models_and_edits_the_quota() {
        let (dir, mut p) = fixture();
        typ(&mut p, "2");
        p.handle_key(key(KeyCode::Tab));
        let text = render(&p, 120, 22);
        assert!(text.contains("gpt-4.1") && text.contains("glm-5") && text.contains("unlimited"), "{text}");
        assert!(!text.contains("embedding"), "only chat models:\n{text}");
        let model = p.models[0].id.clone();
        p.handle_key(key(KeyCode::Enter));
        assert!(p.edit.is_some());
        typ(&mut p, "20M");
        p.handle_key(key(KeyCode::Tab)); // month → total
        p.handle_key(key(KeyCode::BackTab)); // back to month
        p.handle_key(key(KeyCode::BackTab)); // week
        assert!(render(&p, 120, 22).contains("token_limit: 20M"));
        assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
        assert!(p.edit.is_none());
        let s = AccountStore::load_in(dir.path()).unwrap().accounts()["office"].model_settings(&model).cloned().unwrap();
        assert_eq!((s.token_limit, s.period.as_deref()), (Some(20_000_000), Some("week")));
        assert!(file(&dir).contains("token_limit = 20000000"), "{}", file(&dir));
        let text = render(&p, 120, 22);
        assert!(text.contains("20M") && text.contains("week") && text.contains("0 / 20M"), "{text}");
        // Space toggles the model off.
        assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
        assert!(!AccountStore::load_in(dir.path()).unwrap().accounts()["office"].model_enabled(&model));
        // Bad input shows an error and keeps the edit open; Esc cancels.
        p.handle_key(key(KeyCode::Enter));
        for _ in 0..4 {
            p.handle_key(key(KeyCode::Backspace));
        }
        typ(&mut p, "1.2.3");
        assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::None);
        assert!(p.edit.is_some() && render(&p, 120, 22).contains("invalid token limit"));
        assert_eq!(p.handle_key(key(KeyCode::Esc)), PanelEvent::None);
        assert!(p.edit.is_none() && p.error.is_none());
    }

    #[test]
    fn zero_limit_saves_as_unlimited() {
        let (dir, mut p) = fixture();
        typ(&mut p, "2");
        p.handle_key(key(KeyCode::Right));
        p.handle_key(key(KeyCode::Enter));
        typ(&mut p, "0");
        assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
        assert_eq!(file(&dir), TOML, "all defaults leave the file unchanged");
    }

    #[test]
    fn disabled_account_greys_its_models() {
        let (_d, mut p) = fixture();
        p.handle_key(key(KeyCode::Right));
        p.handle_key(key(KeyCode::Char(' ')));
        typ(&mut p, "2");
        let text = render(&p, 120, 22);
        assert!(text.contains("account disabled: all models off") && text.contains("gpt-4.1"), "{text}");
    }

    #[test]
    fn save_failure_is_shown_in_red() {
        let (dir, mut p) = fixture();
        std::fs::write(dir.path().join("accounts.toml"), "not = [valid").unwrap();
        p.handle_key(key(KeyCode::Right));
        assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::None);
        let err = p.error.clone().unwrap();
        assert!(err.starts_with("save failed"), "{err}");
        let area = Rect::new(0, 0, 120, 22);
        let mut buf = Buffer::empty(area);
        p.draw(&mut buf, area);
        assert_eq!(buf[(2, 20)].fg, Color::Red);
    }

    #[test]
    fn tabs_focus_selection_and_close() {
        let (_d, mut p) = fixture();
        typ(&mut p, "3");
        assert!(render(&p, 120, 22).contains("stats: coming in the next step"));
        typ(&mut p, "1");
        assert_eq!(p.tab, Tab::Settings);
        p.handle_key(key(KeyCode::Up));
        assert_eq!(p.selected_id(), Some("home"));
        assert!(p.models.is_empty() || p.models.iter().all(|m| m.id != "text-embedding-3-small"));
        p.handle_key(key(KeyCode::Down));
        assert_eq!(p.selected_id(), Some("office"));
        assert_eq!(p.handle_key(key(KeyCode::Char('e'))), PanelEvent::EditAccount("office".into()));
        assert_eq!(p.handle_key(key(KeyCode::Esc)), PanelEvent::Close);
        assert_eq!(p.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)), PanelEvent::Close);
    }
}
