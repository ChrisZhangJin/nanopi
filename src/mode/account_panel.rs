//! `/account` settings overlay: the account list on the left and, for the
//! selected account, three tabs — Settings (global switch, endpoint,
//! credentials, balance), Models (per-model switch, token quota, price, difficulty ceiling and tags) and
//! Stats. Every change is written to `accounts.toml` at once through
//! `AccountStore::set_*`, then the store is re-read.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use super::list_cursor::ListCursor;
use super::overlay::{dim, follow, frame};
use crate::account::{AccountStore, BALANCE_PERIODS};
use crate::agent::difficulty::Difficulty;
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
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ModelRow {
    pub id: String,
    pub enabled: bool,
    /// 0 = unlimited.
    pub token_limit: u64,
    pub period: String,
    /// Input + output tokens since the period start.
    pub used: u64,
    /// Preference tags (design §6.3).
    pub tags: Vec<String>,
    /// Effective price (USD per million tokens) and where it came from
    /// (design §12.8); `None` when no source prices this model.
    pub price: Option<(crate::worker_routing::PriceSource, (f32, f32))>,
    /// Effective cached-input price (USD/Mtok); `None` = unknown.
    pub price_cache: Option<f32>,
    /// The manual override itself, when both sides are set.
    pub manual_price: Option<(f32, f32)>,
    /// The manual cached-input price, when set.
    pub manual_cache: Option<f32>,
    /// The account-level difficulty ceiling (unset = Hard). A profile's
    /// `[workers.max_difficulty]` can only narrow it and is not shown here.
    pub max_difficulty: Difficulty,
    /// Effective image-input support and where the answer came from.
    pub vision: bool,
    pub vision_source: VisionSource,
}

/// Source of a model row's vision answer, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VisionSource {
    /// `vision = …` in `accounts.toml`.
    Manual,
    /// The `models.json` catalogue (bundled or the user's).
    Catalogue,
    /// The model-name rule.
    Name,
}

impl std::fmt::Display for VisionSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Manual => "manual",
            Self::Catalogue => "models.json",
            Self::Name => "name rule",
        })
    }
}

/// The vision answer without a manual override.
fn auto_vision(model: &str) -> (bool, VisionSource) {
    let listed = crate::models::lookup(model).and_then(|m| m.metadata.vision);
    let source = match listed {
        Some(_) => VisionSource::Catalogue,
        None => VisionSource::Name,
    };
    (crate::agent::thinking::supports_vision(model), source)
}

fn yes_no(on: bool) -> &'static str {
    if on {
        "yes"
    } else {
        "no"
    }
}

/// Preference-tag checklist of one model row: ↑↓ move, Space toggles the
/// highlighted tag and saves; typing filters; Tab picks, Enter adds (or
/// removes) and saves; Backspace on an empty input removes the last tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TagEdit {
    pub model: String,
    pub input: String,
    /// Known tags: tags set on this model when the editor opened, then
    /// the rest of the `goal_tags` history (most recently used first).
    /// The order stays put while toggling.
    pub candidates: Vec<String>,
    /// Index into `candidates` of the last Tab pick.
    pub pick: Option<usize>,
    /// Highlighted row of [`TagEdit::visible`].
    pub cursor: usize,
}

impl TagEdit {
    /// The listed tags: all of them, or those the typed text prefixes. A
    /// Tab pick fills the input without narrowing the list.
    fn visible(&self) -> Vec<&String> {
        let typed = crate::agent::brief::normalize_tag(&self.input).filter(|_| self.pick.is_none());
        self.candidates
            .iter()
            .filter(|c| typed.as_ref().is_none_or(|t| c.starts_with(t)))
            .collect()
    }
}

/// Inline token_limit / period edit of one model row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelEdit {
    pub model: String,
    pub input: String,
    pub period: String,
}

/// Inline price edit of one model row (design §12.8): `input` is
/// "<price_in> <price_out> [<price_cache_in>]" in USD per million tokens;
/// an empty input on Enter clears the override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PriceEdit {
    pub model: String,
    pub input: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelSetting {
    OnOff,
    Quota,
    Price,
    Tags,
    Difficulty,
    Vision,
}

/// Green dots for a difficulty ceiling: Hard 3, Medium 2, Easy 1.
pub(crate) fn difficulty_dots(d: Difficulty) -> &'static str {
    match d {
        Difficulty::Easy => "●",
        Difficulty::Medium => "●●",
        Difficulty::Hard => "●●●",
    }
}

pub(crate) fn difficulty_label(d: Difficulty) -> &'static str {
    match d {
        Difficulty::Easy => "Easy",
        Difficulty::Medium => "Medium",
        Difficulty::Hard => "Hard",
    }
}

/// The next ceiling when cycling: Hard → Medium → Easy → Hard.
fn next_difficulty(d: Difficulty) -> Difficulty {
    match d {
        Difficulty::Hard => Difficulty::Medium,
        Difficulty::Medium => Difficulty::Easy,
        Difficulty::Easy => Difficulty::Hard,
    }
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
    expanded_models: HashSet<String>,
    model_setting: Option<ModelSetting>,
    pub(crate) edit: Option<ModelEdit>,
    pub(crate) tag_edit: Option<TagEdit>,
    pub(crate) price_edit: Option<PriceEdit>,
    pub(crate) error: Option<String>,
    note: Option<String>,
    /// Stats tab data of the selected account, read once when the tab
    /// opens or the account changes; `Err` = store unavailable.
    pub(crate) stats: Option<Result<Vec<StatsRow>, String>>,
    pub(crate) stats_scroll: usize,
    /// A vision override was saved; the TUI takes this to rebuild the
    /// session provider.
    pub(crate) vision_changed: bool,
}

/// One model's figures on the Stats tab (the last row is the account
/// total, `model == "total"`). Time figures cover successful requests;
/// `None` means no sample.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StatsRow {
    pub model: String,
    /// Recorded requests (ok + failed).
    pub calls: u64,
    pub ok: u64,
    pub mean_ms: Option<f64>,
    pub p50_ms: Option<u64>,
    pub p90_ms: Option<u64>,
    /// Mean wait for response headers (first byte).
    pub mean_headers_ms: Option<f64>,
    /// Retried tries over every request.
    pub retries: u64,
    /// Input + output tokens since the model's quota period start.
    pub period_tokens: u64,
    pub period_requests: u64,
    /// Input + output tokens since the first record.
    pub total_tokens: u64,
    pub total_requests: u64,
    /// Smoothed dispatch success; `None` without outcome samples.
    pub success: Option<f64>,
    pub outcomes: u64,
}

/// Per-model Stats rows of `account`, most calls first, plus a `total` row
/// (none when there is no data at all).
///
/// - `rows`: request samples; only `account/<model>` ids are used.
/// - `period` / `total`: per-model `usage_daily` totals since the model's
///   period start and since `0000-01-01`.
/// - `aggs`: outcome totals; only `account`'s are used, summed over
///   difficulties and smoothed towards `prior(model)`.
pub(crate) fn account_stats_rows(
    account: &str,
    rows: &[crate::stats::model_response::Row],
    period: &[(String, crate::stats::outcome::UsageTotals)],
    total: &[(String, crate::stats::outcome::UsageTotals)],
    aggs: &[crate::stats::outcome::OutcomeAgg],
    prior: &dyn Fn(&str) -> f64,
) -> Vec<StatsRow> {
    use crate::stats::model_response::{mean, percentile, Row};
    use crate::stats::outcome::{smoothed_success, UsageTotals};
    let prefix = format!("{account}/");
    let mine: Vec<(&str, &Row)> = rows
        .iter()
        .filter_map(|r| r.model.strip_prefix(&prefix).map(|m| (m, r)))
        .collect();
    let my_aggs: Vec<_> = aggs.iter().filter(|a| a.account == account).collect();
    let mut models: Vec<String> = Vec::new();
    let mut add = |m: &str| {
        if !models.iter().any(|x| x == m) {
            models.push(m.to_owned());
        }
    };
    mine.iter().for_each(|(m, _)| add(m));
    period.iter().chain(total).for_each(|(m, _)| add(m));
    my_aggs.iter().for_each(|a| add(&a.model));
    let tokens = |u: &UsageTotals| u.input.saturating_add(u.output);
    let build = |name: String,
                 rs: Vec<&Row>,
                 pu: Vec<UsageTotals>,
                 tu: Vec<UsageTotals>,
                 os: Vec<(f64, f64, u64, f64)>| {
        let oks: Vec<&Row> = rs.iter().copied().filter(|r| r.ok).collect();
        let mut times: Vec<u64> = oks.iter().map(|r| r.total_ms).collect();
        times.sort_unstable();
        let (ws, wf, n) = os
            .iter()
            .fold((0.0, 0.0, 0), |(s, f, n), o| (s + o.0, f + o.1, n + o.2));
        // Prior weighted by sample count (one model: its own prior).
        let pr = if n > 0 {
            os.iter().map(|o| o.3 * o.2 as f64).sum::<f64>() / n as f64
        } else {
            0.0
        };
        StatsRow {
            model: name,
            calls: rs.len() as u64,
            ok: oks.len() as u64,
            mean_ms: mean(times.iter().copied()),
            p50_ms: percentile(&times, 0.50),
            p90_ms: percentile(&times, 0.90),
            mean_headers_ms: mean(oks.iter().filter_map(|r| r.headers_ms)),
            retries: rs.iter().map(|r| r.retries).sum(),
            period_tokens: pu.iter().map(tokens).sum(),
            period_requests: pu.iter().map(|u| u.requests).sum(),
            total_tokens: tu.iter().map(tokens).sum(),
            total_requests: tu.iter().map(|u| u.requests).sum(),
            success: (n > 0).then(|| smoothed_success(ws, wf, pr)),
            outcomes: n,
        }
    };
    let usage_of = |list: &[(String, UsageTotals)], m: &str| {
        list.iter()
            .filter(|(x, _)| x == m)
            .map(|(_, u)| *u)
            .collect::<Vec<_>>()
    };
    let mut out: Vec<StatsRow> = models
        .iter()
        .map(|m| {
            let rs = mine
                .iter()
                .filter(|(x, _)| x == m)
                .map(|(_, r)| *r)
                .collect();
            let os = my_aggs
                .iter()
                .filter(|a| &a.model == m)
                .map(|a| (a.w_succ, a.w_fail, a.n, prior(m)))
                .collect();
            build(m.clone(), rs, usage_of(period, m), usage_of(total, m), os)
        })
        .collect();
    if out.is_empty() {
        return out;
    }
    out.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.model.cmp(&b.model)));
    let all_os = my_aggs
        .iter()
        .map(|a| (a.w_succ, a.w_fail, a.n, prior(&a.model)))
        .collect();
    let sum = build(
        "total".into(),
        mine.iter().map(|(_, r)| *r).collect(),
        period.iter().map(|(_, u)| *u).collect(),
        total.iter().map(|(_, u)| *u).collect(),
        all_os,
    );
    out.push(sum);
    out
}

/// Millisecond cell; a missing figure is `—`.
fn cell_ms(v: Option<f64>) -> String {
    match v {
        None => "—".into(),
        Some(ms) if ms < 1000.0 => format!("{ms:.0}ms"),
        Some(ms) if ms < 100_000.0 => format!("{:.1}s", ms / 1000.0),
        Some(ms) => format!("{:.0}s", ms / 1000.0),
    }
}

/// Narrowest model column of the Stats table.
const STATS_MODEL_MIN: usize = 10;

/// Stats table lines for a content area `width` columns wide.
pub(crate) fn stats_table(rows: &[StatsRow], width: usize) -> Vec<Line<'static>> {
    if rows.is_empty() {
        return vec![Line::styled(
            "no calls recorded yet for this account",
            dim(),
        )];
    }
    // (header, width, optional rank: 0 = always, 1 drops first)
    let cols: [(&str, usize, u8); 11] = [
        ("calls", 5, 0),
        ("ok", 4, 0),
        ("avg", 6, 0),
        ("p50", 6, 0),
        ("p90", 6, 1),
        ("ttfb", 6, 2),
        ("retry", 5, 3),
        ("period", 7, 0),
        ("req", 5, 0),
        ("total", 7, 0),
        ("task", 9, 0),
    ];
    let need = |drop: u8| -> usize {
        STATS_MODEL_MIN
            + cols
                .iter()
                .filter(|c| c.2 == 0 || c.2 > drop)
                .map(|c| c.1 + 2)
                .sum::<usize>()
    };
    let drop = (0..=3u8).find(|d| need(*d) <= width).unwrap_or(3);
    let shown: Vec<usize> = (0..cols.len())
        .filter(|&i| cols[i].2 == 0 || cols[i].2 > drop)
        .collect();
    let fixed: usize = shown.iter().map(|&i| cols[i].1 + 2).sum();
    let longest = rows
        .iter()
        .map(|r| sanitize(&r.model).chars().count())
        .max()
        .unwrap_or(5)
        .max(5);
    let model_w = longest.min(width.saturating_sub(fixed).max(STATS_MODEL_MIN));
    let line = |name: &str, cells: [String; 11]| {
        let mut t = format!("{:<model_w$}", truncate_to_width(name, model_w));
        for &i in &shown {
            t.push_str(&format!(
                "  {:>w$}",
                truncate_to_width(&cells[i], cols[i].1),
                w = cols[i].1
            ));
        }
        t
    };
    let mut out = vec![
        Line::styled("requests: last 30 days · period/req: tokens and requests this quota period · task: dispatch success (n)", dim()),
        Line::styled(line("model", cols.map(|c| c.0.to_string())), dim().add_modifier(Modifier::BOLD)),
    ];
    for r in rows {
        let pct = |a: u64, b: u64| {
            if b == 0 {
                "—".to_string()
            } else {
                format!("{:.0}%", a as f64 * 100.0 / b as f64)
            }
        };
        let task = match r.success {
            Some(s) => format!("{:.0}% n{}", s * 100.0, r.outcomes),
            None => "—".into(),
        };
        let text = line(
            &sanitize(&r.model),
            [
                r.calls.to_string(),
                pct(r.ok, r.calls),
                cell_ms(r.mean_ms),
                cell_ms(r.p50_ms.map(|v| v as f64)),
                cell_ms(r.p90_ms.map(|v| v as f64)),
                cell_ms(r.mean_headers_ms),
                r.retries.to_string(),
                human_tokens(r.period_tokens),
                r.period_requests.to_string(),
                human_tokens(r.total_tokens),
                task,
            ],
        );
        let style = if r.model == "total" {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        out.push(Line::styled(text, style));
    }
    out
}

/// `20M`, `500k`, `1.5m`, `1_000`, `0` → tokens.
pub(crate) fn parse_tokens(s: &str) -> Result<u64, String> {
    let t: String = s
        .trim()
        .chars()
        .filter(|c| !matches!(c, '_' | ','))
        .collect();
    let bad = || {
        format!(
            "invalid token limit `{}`: use a number like 0, 500k or 20M",
            sanitize(s.trim())
        )
    };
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
///
/// Not `util::text::fmt_tokens`: that one always keeps one decimal
/// (`20.0M`), takes `f64` and has no `G` unit. This one strips a trailing
/// `.0` and scales to `G`, matching how limits are typed in the panel.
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

use crate::util::time::now_secs;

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
            expanded_models: HashSet::new(),
            model_setting: None,
            edit: None,
            tag_edit: None,
            price_edit: None,
            error: None,
            note: None,
            vision_changed: false,
            stats: None,
            stats_scroll: 0,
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
        let selected_account = self.selected_id().map(str::to_owned);
        let selected_model = self.models.get(self.model_cursor).map(|m| m.id.clone());
        let labels = crate::provider::balance::labels(&self.home);
        let statuses = crate::account_ui::account_statuses(&self.home, &self.store, None, None)
            .unwrap_or_default();
        self.accounts = self
            .store
            .accounts()
            .iter()
            .map(|(id, a)| {
                let chat = crate::discovery::snapshot(&self.home, id, a)
                    .models
                    .iter()
                    .filter(|m| m.is_chat())
                    .count();
                let st = statuses.iter().find(|s| &s.id == id);
                AccountRow {
                    id: id.clone(),
                    enabled: a.is_enabled(),
                    chat_models: chat,
                    balance: labels
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| ("balance: not configured".into(), Color::DarkGray)),
                    endpoint: crate::account_ui::visible_origin(&a.base_url),
                    protocol: st.map_or_else(|| "unknown".into(), |s| s.protocol.clone()),
                    credentials: crate::account_ui::credential_source(a),
                }
            })
            .collect();
        if let Some(i) = selected_account
            .as_ref()
            .and_then(|id| self.accounts.iter().position(|a| &a.id == id))
        {
            self.sel = i;
        } else {
            self.sel = ListCursor::new(self.sel, self.accounts.len()).clamp();
            self.expanded_models.clear();
        }
        self.load_models();
        self.expanded_models
            .retain(|id| self.models.iter().any(|m| &m.id == id));
        if let Some(i) = selected_model
            .filter(|_| self.selected_id() == selected_account.as_deref())
            .and_then(|id| self.models.iter().position(|m| m.id == id))
        {
            self.model_cursor = i;
        } else {
            self.model_setting = None;
            self.edit = None;
            self.tag_edit = None;
            self.price_edit = None;
        }
        self.stats = None;
        if self.tab == Tab::Stats {
            self.load_stats();
        }
    }

    /// The effective price shown for `model` on `account` (design §12.8):
    /// manual override first, then the installed (`models.json`-merged)
    /// catalogue vs the built-in table via [`WorkerRouting::model_price`].
    /// A temporary [`WorkerRouting`] read-only view is enough — prices
    /// need no policy, and no file is written.
    fn price_for(
        &self,
        account: &str,
        model: &str,
    ) -> Option<(crate::worker_routing::PriceSource, (f32, f32), Option<f32>)> {
        let m = crate::worker_routing::catalogue_model(account, model);
        crate::worker_routing::model_price_of(&self.store, &m)
            .map(|(src, (i, o), c)| (src, (i as f32, o as f32), c.map(|c| c as f32)))
    }

    /// Chat models of the selected account (discovery snapshot, plus any
    /// model that only has settings in `accounts.toml`).
    fn load_models(&mut self) {
        self.models.clear();
        let Some(id) = self.selected_id().map(str::to_owned) else {
            self.model_cursor = 0;
            return;
        };
        let Some(account) = self.store.accounts().get(&id) else {
            return;
        };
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
            .then(|| {
                crate::stats::tool_durations::Store::open_with_timeout(
                    &path,
                    std::time::Duration::from_millis(200),
                )
                .ok()
            })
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
                let price = self.price_for(&id, &m);
                let (vision, vision_source) = match s.vision {
                    Some(v) => (v, VisionSource::Manual),
                    None => auto_vision(&m),
                };
                ModelRow {
                    vision,
                    vision_source,
                    enabled: s.is_enabled(),
                    token_limit: s.token_limit(),
                    period: s.period().to_owned(),
                    used,
                    tags: s.tags.clone(),
                    price_cache: price.and_then(|(_, _, c)| c),
                    price: price.map(|(src, p, _)| (src, p)),
                    manual_price: s.price_in.zip(s.price_out),
                    manual_cache: s.price_cache_in,
                    max_difficulty: s.max_difficulty(),
                    id: m,
                }
            })
            .collect();
        self.model_cursor = ListCursor::new(self.model_cursor, self.models.len()).clamp();
    }

    /// Read the selected account's Stats data from the store once.
    fn load_stats(&mut self) {
        self.stats_scroll = 0;
        let Some(id) = self.selected_id().map(str::to_owned) else {
            self.stats = Some(Ok(Vec::new()));
            return;
        };
        let path = crate::stats::db_path_in(&self.home);
        if !path.exists() {
            self.stats = Some(Ok(Vec::new()));
            return;
        }
        let read = || -> Result<Vec<StatsRow>, String> {
            use crate::stats::outcome::{tier_prior, OUTCOME_HALF_LIFE_DAYS};
            let db = crate::stats::tool_durations::Store::open_with_timeout(
                &path,
                std::time::Duration::from_millis(300),
            )?;
            let rows = db.model_responses(Some(&format!("{id}/")))?;
            let total = db.usage_by_model(&id, "0000-01-01")?;
            let account = self.store.accounts().get(&id);
            let now = now_secs();
            let mut period = Vec::new();
            for (m, _) in &total {
                let p = account
                    .and_then(|a| a.model_settings(m))
                    .map_or("month", |s| s.period());
                let since = crate::provider::balance::period_start_day(p, now);
                period.push((m.clone(), db.usage_since_model(&id, m, &since)?));
            }
            let aggs = db.outcome_stats(
                chrono::Utc::now().timestamp_millis(),
                OUTCOME_HALF_LIFE_DAYS,
            )?;
            Ok(account_stats_rows(
                &id,
                &rows,
                &period,
                &total,
                &aggs,
                &tier_prior,
            ))
        };
        self.stats = Some(read());
    }

    /// Switch tabs and drop the previous tab's ✓ note.
    fn switch_tab(&mut self, tab: Tab) {
        self.note = None;
        match tab {
            Tab::Stats => self.show_stats_tab(),
            _ => self.tab = tab,
        }
    }

    fn show_stats_tab(&mut self) {
        self.tab = Tab::Stats;
        if self.stats.is_none() {
            self.load_stats();
        }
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
        let Some(a) = self.accounts.get(self.sel) else {
            return PanelEvent::None;
        };
        let (id, on) = (a.id.clone(), !a.enabled);
        let r = AccountStore::set_account_enabled(&self.home, &id, on);
        self.saved(
            r,
            format!("{id} {}", if on { "enabled" } else { "disabled" }),
        )
    }

    /// Cycle the selected model's difficulty ceiling and save it at once.
    fn cycle_difficulty(&mut self) -> PanelEvent {
        let (Some(id), Some(m)) = (
            self.selected_id().map(str::to_owned),
            self.models.get(self.model_cursor),
        ) else {
            return PanelEvent::None;
        };
        let (model, next) = (m.id.clone(), next_difficulty(m.max_difficulty));
        let r = AccountStore::set_model_max_difficulty(&self.home, &id, &model, next);
        let note = format!("{model}: max difficulty {}", difficulty_label(next));
        self.saved(r, note)
    }

    /// Cycle the selected model's vision override (auto → on → off →
    /// auto) and save it at once.
    fn cycle_vision(&mut self) -> PanelEvent {
        let (Some(id), Some(m)) = (
            self.selected_id().map(str::to_owned),
            self.models.get(self.model_cursor),
        ) else {
            return PanelEvent::None;
        };
        let next = match (m.vision_source, m.vision) {
            (VisionSource::Manual, true) => Some(false),
            (VisionSource::Manual, false) => None,
            _ => Some(true),
        };
        let model = m.id.clone();
        let r = AccountStore::set_model_vision(&self.home, &id, &model, next);
        self.vision_changed |= r.is_ok();
        let note = match next {
            Some(on) => format!("{model}: vision {} (manual)", if on { "on" } else { "off" }),
            None => {
                let (on, source) = auto_vision(&model);
                format!("{model}: vision automatic ({source}: {})", yes_no(on))
            }
        };
        self.saved(r, note)
    }

    fn toggle_model(&mut self) -> PanelEvent {
        match self.model_setting {
            Some(ModelSetting::Difficulty) => return self.cycle_difficulty(),
            Some(ModelSetting::Vision) => return self.cycle_vision(),
            _ => {}
        }
        let (Some(id), Some(m)) = (
            self.selected_id().map(str::to_owned),
            self.models.get(self.model_cursor),
        ) else {
            return PanelEvent::None;
        };
        let (model, on) = (m.id.clone(), !m.enabled);
        // Off also sweeps the model out of every profile that still
        // references it (orchestrator/worker default cleared, pool member
        // removed); the note says which profile fields changed.
        let r = AccountStore::set_model_settings(&self.home, &id, &model, Some(on), None, None)
            .and_then(|()| {
                if on {
                    Ok(Vec::new())
                } else {
                    crate::profile::link::sweep_all_in(&self.home, &id, &model)
                }
            });
        let note = match &r {
            Ok(swept) if swept.is_empty() && !on => {
                format!("{model} off · no profile referenced it")
            }
            Ok(swept) if !on => format!("{model} off · {}", swept.join("; ")),
            _ => format!("{model} {}", if on { "enabled" } else { "disabled" }),
        };
        self.saved(r.map(|_| ()), note)
    }

    fn save_edit(&mut self) -> PanelEvent {
        let Some(e) = self.edit.clone() else {
            return PanelEvent::None;
        };
        let Some(id) = self.selected_id().map(str::to_owned) else {
            return PanelEvent::None;
        };
        let limit = match parse_tokens(&e.input) {
            Ok(n) => n,
            Err(err) => {
                self.error = Some(err);
                return PanelEvent::None;
            }
        };
        let r = AccountStore::set_model_settings(
            &self.home,
            &id,
            &e.model,
            None,
            Some(limit),
            Some(e.period.clone()),
        );
        let ev = self.saved(
            r,
            format!(
                "{}: {} per {}",
                e.model,
                if limit == 0 {
                    "unlimited".into()
                } else {
                    human_tokens(limit)
                },
                e.period
            ),
        );
        if ev == PanelEvent::Changed {
            self.edit = None;
        }
        ev
    }

    /// Save the price edit (design §12.8): "<price_in> <price_out>
    /// [<price_cache_in>]" in USD per million tokens, the first two required; an empty input clears the
    /// override so the catalogue price applies again. Written to the
    /// account's `ModelSettings`, so the next dispatch routes on it.
    fn save_price(&mut self) -> PanelEvent {
        let Some(e) = self.price_edit.clone() else {
            return PanelEvent::None;
        };
        let Some(id) = self.selected_id().map(str::to_owned) else {
            return PanelEvent::None;
        };
        let parsed = if e.input.trim().is_empty() {
            Ok(None)
        } else {
            let parts: Vec<&str> = e.input.split_whitespace().collect();
            let msg = "expected \"in out [cache]\" prices in USD/Mtok, e.g. 0.3 1.2 0.03";
            let nums: Vec<Option<f32>> = parts
                .iter()
                .map(|p| p.parse::<f32>().ok().filter(|v| v.is_finite() && *v >= 0.0))
                .collect();
            match nums.as_slice() {
                [Some(pin), Some(pout)] => Ok(Some((*pin, *pout, None))),
                [Some(pin), Some(pout), Some(pc)] => Ok(Some((*pin, *pout, Some(*pc)))),
                _ => Err(msg.to_string()),
            }
        };
        let price = match parsed {
            Ok(p) => p,
            Err(err) => {
                self.error = Some(err);
                return PanelEvent::None;
            }
        };
        let r = AccountStore::set_model_prices(&self.home, &id, &e.model, price);
        let note = match price {
            Some((i, o, c)) => {
                let cache = c.map_or(String::new(), |c| format!(" / {c} cache"));
                format!("{}: price {i} in / {o} out{cache} USD/Mtok", e.model)
            }
            None => format!("{}: price cleared (catalogue price applies)", e.model),
        };
        let ev = self.saved(r, note);
        if ev == PanelEvent::Changed {
            self.price_edit = None;
        }
        ev
    }

    /// Candidate tags for the tag editor of `model` (todo 0.19.1 #3).
    /// Only goal tags from the `goal_tags` history (most recently used
    /// first) can be added. Tags already set on `model` itself are
    /// appended so a configured tag that is not in the history stays
    /// visible and can be removed (Enter on a set tag removes it). Tags
    /// configured on *other* models are not candidates, so a tag that is
    /// not in the history can never spread to another model. Deduplicated;
    /// typed input only filters these and never creates a tag.
    fn tag_candidates(&self, model: &str) -> Vec<String> {
        let mut out: Vec<String> = crate::stats::outcome::known_goal_tags_in(&self.home, 100);
        if let Some(m) = self.models.iter().find(|m| m.id == model) {
            for t in &m.tags {
                if !out.contains(t) {
                    out.push(t.clone());
                }
            }
        }
        out
    }

    /// Add `tag` to `model`, or remove it when already set, and save.
    fn toggle_tag(&mut self, model: &str, tag: &str, keep_filter: bool) -> PanelEvent {
        let mut tags = self.tags_of(model);
        let note = if let Some(i) = tags.iter().position(|t| t == tag) {
            tags.remove(i);
            format!("{model}: tag {tag} removed")
        } else {
            tags.push(tag.to_string());
            format!("{model}: tag {tag} added")
        };
        self.save_tags(model, tags, note, tag, keep_filter)
    }

    fn tags_of(&self, model: &str) -> Vec<String> {
        self.models
            .iter()
            .find(|m| m.id == model)
            .map(|m| m.tags.clone())
            .unwrap_or_default()
    }

    /// Save `tags` for the tag editor's model; the highlight stays on
    /// `changed`, or on the same row when that tag left the list.
    fn save_tags(
        &mut self,
        model: &str,
        tags: Vec<String>,
        note: String,
        changed: &str,
        keep_filter: bool,
    ) -> PanelEvent {
        let Some(id) = self.selected_id().map(str::to_owned) else {
            return PanelEvent::None;
        };
        let r = AccountStore::set_model_tags(&self.home, &id, model, &tags);
        let ev = self.saved(r, note);
        if ev == PanelEvent::Changed {
            let fresh = self.tag_candidates(model);
            if let Some(e) = self.tag_edit.as_mut() {
                e.candidates.retain(|c| fresh.contains(c));
                for c in fresh {
                    if !e.candidates.contains(&c) {
                        e.candidates.push(c);
                    }
                }
                if !keep_filter || e.pick.is_some() {
                    e.input.clear();
                }
                e.pick = None;
                let visible = e.visible();
                e.cursor = visible
                    .iter()
                    .position(|c| *c == changed)
                    .unwrap_or_else(|| e.cursor.min(visible.len().saturating_sub(1)));
            }
        }
        ev
    }

    fn tag_key(&mut self, k: KeyEvent, ctrl: bool) -> PanelEvent {
        let Some(e) = self.tag_edit.as_mut() else {
            return PanelEvent::None;
        };
        match k.code {
            KeyCode::Left | KeyCode::Esc => {
                self.tag_edit = None;
                self.error = None;
            }
            KeyCode::Tab | KeyCode::BackTab if !e.candidates.is_empty() => {
                let n = e.candidates.len();
                let i = match (e.pick, k.code == KeyCode::Tab) {
                    (None, true) => 0,
                    (None, false) => n - 1,
                    (Some(i), true) => (i + 1) % n,
                    (Some(i), false) => (i + n - 1) % n,
                };
                e.pick = Some(i);
                e.cursor = i;
                e.input = e.candidates[i].clone();
            }
            KeyCode::Up | KeyCode::Down => {
                if e.pick.take().is_some() {
                    e.input.clear();
                }
                let last = e.visible().len().saturating_sub(1);
                e.cursor = if k.code == KeyCode::Up {
                    e.cursor.saturating_sub(1)
                } else {
                    (e.cursor + 1).min(last)
                };
            }
            KeyCode::Char(' ') if !ctrl => {
                if let Some(tag) = e.visible().get(e.cursor).map(|t| t.to_string()) {
                    let model = e.model.clone();
                    return self.toggle_tag(&model, &tag, true);
                }
            }
            KeyCode::Enter => {
                let Some(typed) = crate::agent::brief::normalize_tag(&e.input) else {
                    return PanelEvent::None;
                };
                // todo 0.19.1 #3: typed input may only filter the known
                // candidates; it never creates a new tag. Enter accepts
                // the exact candidate or the unique one the input
                // filters to ("co" → "coding"); anything else is refused.
                let tag = if e.candidates.iter().any(|c| *c == typed) {
                    typed
                } else {
                    let n = e
                        .candidates
                        .iter()
                        .filter(|c| c.starts_with(&typed))
                        .count();
                    if n != 1 {
                        self.note = Some(format!("无匹配历史标签（不可新建）: {typed}"));
                        return PanelEvent::None;
                    }
                    e.candidates
                        .iter()
                        .find(|c| c.starts_with(&typed))
                        .cloned()
                        .expect("exactly one prefix match")
                };
                let model = e.model.clone();
                return self.toggle_tag(&model, &tag, false);
            }
            KeyCode::Backspace if e.input.is_empty() => {
                let model = e.model.clone();
                let mut tags = self.tags_of(&model);
                if let Some(t) = tags.pop() {
                    let note = format!("{model}: tag {t} removed");
                    return self.save_tags(&model, tags, note, &t, false);
                }
            }
            KeyCode::Backspace => {
                e.input.pop();
                e.pick = None;
                e.cursor = 0;
            }
            KeyCode::Char(c) if !ctrl && (c.is_alphanumeric() || matches!(c, '-' | '_' | '.')) => {
                if e.input.chars().count() < crate::agent::brief::TAG_CHARS {
                    e.input.push(c);
                }
                e.pick = None;
                e.cursor = 0;
            }
            _ => {}
        }
        PanelEvent::None
    }

    pub(crate) fn paste(&mut self, s: &str) {
        if let Some(e) = self.tag_edit.as_mut() {
            e.input.extend(
                s.chars()
                    .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '))
                    .take(crate::agent::brief::TAG_CHARS.saturating_sub(e.input.chars().count())),
            );
            e.pick = None;
            e.cursor = 0;
            return;
        }
        if let Some(e) = self.edit.as_mut() {
            e.input.extend(
                s.chars()
                    .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ',')),
            );
        }
    }

    fn move_model_cursor(&mut self, down: bool) {
        use ModelSetting::{Difficulty, OnOff, Price, Quota, Tags, Vision};
        let expanded = self
            .models
            .get(self.model_cursor)
            .is_some_and(|m| self.expanded_models.contains(&m.id));
        match (down, self.model_setting) {
            (true, None) if expanded => self.model_setting = Some(OnOff),
            (true, Some(OnOff)) => self.model_setting = Some(Quota),
            (true, Some(Quota)) => self.model_setting = Some(Price),
            (true, Some(Price)) => self.model_setting = Some(Difficulty),
            (true, Some(Difficulty)) => self.model_setting = Some(Vision),
            (true, Some(Vision)) => self.model_setting = Some(Tags),
            (true, _) if self.model_cursor + 1 < self.models.len() => {
                self.model_cursor += 1;
                self.model_setting = None;
            }
            (false, Some(Tags)) => self.model_setting = Some(Vision),
            (false, Some(Vision)) => self.model_setting = Some(Difficulty),
            (false, Some(Difficulty)) => self.model_setting = Some(Price),
            (false, Some(Price)) => self.model_setting = Some(Quota),
            (false, Some(Quota)) => self.model_setting = Some(OnOff),
            (false, Some(OnOff)) => self.model_setting = None,
            (false, None) if self.model_cursor > 0 => {
                self.model_cursor -= 1;
                self.model_setting = self
                    .expanded_models
                    .contains(&self.models[self.model_cursor].id)
                    .then_some(Tags);
            }
            _ => {}
        }
    }

    fn open_model_row(&mut self) {
        let Some(m) = self.models.get(self.model_cursor) else {
            return;
        };
        match self.model_setting {
            None => {
                self.expanded_models.insert(m.id.clone());
            }
            // The On/Off row: Space toggles and saves at once (Enter
            // confirms, it does not flip back), so the row itself has no
            // sub-editor.
            Some(ModelSetting::OnOff) => {}
            // The Difficulty and Vision rows have no sub-editor either:
            // Enter/→ cycle and save at once, like Space (see `handle_key`).
            Some(ModelSetting::Difficulty | ModelSetting::Vision) => {}
            Some(ModelSetting::Quota) => {
                self.edit = Some(ModelEdit {
                    model: m.id.clone(),
                    input: if m.token_limit == 0 {
                        String::new()
                    } else {
                        human_tokens(m.token_limit)
                    },
                    period: m.period.clone(),
                });
                self.error = None;
            }
            Some(ModelSetting::Price) => {
                self.price_edit = Some(PriceEdit {
                    model: m.id.clone(),
                    input: m
                        .manual_price
                        .map_or_else(String::new, |(i, o)| match m.manual_cache {
                            Some(c) => format!("{i} {o} {c}"),
                            None => format!("{i} {o}"),
                        }),
                });
                self.error = None;
            }
            Some(ModelSetting::Tags) => {
                let mut candidates = self.tag_candidates(&m.id);
                candidates.sort_by_key(|c| !m.tags.contains(c));
                self.tag_edit = Some(TagEdit {
                    model: m.id.clone(),
                    input: String::new(),
                    candidates,
                    pick: None,
                    cursor: 0,
                });
                self.error = None;
            }
        }
    }

    /// Back out of a settings row or fold the selected model, if expanded.
    fn back_model_row(&mut self) -> bool {
        self.model_setting.take().is_some()
            || self
                .models
                .get(self.model_cursor)
                .is_some_and(|m| self.expanded_models.remove(&m.id))
    }

    pub(crate) fn handle_key(&mut self, k: KeyEvent) -> PanelEvent {
        if k.kind == KeyEventKind::Release {
            return PanelEvent::None;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('c') {
            return PanelEvent::Close;
        }
        if self.tag_edit.is_some() {
            return self.tag_key(k, ctrl);
        }
        if let Some(e) = self.price_edit.as_mut() {
            match k.code {
                KeyCode::Left | KeyCode::Esc => {
                    self.price_edit = None;
                    self.error = None;
                }
                KeyCode::Enter => return self.save_price(),
                KeyCode::Backspace => {
                    e.input.pop();
                }
                KeyCode::Char(c) if !ctrl && (c.is_ascii_digit() || matches!(c, '.' | ' ')) => {
                    e.input.push(c)
                }
                _ => {}
            }
            return PanelEvent::None;
        }
        if let Some(e) = self.edit.as_mut() {
            match k.code {
                KeyCode::Left | KeyCode::Esc => {
                    self.edit = None;
                    self.error = None;
                }
                KeyCode::Enter => return self.save_edit(),
                KeyCode::Tab | KeyCode::BackTab => {
                    let i = BALANCE_PERIODS
                        .iter()
                        .position(|p| *p == e.period)
                        .unwrap_or(2);
                    let n = BALANCE_PERIODS.len();
                    let j = if k.code == KeyCode::Tab {
                        (i + 1) % n
                    } else {
                        (i + n - 1) % n
                    };
                    e.period = BALANCE_PERIODS[j].to_owned();
                }
                KeyCode::Backspace => {
                    e.input.pop();
                }
                KeyCode::Char(c)
                    if !ctrl && (c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ',')) =>
                {
                    e.input.push(c)
                }
                _ => {}
            }
            return PanelEvent::None;
        }
        if (self.focus, self.tab) == (Focus::Content, Tab::Models) {
            match k.code {
                KeyCode::Enter | KeyCode::Right => {
                    match self.model_setting {
                        Some(ModelSetting::Difficulty) => return self.cycle_difficulty(),
                        Some(ModelSetting::Vision) => return self.cycle_vision(),
                        _ => {}
                    }
                    self.open_model_row();
                    return PanelEvent::None;
                }
                KeyCode::Left | KeyCode::Esc if self.back_model_row() => return PanelEvent::None,
                _ => {}
            }
        }
        match k.code {
            KeyCode::Esc => return PanelEvent::Close,
            KeyCode::Char('1') => self.switch_tab(Tab::Settings),
            KeyCode::Char('2') => self.switch_tab(Tab::Models),
            KeyCode::Char('3') => self.switch_tab(Tab::Stats),
            KeyCode::Char('e') => {
                if let Some(id) = self.selected_id() {
                    return PanelEvent::EditAccount(id.to_owned());
                }
            }
            KeyCode::Left => self.focus = Focus::List,
            KeyCode::Right => self.focus = Focus::Content,
            KeyCode::Tab | KeyCode::BackTab => {
                let next = match (self.tab, k.code == KeyCode::Tab) {
                    (Tab::Settings, true) | (Tab::Stats, false) => Tab::Models,
                    (Tab::Models, true) | (Tab::Settings, false) => Tab::Stats,
                    (Tab::Stats, true) | (Tab::Models, false) => Tab::Settings,
                };
                self.switch_tab(next);
                self.focus = Focus::Content;
            }
            KeyCode::Up | KeyCode::Down => {
                let down = k.code == KeyCode::Down;
                match (self.focus, self.tab) {
                    // Settings has no rows of its own, so ↑↓ still moves
                    // between accounts after a toggle moved focus there.
                    (Focus::List, _) | (Focus::Content, Tab::Settings) => {
                        let n = self.accounts.len();
                        let old = self.sel;
                        let cur = ListCursor::new(self.sel, n);
                        self.sel = if down { cur.down() } else { cur.up() };
                        if old != self.sel {
                            self.model_cursor = 0;
                            self.expanded_models.clear();
                            self.model_setting = None;
                            self.error = None;
                            self.note = None;
                            self.load_models();
                            self.stats = None;
                            if self.tab == Tab::Stats {
                                self.load_stats();
                            }
                        }
                    }
                    (Focus::Content, Tab::Models) => self.move_model_cursor(down),
                    (Focus::Content, Tab::Stats) => {
                        let n = match &self.stats {
                            Some(Ok(rows)) => rows.len(),
                            _ => 0,
                        };
                        self.stats_scroll = if down {
                            (self.stats_scroll + 1).min(n.saturating_sub(1))
                        } else {
                            self.stats_scroll.saturating_sub(1)
                        };
                    }
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let space = k.code == KeyCode::Char(' ');
                match (self.focus, self.tab) {
                    (Focus::List, _) if !space => self.focus = Focus::Content,
                    (Focus::List, _) => {}
                    (Focus::Content, Tab::Settings) if space => return self.toggle_account(),
                    // Enter is what people press to "save": it must not flip
                    // the switch back. Confirm what is on disk and return to
                    // the list instead.
                    (Focus::Content, Tab::Settings) => {
                        if let Some(a) = self.accounts.get(self.sel) {
                            self.error = None;
                            self.note = Some(format!(
                                "{} is {} · already saved (Space toggles)",
                                a.id,
                                if a.enabled { "on" } else { "off" }
                            ));
                        }
                        self.focus = Focus::List;
                    }
                    (Focus::Content, Tab::Models) => return self.toggle_model(),
                    (Focus::Content, Tab::Stats) => {}
                }
            }
            _ => {}
        }
        PanelEvent::None
    }

    // ── drawing ──────────────────────────────────────────────────────

    fn hints(&self) -> &'static str {
        if self.tag_edit.is_some() {
            return "↑↓ tag · Space toggle (saved at once) · Esc done · type to filter · Tab/Enter pick · Backspace removes last";
        }
        if self.price_edit.is_some() {
            if self.error.is_some() {
                return "fix the prices and press Enter to retry · Esc cancel the edit";
            }
            return "type \"in out [cache]\" USD per Mtok · empty Enter clears · Enter save · Esc cancel";
        }
        if self.edit.is_some() {
            if self.error.is_some() {
                return "fix the limit and press Enter to retry · Esc cancel the edit";
            }
            return "type limit (0, 500k, 20M) · Tab period · Enter save · Esc cancel";
        }
        match (self.focus, self.tab) {
            (Focus::List, _) => "↑↓ account · →/Enter content · Tab/1/2/3 tab · e edit · Esc close",
            (Focus::Content, Tab::Settings) => "Space toggle (saved at once) · ↑↓ account · ←/Enter list · Tab/1/2/3 tab · Esc close",
            (Focus::Content, Tab::Models) => {
                if self.model_setting == Some(ModelSetting::Difficulty) {
                    "↑↓ rows · Space/Enter/→ cycle max difficulty (saved at once) · ←/Esc model · Tab/1/2/3 tab"
                } else if self.model_setting == Some(ModelSetting::Vision) {
                    "↑↓ rows · Space/Enter/→ cycle vision auto/on/off (saved at once) · ←/Esc model · Tab/1/2/3 tab"
                } else if self.model_setting.is_some() {
                    "↑↓ rows · Space toggle (saved at once) · →/Enter edit · ←/Esc model · Tab/1/2/3 tab"
                } else if self.models.get(self.model_cursor).is_some_and(|m| self.expanded_models.contains(&m.id)) {
                    "↑↓ rows · Space toggle (saved at once) · ←/Esc collapse · Tab/1/2/3 tab"
                } else {
                    "↑↓ rows · →/Enter expand · Space toggle (saved at once) · ← list · Esc close · Tab/1/2/3 tab"
                }
            }
            (Focus::Content, Tab::Stats) => "↑↓ scroll · ← list · Tab/1/2/3 tab · Esc close",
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
        let Some(mut body) = frame(buf, area, "Accounts", &subtitle, self.hints()) else {
            return;
        };
        let status = match (&self.error, &self.note) {
            (Some(e), _) => Some(Line::styled(
                format!(" {}", sanitize(e)),
                Style::default().fg(Color::Red),
            )),
            (None, Some(n)) => Some(Line::styled(
                format!(" ✓ {}", sanitize(n)),
                Style::default().fg(Color::Green),
            )),
            _ => None,
        };
        if let Some(s) = status {
            if body.height >= 2 {
                Paragraph::new(s).render(
                    Rect {
                        y: body.bottom() - 1,
                        height: 1,
                        ..body
                    },
                    buf,
                );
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
        let left_w = (body.width / 3)
            .clamp(16, 34)
            .min(body.width.saturating_sub(10));
        let left = Rect {
            width: left_w,
            ..body
        };
        let sep = Rect {
            x: body.x + left_w,
            width: 1,
            ..body
        };
        let right = Rect {
            x: body.x + left_w + 2,
            width: body.width.saturating_sub(left_w + 2),
            ..body
        };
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
            let head = format!(
                "{mark}{} {} · {} models",
                sanitize(&a.id),
                if a.enabled { "on" } else { "off" },
                a.chat_models
            );
            lines.push(Line::styled(truncate_to_width(&head, w), style));
            let (label, color) = &a.balance;
            lines.push(Line::styled(
                truncate_to_width(&format!("    {}", sanitize(label)), w),
                Style::default().fg(*color),
            ));
        }
        let visible = area.height as usize;
        let scroll = follow(self.sel * 2 + 1, visible);
        Paragraph::new(lines)
            .scroll((scroll as u16, 0))
            .render(area, buf);
    }

    fn tab_bar(&self) -> Line<'static> {
        let mut spans = Vec::new();
        for (n, t, name) in [
            (1, Tab::Settings, "Settings"),
            (2, Tab::Models, "Models"),
            (3, Tab::Stats, "Stats"),
        ] {
            let style = if t == self.tab {
                let s = Style::default()
                    .add_modifier(Modifier::BOLD)
                    .fg(Color::Cyan);
                if self.focus == Focus::Content {
                    s.add_modifier(Modifier::UNDERLINED)
                } else {
                    s
                }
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
        let body = Rect {
            y: area.y + 1,
            height: area.height.saturating_sub(1),
            ..area
        };
        let (lines, cursor) = match self.tab {
            Tab::Settings => (self.settings_lines(), None),
            Tab::Models => self.model_lines(body.width as usize),
            Tab::Stats => (self.stats_lines(body.width as usize), None),
        };
        let scroll = match self.tab {
            Tab::Stats => self.stats_scroll,
            _ => cursor.map_or(0, |c| follow(c, body.height as usize)),
        };
        if self.tab == Tab::Stats && lines.len() > 2 && body.height > 2 {
            // Keep the legend and header fixed; scroll only the rows.
            let (head, rows) = lines.split_at(2);
            Paragraph::new(head.to_vec()).render(Rect { height: 2, ..body }, buf);
            let rest = Rect {
                y: body.y + 2,
                height: body.height - 2,
                ..body
            };
            Paragraph::new(rows.to_vec())
                .scroll((scroll as u16, 0))
                .render(rest, buf);
            return;
        }
        Paragraph::new(lines)
            .scroll((scroll as u16, 0))
            .render(body, buf);
    }

    fn stats_lines(&self, width: usize) -> Vec<Line<'static>> {
        match &self.stats {
            Some(Ok(rows)) => stats_table(rows, width),
            Some(Err(e)) => vec![Line::styled(
                format!("stats unavailable: {}", sanitize(e)),
                Style::default().fg(Color::Yellow),
            )],
            None => vec![Line::styled("stats unavailable", dim())],
        }
    }

    fn settings_lines(&self) -> Vec<Line<'static>> {
        let Some(a) = self.accounts.get(self.sel) else {
            return Vec::new();
        };
        let focused = self.focus == Focus::Content;
        let toggle = format!("[{}] Enabled", if a.enabled { "x" } else { " " });
        let toggle_style = if focused {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().add_modifier(Modifier::BOLD)
        };
        let field = |k: &str, v: String, style: Style| {
            Line::from(vec![
                Span::styled(format!("{k:<13}"), dim()),
                Span::styled(v, style),
            ])
        };
        let mut out = vec![
            Line::raw(""),
            Line::from(vec![
                Span::styled(toggle, toggle_style),
                Span::styled(
                    if a.enabled {
                        "  account on in every profile"
                    } else {
                        "  account off: none of its models take work"
                    },
                    if a.enabled {
                        dim()
                    } else {
                        Style::default().fg(Color::Yellow)
                    },
                ),
            ]),
            Line::raw(""),
            field("Endpoint", sanitize(&a.endpoint), Style::default()),
            field("Protocol", sanitize(&a.protocol), Style::default()),
            field("Credentials", a.credentials.to_string(), Style::default()),
            field("Chat models", a.chat_models.to_string(), Style::default()),
            field(
                "Balance",
                sanitize(&a.balance.0),
                Style::default().fg(a.balance.1),
            ),
            Line::raw(""),
        ];
        out.push(Line::styled(
            format!(
                "e: edit endpoint/credentials (/account edit {})",
                sanitize(&a.id)
            ),
            dim(),
        ));
        out
    }

    fn model_lines(&self, width: usize) -> (Vec<Line<'static>>, Option<usize>) {
        let Some(a) = self.accounts.get(self.sel) else {
            return (Vec::new(), None);
        };
        let mut out = Vec::new();
        if !a.enabled {
            out.push(Line::styled(
                "account disabled: all models off",
                Style::default().fg(Color::Yellow),
            ));
        }
        if self.models.is_empty() {
            out.push(Line::styled(
                "no chat models known (run /model refresh)",
                dim(),
            ));
            return (out, None);
        }
        let id_w = self
            .models
            .iter()
            .map(|m| m.id.chars().count())
            .max()
            .unwrap_or(0)
            .clamp(8, 40)
            .min(width.saturating_sub(34).max(8));
        out.push(Line::styled(
            format!(
                "  {:<id_w$}  {:<4}  {:>9}  {:<6}  {}",
                "model", "on", "limit", "period", "used"
            ),
            dim(),
        ));
        let mut cursor = None;
        let mut tag_cursor = None;
        let selected_style = Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED);
        let edit_style = Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD);
        for (i, m) in self.models.iter().enumerate() {
            let expanded = self.expanded_models.contains(&m.id);
            let cur = i == self.model_cursor && self.model_setting.is_none();
            let focused = cur && self.focus == Focus::Content;
            if cur {
                cursor = Some(out.len());
            }
            let name = truncate_to_width(&sanitize(&m.id), id_w);
            let limit = if m.token_limit == 0 {
                "unlimited".to_string()
            } else {
                human_tokens(m.token_limit)
            };
            let used = if m.token_limit == 0 {
                human_tokens(m.used)
            } else {
                format!("{} / {}", human_tokens(m.used), human_tokens(m.token_limit))
            };
            let mut text = format!(
                "{}{name:<id_w$}  {:<4}  {limit:>9}  {:<6}  {used}",
                if expanded { "▾ " } else { "▸ " },
                if m.enabled { "on" } else { "off" },
                m.period
            );
            if !m.tags.is_empty() {
                text.push_str(&format!("  #{}", sanitize(&m.tags.join(" #"))));
            }
            let mut style = Style::default();
            if !a.enabled || !m.enabled {
                style = dim();
            } else if m.token_limit > 0 && m.used >= m.token_limit {
                style = Style::default().fg(Color::Red);
            }
            if focused {
                style = style.patch(selected_style);
            }
            out.push(Line::styled(text, style));
            if !expanded {
                continue;
            }
            let mut setting_line = |setting, spans| {
                let cur = i == self.model_cursor && self.model_setting == Some(setting);
                if cur {
                    cursor = Some(out.len());
                }
                let line = Line::from(spans);
                // While the checklist is open its row carries the highlight.
                let listing = setting == ModelSetting::Tags && self.tag_edit.is_some();
                out.push(if cur && self.focus == Focus::Content && !listing {
                    line.style(selected_style)
                } else {
                    line
                });
            };
            setting_line(ModelSetting::OnOff, {
                let mut onoff = vec![
                    Span::raw("  On/Off: "),
                    Span::styled(if m.enabled { "on" } else { "off" }, edit_style),
                ];
                if !m.enabled {
                    onoff.push(Span::styled("  (off: hidden in /profile & /model)", dim()));
                }
                onoff
            });
            let mut quota = vec![Span::raw("  Quota: ")];
            if let Some(e) = self.edit.as_ref().filter(|e| e.model == m.id) {
                quota.push(Span::styled(
                    format!("{}▏ <{}>", sanitize(&e.input), e.period),
                    edit_style,
                ));
            } else {
                quota.push(Span::raw(format!("{limit} / {}", m.period)));
            }
            setting_line(ModelSetting::Quota, quota);
            let price_text = |p: (f32, f32)| {
                let f = |v: f32| {
                    let s = format!("{v:.4}");
                    s.trim_end_matches('0').trim_end_matches('.').to_string()
                };
                match m.price_cache {
                    Some(c) => format!("{} in / {} out / {} cache USD/Mtok", f(p.0), f(p.1), f(c)),
                    None => format!("{} in / {} out USD/Mtok", f(p.0), f(p.1)),
                }
            };
            let mut price = vec![Span::raw("  Price: ")];
            let price_edit = self.price_edit.as_ref().filter(|e| e.model == m.id);
            if let Some(e) = price_edit {
                price.push(Span::styled(format!("{}▏", sanitize(&e.input)), edit_style));
                if let Some((_, p)) = m.price.as_ref() {
                    price.push(Span::styled(format!("  ({})", price_text(*p)), dim()));
                }
            } else {
                match m.price.as_ref() {
                    Some((src, p)) => {
                        price.push(Span::raw(price_text(*p)));
                        price.push(Span::styled(format!("  ({src})"), dim()));
                    }
                    None => price.push(Span::styled(String::from("unknown"), dim())),
                }
            }
            setting_line(ModelSetting::Price, price);
            setting_line(
                ModelSetting::Difficulty,
                vec![
                    Span::raw("  Difficulty: "),
                    Span::styled(
                        difficulty_dots(m.max_difficulty),
                        Style::default().fg(Color::Green),
                    ),
                    Span::raw(format!(" {}", difficulty_label(m.max_difficulty))),
                    Span::styled("  (hardest task it takes)", dim()),
                ],
            );
            setting_line(
                ModelSetting::Vision,
                vec![
                    Span::raw("  Vision: "),
                    Span::styled(yes_no(m.vision), edit_style),
                    Span::styled(format!("  ({})", m.vision_source), dim()),
                ],
            );
            let current = if m.tags.is_empty() {
                "none".to_string()
            } else {
                sanitize(&m.tags.join(", "))
            };
            let tag_edit = self.tag_edit.as_ref().filter(|e| e.model == m.id);
            let mut tags = vec![Span::raw("  Tags: ")];
            if let Some(e) = tag_edit {
                tags.push(Span::styled(format!("{}▏", sanitize(&e.input)), edit_style));
                tags.push(Span::raw(format!("  ({current})")));
            } else {
                tags.push(Span::raw(current));
            }
            setting_line(ModelSetting::Tags, tags);
            if let Some(e) = tag_edit {
                let visible = e.visible();
                if visible.is_empty() {
                    let empty = if e.candidates.is_empty() {
                        "    no known tags yet"
                    } else {
                        "    no matching tag"
                    };
                    tag_cursor = Some(out.len());
                    out.push(Line::styled(truncate_to_width(empty, width), dim()));
                }
                for (row, tag) in visible.into_iter().enumerate() {
                    let mark = if m.tags.contains(tag) { "✓" } else { " " };
                    let text = format!("    [{mark}] {}", sanitize(tag));
                    let mut style = Style::default();
                    if row == e.cursor {
                        tag_cursor = Some(out.len());
                        style = selected_style;
                    }
                    out.push(Line::styled(truncate_to_width(&text, width), style));
                }
            }
        }
        (out, tag_cursor.or(cursor))
    }
}

#[cfg(test)]
pub(crate) mod tests;
