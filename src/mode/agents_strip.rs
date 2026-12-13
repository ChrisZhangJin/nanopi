//! Agents-strip data model and pure renderer (Phase 5, D-02/D-03/D-07/D-08).
//!
//! Isolated from `tui.rs` so it is unit-testable on a bare [`Buffer`] and so
//! the render path is provably IO-free (UI-04): `refresh()` is the only
//! function that touches the filesystem; `draw_agents_strip`,
//! `collapsed_rows` and `strip_height` read only in-memory cached data.
//!
//! Display-only (UI-03): this module has no function that takes
//! `&AgentRegistry` mutably or calls `stop`/`set_state`/`reactivate`.

use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::Instant;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};

use crate::agent::brief::front_matter_get;
use crate::agent_registry::{AgentEntry, AgentState};

mod provider_state;
mod redact;
mod render;
mod text;
mod transcript;

#[allow(unused_imports)]
use self::{provider_state::*, redact::*, render::*, text::*, transcript::*};

pub use self::provider_state::{ProviderState, STALE_STREAK_MS};
pub(crate) use self::redact::redact;
pub use self::render::{
    draw_agents_strip, expanded_detail_lines, live_status_text, NARROW_COLS, QUIET_SHOW_MS,
};
pub use self::text::glyph_for;
pub(crate) use self::text::{display_safe, display_width, sanitize, truncate_to_width};
pub(crate) use self::transcript::{read_tail_lines, worker_cwd};

/// Re-read the transcript tail for a `Running` agent at most this often.
const TRANSCRIPT_THROTTLE_SECS: u64 = 1;
/// Read at most the last 64 KiB of `transcript.jsonl` (T-05-02).
const TRANSCRIPT_TAIL_BYTES: u64 = 64 * 1024;
/// How long an agent that just ended stays on the strip, showing how it
/// ended, before it leaves.
pub const LINGER_SECS: u64 = 30;

/// How an agent ended, for people: `done`, `stopped: hit the turn limit
/// · /agents continue a1 · or raise [agent] max_turns`, `failed: timed
/// out after 10800s · /agents continue a1 · or raise [agent]
/// timeout_secs`. Built from its state and `report.md`
/// (which records the `limit:` that stopped it). Pure.
pub fn outcome_from_report(state: AgentState, report: Option<&str>) -> String {
    let fm = |key: &str| {
        report
            .and_then(|r| front_matter_get(r, key))
            .map(|v| sanitize(&v))
    };
    // How to pick it up again, when the report names the agent.
    let resume = fm("id")
        .map(|id| format!(" · /agents continue {id}"))
        .unwrap_or_default();
    match state {
        AgentState::Completed => "done".to_string(),
        AgentState::LimitReached => match fm("limit").as_deref() {
            // The report's `turns` counts differently from `max_turns`,
            // so no number here: it read as the limit itself.
            Some("max_turns") => format!("stopped: hit the turn limit{resume} · or raise [agent] max_turns"),
            Some("token_budget") => format!(
                "stopped: token budget ({} tokens){resume} · set by [agent] token_budget (or account [budget]): raise or remove it",
                fm("tokens").unwrap_or_else(|| "?".into())
            ),
            _ => format!("stopped: hit a limit{resume} · see [agent] in config.toml"),
        },
        AgentState::Failed => {
            // The first line of the report's summary says why.
            let why = report
                .and_then(|r| r.split_once("\n## Summary\n"))
                .and_then(|(_, rest)| rest.lines().map(str::trim).find(|l| !l.is_empty()))
                .map(|l| truncate_to_width(&sanitize(l), 80))
                .unwrap_or_else(|| "see its report".to_string());
            let hint = if why.contains("timed out") { " · or raise [agent] timeout_secs" } else { "" };
            format!("failed: {why}{resume}{hint}")
        }
        AgentState::Stopped => "stopped".to_string(),
        AgentState::Interrupted => "interrupted".to_string(),
        AgentState::Running | AgentState::Queued => state.as_str().to_string(),
    }
}

/// How long the progress bar takes to glide to a newly reported step.
const EASE_MS: f64 = 700.0;
/// Progress bar width in the live strip.
const BAR_W: usize = 12;
/// Keep the last N tool_call entries as the activity log.
const ACTIVITY_LINES: usize = 3;

/// Format an elapsed [`std::time::Duration`] as "Ns" / "MmSSs" / "HhMMm".
pub(crate) use crate::util::duration::hms as format_elapsed;

/// Cached, display-ready state for one agent. All fields are populated by
/// [`AgentsView::refresh`]; nothing here is read from disk by draw code.
#[derive(Debug, Clone)]
pub struct AgentInfo {
    pub id: String,
    pub state: AgentState,
    pub started: Instant,
    /// Set the first time `state.is_terminal()` becomes true; used for
    /// "most recently finished" ordering.
    pub finished_seen: Option<Instant>,
    pub role: Option<String>,
    pub model: Option<String>,
    pub description: String,
    /// The brief's `name:` (`agent::names`): who the user knows it as.
    pub codename: Option<String>,
    /// How it ended ([`outcome_from_report`]); `None` while live.
    pub outcome: Option<String>,
    pub activity: Vec<String>,
    /// Last [`ACTIVITY_LINES`] completed tool calls, oldest first, with
    /// `true` when the result was not an error.
    pub recent: Vec<(String, bool)>,
    pub turns: Option<String>,
    pub tokens: Option<String>,
    /// Prompt-cache sample: final `cache-sample.json`, else the running
    /// `cache-live.json` ([`crate::agent::brief::read_cache_sample`]).
    pub cache: Option<crate::event::CacheSample>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub report_path: PathBuf,
    pub report_exists: bool,
    pub dir: PathBuf,
    steps: Vec<String>,
    submitted: u16,
    /// Fraction shown when the submitted count last changed, and when.
    ease_from: f64,
    ease_at: Option<Instant>,
    pid: Option<u32>,
    last_activity_read: Option<Instant>,
    transcript_start: Option<u64>,
    pending_tool: Option<PendingTool>,
    /// What the newest live transcript entry says the run is doing.
    phase: Phase,
    /// Provider-failure state for the current attempt (from the worker's event file).
    provider: Option<ProviderState>,
    last_state_for_reread: AgentState,
    /// The attempt's working directory (its transcript `session` line);
    /// tool paths under it are shown relative.
    cwd: Option<String>,
    /// `tool_call` entries counted so far in this attempt, and the byte
    /// offset in the transcript up to which they were counted: each
    /// refresh scans only the newly appended bytes.
    tool_calls: usize,
    calls_scanned: u64,
    /// Live projection of the worker's timeline (design §2.2), refreshed by
    /// the background timeline poll. `None` for legacy workers (no journal),
    /// which keep the `Phase`/`ProviderState` display (T20).
    pub live: Option<crate::agent::worker_timeline::LiveView>,
    /// Current watchdog `info` marker (`⊙ headers_slow 47s`), set by the
    /// TUI from `watchdog::WatchdogState::info_marker` each tick and shown at
    /// the end of the running status. `None` as soon as the condition is gone.
    pub watch_note: Option<String>,
    /// The running tool's usual duration from the watchdog baseline
    /// (`expected ~45s`), set by the TUI each tick from
    /// `watchdog::WatchdogState::expect_hint`. `None` without a baseline.
    pub tool_expect: Option<String>,
}

fn display_model(entry: &AgentEntry) -> Option<String> {
    entry
        .route
        .short_model()
        .map(sanitize)
        .filter(|model| !model.trim().is_empty() && model != "(inherit)")
}

fn clip_label(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        text.to_owned()
    } else if width > 0 {
        format!("{}…", truncate_to_width(text, width - 1))
    } else {
        String::new()
    }
}

impl AgentInfo {
    fn attempt_events(&self, _now: Instant) -> Option<ProviderState> {
        // `from_events` restarts at each attempt_start, so only the current
        // attempt's failures can contribute.
        let events = crate::agent::worker_events::tail(&self.dir, 200);
        ProviderState::from_events(&events, crate::provider::health::now())
    }

    fn new(entry: &AgentEntry, now: Instant) -> Self {
        let mut info = AgentInfo {
            id: entry.id.clone(),
            state: entry.state,
            started: entry.started,
            finished_seen: if entry.state.is_terminal() {
                Some(now)
            } else {
                None
            },
            role: None,
            model: display_model(entry),
            description: String::new(),
            codename: None,
            outcome: None,
            activity: Vec::new(),
            recent: Vec::new(),
            turns: None,
            tokens: None,
            cache: None,
            worktree: None,
            branch: None,
            report_path: entry.dir.join("report.md"),
            report_exists: false,
            dir: entry.dir.clone(),
            steps: Vec::new(),
            submitted: 0,
            ease_from: 0.0,
            ease_at: None,
            pid: entry.pid,
            last_activity_read: None,
            transcript_start: entry.transcript_start,
            pending_tool: None,
            phase: Phase::Starting,
            provider: None,
            last_state_for_reread: entry.state,
            cwd: None,
            tool_calls: 0,
            calls_scanned: 0,
            live: None,
            watch_note: None,
            tool_expect: None,
        };
        info.reread_brief_and_report();
        info
    }

    fn reread_brief_and_report(&mut self) {
        let brief = std::fs::read_to_string(self.dir.join("brief.md")).unwrap_or_default();
        self.steps = crate::agent::brief::load_plan(&self.dir)
            .map(|p| p.step_texts())
            .unwrap_or_default();
        self.role = front_matter_get(&brief, "role").map(|s| sanitize(&s));
        let label =
            front_matter_get(&brief, "label").filter(|s| !s.trim().is_empty() && s != "(none)");
        let description = label.unwrap_or_else(|| {
            // Fall back to the first non-empty line of the brief body, then role.
            body_first_line(&brief).unwrap_or_else(|| self.role.clone().unwrap_or_default())
        });
        self.description = sanitize(&description);
        self.codename = front_matter_get(&brief, "name")
            .map(|s| sanitize(&s))
            .filter(|s| !s.trim().is_empty() && s != "(none)");

        self.report_path = self.dir.join("report.md");
        let report = std::fs::read_to_string(&self.report_path).ok();
        self.report_exists = report.is_some();
        self.cache = crate::agent::brief::read_cache_sample(&self.dir);
        self.outcome = self
            .state
            .is_terminal()
            .then(|| outcome_from_report(self.state, report.as_deref()));
        match &report {
            Some(r) => {
                self.turns = front_matter_get(r, "turns");
                self.tokens = front_matter_get(r, "tokens");
                self.worktree = front_matter_get(r, "worktree").map(|s| sanitize(&s));
                self.branch = front_matter_get(r, "branch").map(|s| sanitize(&s));
            }
            None => {
                self.worktree = front_matter_get(&brief, "worktree").map(|s| sanitize(&s));
                self.branch = front_matter_get(&brief, "branch").map(|s| sanitize(&s));
            }
        }
    }

    /// Number of archived plan steps; 0 when this dispatch has no plan.
    pub fn total_steps(&self) -> usize {
        self.steps.len()
    }

    fn steps_done(&self) -> usize {
        self.submitted.count_ones() as usize
    }

    fn reread_submissions(&mut self, now: Instant) {
        let submitted = crate::agent::brief::submitted_steps(&self.dir, self.total_steps());
        if submitted.count_ones() != self.submitted.count_ones() {
            self.ease_from = self.shown_fraction(now).unwrap_or(0.0);
            self.ease_at = Some(now);
        }
        self.submitted = submitted;
    }

    /// The bar's fill at `now`: the reported fraction, eased (cubic out,
    /// [`EASE_MS`]) from where it stood when the last step was reported.
    /// `None` while there is no step count to measure against.
    pub fn shown_fraction(&self, now: Instant) -> Option<f64> {
        let total = self.total_steps();
        if total == 0 {
            return None;
        }
        let target = self.steps_done().min(total) as f64 / total as f64;
        let Some(at) = self.ease_at else {
            return Some(target);
        };
        let t = (now.saturating_duration_since(at).as_millis() as f64 / EASE_MS).min(1.0);
        let e = 1.0 - (1.0 - t).powi(3);
        Some(self.ease_from + (target - self.ease_from) * e)
    }

    /// A planned worker has determinate progress, starting at 0/N.
    pub fn has_progress(&self) -> bool {
        self.total_steps() > 0
    }

    /// Honest busy counts for an agent without a plan: `12 calls · 4m12s`.
    fn busy_counts(&self, now: Instant) -> String {
        format!(
            "{} · {}",
            self.calls_label(),
            format_elapsed(elapsed_secs_for(self, now))
        )
    }

    fn calls_label(&self) -> String {
        let n = self.tool_calls;
        format!("{n} call{}", if n == 1 { "" } else { "s" })
    }

    /// Tool calls made so far in the current attempt.
    pub fn tool_calls(&self) -> usize {
        self.tool_calls
    }

    fn reread_activity(&mut self, now: Instant) {
        let transcript = self.dir.join("transcript.jsonl");
        if self.cwd.is_none() {
            self.cwd = session_cwd(&transcript, self.transcript_start.unwrap_or(0));
        }
        let start = self.transcript_start.unwrap_or(0).max(self.calls_scanned);
        let (added, scanned) = count_tool_calls(&transcript, start);
        self.tool_calls += added;
        self.calls_scanned = scanned;
        let (activity, recent, phase) =
            tail_activity(&transcript, self.transcript_start, self.cwd.as_deref(), now);
        self.activity = activity;
        self.recent = recent;
        self.pending_tool = match &phase {
            Phase::InFlight(tool) => Some(tool.clone()),
            _ => None,
        };
        self.phase = phase;
        // Events before the latest attempt_start are discarded by from_events.
        self.provider = self.attempt_events(now);
        self.cache = crate::agent::brief::read_cache_sample(&self.dir);
        self.reread_submissions(now);
        self.last_activity_read = Some(now);
    }
}

/// Cache of all agents observed this run, in last-seen-snapshot order.
#[derive(Debug, Default, Clone)]
pub struct AgentsView {
    agents: Vec<AgentInfo>,
    /// Width of the last detailed draw, so `detailed_strip_height` can
    /// count the activity's continuation rows without a width argument.
    /// 0 until the first draw (no continuation rows yet).
    wrap_width: std::cell::Cell<u16>,
    /// Terminal rows at the last detailed draw; caps the wrapped rows.
    wrap_term_rows: std::cell::Cell<u16>,
    /// Latest watchdog result or heartbeat, for the strip's bottom row.
    watch: WatchStatus,
}

/// How long a scan's own line (a warning or a `cleared`) stays on the
/// watchdog row before a current info finding or the heartbeat may
/// replace it. A newer line always replaces it at once.
pub const WATCH_EVENT_HOLD: std::time::Duration = std::time::Duration::from_secs(60);

/// The strip's bottom row: the most recent watchdog result
/// (`watchdog 11:04 · a1: headers_slow 62s`) or, with nothing found, a
/// heartbeat (`watchdog ✓ 11:04 · checked 1 agent`). Fed by the TUI after
/// each real scan; display only — notifications are unaffected.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchStatus {
    /// Latest result text, whether it is a warning, and its local HH:MM.
    finding: Option<(String, bool, String)>,
    /// When `finding` came from a scan line (warning or `cleared`).
    event_at: Option<Instant>,
    /// Last real check: local HH:MM and how many agents it covered.
    checked: Option<(String, usize)>,
}

impl WatchStatus {
    /// Record one real scan. `lines` are the scan's own lines (warnings,
    /// `cleared`), `info` the current info finding if any, `active` whether
    /// any finding (info or warning) is still current, `checked` how many
    /// live agents the scan covered and `clock` the local `HH:MM`.
    pub fn record(
        &mut self,
        lines: &[(String, crate::watchdog::Tone)],
        info: Option<String>,
        active: bool,
        checked: usize,
        now: Instant,
        clock: &str,
    ) {
        use crate::watchdog::Tone;
        self.checked = Some((clock.to_string(), checked));
        let newest = lines
            .iter()
            .rev()
            .find(|(_, t)| *t == Tone::Warn)
            .or(lines.last());
        if let Some((text, tone)) = newest {
            let text = text.trim_start_matches(['⊙', '⚠']).trim_start();
            self.finding = Some((sanitize(text), *tone == Tone::Warn, clock.to_string()));
            self.event_at = Some(now);
            return;
        }
        if self
            .event_at
            .is_some_and(|t| now.saturating_duration_since(t) < WATCH_EVENT_HOLD)
        {
            return;
        }
        if let Some(info) = info {
            self.finding = Some((sanitize(&info), false, clock.to_string()));
            self.event_at = None;
        } else if !active {
            self.finding = None;
            self.event_at = None;
        }
        // Otherwise a warning is still current: it stays shown.
    }

    /// The row's text and whether it is a warning (yellow; else grey).
    /// `None` before the first scan.
    pub fn line(&self) -> Option<(String, bool)> {
        if let Some((text, warn, at)) = &self.finding {
            return Some((format!("watchdog {at} · {text}"), *warn));
        }
        let (at, n) = self.checked.as_ref()?;
        Some((
            format!(
                "watchdog ✓ {at} · checked {n} agent{}",
                if *n == 1 { "" } else { "s" }
            ),
            false,
        ))
    }
}

impl AgentsView {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.agents.is_empty()
    }

    pub fn len(&self) -> usize {
        self.agents.len()
    }

    pub fn agents(&self) -> &[AgentInfo] {
        &self.agents
    }

    /// Mutable access for the timeline poll, which publishes each worker's
    /// last `LiveView` into its `AgentInfo`. Only `live` is written there.
    pub fn agents_mut(&mut self) -> &mut [AgentInfo] {
        &mut self.agents
    }

    /// Latest watchdog result for the strip's bottom row.
    pub fn watch(&self) -> &WatchStatus {
        &self.watch
    }

    pub fn watch_mut(&mut self) -> &mut WatchStatus {
        &mut self.watch
    }

    /// Rows the watchdog line adds under the agent rows: one when there is
    /// something to show and an agent is running, else none. Callers that
    /// lack room (short terminal, small area) drop it before anything else.
    pub fn watch_rows(&self) -> u16 {
        let running = self.agents.iter().any(|a| a.state == AgentState::Running);
        u16::from(running && self.watch.line().is_some())
    }

    /// Agents still queued or running (the rest are lingering after
    /// they ended).
    pub fn live_count(&self) -> usize {
        self.agents
            .iter()
            .filter(|a| !a.state.is_terminal())
            .count()
    }

    /// Column width of the last draw (`0` before the first one). The agent
    /// panel's split draws the strip in a narrower column than the full
    /// terminal, so heights measured between draws have to be told the
    /// width they will actually be drawn at — see [`AgentsView::note_draw_area`].
    pub fn draw_width(&self) -> u16 {
        self.wrap_width.get()
    }

    /// Record the area the strip is drawn (or about to be measured) in, so
    /// `detailed_strip_height` counts continuation rows at the real width.
    pub fn note_draw_area(&self, width: u16, term_rows: u16) {
        self.wrap_width.set(width);
        self.wrap_term_rows.set(term_rows);
    }

    /// Update the cache from a fresh registry snapshot (UI-03: read-only
    /// w.r.t. the registry — only ever called with a `&[AgentEntry]` that
    /// was already snapshotted elsewhere).
    ///
    /// IO (brief.md/report.md reads) happens only when an id is first seen
    /// or its state changes; the transcript tail is re-read for `Running`
    /// agents at most once per second (T-05-02).
    pub fn refresh(&mut self, snapshot: &[AgentEntry], now: Instant) {
        use std::collections::HashSet;
        // Live agents are shown. One that ends stays for LINGER_SECS with
        // how it ended (a limit, a failure), so it does not simply vanish;
        // one already finished when first seen is not shown at all.
        let linger = std::time::Duration::from_secs(LINGER_SECS);
        let live: Vec<&AgentEntry> = snapshot
            .iter()
            .filter(|e| {
                !e.state.is_terminal()
                    || self.agents.iter().any(|a| {
                        a.id == e.id
                            && a.finished_seen
                                .is_none_or(|t| now.saturating_duration_since(t) < linger)
                    })
            })
            .collect();
        let seen: HashSet<&str> = live.iter().map(|e| e.id.as_str()).collect();
        self.agents.retain(|a| seen.contains(a.id.as_str()));

        for entry in live {
            if let Some(info) = self.agents.iter_mut().find(|a| a.id == entry.id) {
                let state_changed = info.last_state_for_reread != entry.state;
                info.state = entry.state;
                info.model = display_model(entry);
                if info.pid != entry.pid || info.transcript_start != entry.transcript_start {
                    info.pid = entry.pid;
                    info.transcript_start = entry.transcript_start;
                    info.pending_tool = None;
                    info.phase = Phase::Starting;
                    info.last_activity_read = None;
                    info.cwd = None;
                    info.tool_calls = 0;
                    info.calls_scanned = 0;
                }
                if state_changed {
                    if entry.state.is_terminal() && info.finished_seen.is_none() {
                        info.finished_seen = Some(now);
                    }
                    info.last_state_for_reread = entry.state;
                    info.reread_brief_and_report();
                    if entry.state != AgentState::Running {
                        info.reread_submissions(now);
                    }
                }
                if entry.state != AgentState::Running {
                    info.pending_tool = None;
                    info.phase = Phase::Starting;
                } else {
                    let stale = match info.last_activity_read {
                        None => true,
                        Some(t) => now.duration_since(t).as_secs() >= TRANSCRIPT_THROTTLE_SECS,
                    };
                    if stale {
                        info.reread_activity(now);
                    }
                }
            } else {
                let mut info = AgentInfo::new(entry, now);
                if entry.state == AgentState::Running {
                    info.reread_activity(now);
                } else {
                    info.reread_submissions(now);
                }
                self.agents.push(info);
            }
        }
    }
}

/// One rendered, ordered row: either a real agent line or the collapsed
/// "+K more" summary row.
#[derive(Debug, Clone)]
pub enum StripRow<'a> {
    Agent(&'a AgentInfo),
    More { count: usize, running: usize },
}

/// Order agents failed -> running -> queued -> most-recently-finished
/// (D-02), then cap to at most 3 rows, collapsing the remainder into a
/// "+K more (R running)" row.
pub fn collapsed_rows(view: &AgentsView) -> Vec<StripRow<'_>> {
    let ordered = ordered_agents(view);
    if ordered.len() <= 3 {
        return ordered.into_iter().map(StripRow::Agent).collect();
    }
    let shown = &ordered[..2];
    let rest = &ordered[2..];
    let running = rest
        .iter()
        .filter(|a| a.state == AgentState::Running)
        .count();
    let mut rows: Vec<StripRow> = shown.iter().map(|a| StripRow::Agent(a)).collect();
    rows.push(StripRow::More {
        count: rest.len(),
        running,
    });
    rows
}

fn rank(state: AgentState) -> u8 {
    match state {
        AgentState::Failed => 0,
        AgentState::Running => 1,
        AgentState::Queued => 2,
        // Terminal-but-not-failed states sort by recency within this bucket.
        _ => 3,
    }
}

fn ordered_agents(view: &AgentsView) -> Vec<&AgentInfo> {
    let mut v: Vec<&AgentInfo> = view.agents.iter().collect();
    v.sort_by(|a, b| {
        let ra = rank(a.state);
        let rb = rank(b.state);
        if ra != rb {
            return ra.cmp(&rb);
        }
        if ra == 3 {
            // Most recently finished first.
            let fa = a.finished_seen.unwrap_or(a.started);
            let fb = b.finished_seen.unwrap_or(b.started);
            return fb.cmp(&fa);
        }
        // Stable-ish fallback: started order.
        a.started.cmp(&b.started)
    });
    v
}

/// Strip height depends only on agent count, expanded flag (currently
/// unused, see 05-03) and terminal rows — never on text length (D-08).
pub fn strip_height(view: &AgentsView, term_rows: u16, _expanded: bool) -> u16 {
    if view.is_empty() {
        return 0;
    }
    if term_rows < 15 {
        return 1;
    }
    1 + (view.len().min(3) as u16)
}

/// Only a small roster gets a second row per running worker. This fits
/// into the old spacing budget without adding rows for queued/finished workers.
///
/// A running worker whose activity label does not fit on its detail row
/// adds up to [`MAX_WRAP_ROWS`] continuation rows, measured at the width
/// of the last draw.
#[cfg(test)]
pub fn detailed_strip_height(view: &AgentsView) -> u16 {
    detailed_strip_height_at(view, view.wrap_width.get())
}

/// `detailed_strip_height` measured at an explicit column width. The
/// agent panel draws the strip in the narrower left column of its split,
/// so the dock height must be derived from that width rather than from
/// the previous full-width draw.
///
/// On a detailed-size terminal this includes the watchdog row
/// ([`AgentsView::watch_rows`]); `draw_agents_strip` draws it only when
/// the area has a row left over after everything this counts above it.
pub fn detailed_strip_height_at(view: &AgentsView, width: u16) -> u16 {
    agent_rows_height_at(view, width, Instant::now()) + view.watch_rows()
}

/// [`detailed_strip_height_at`] without the watchdog row.
fn agent_rows_height_at(view: &AgentsView, width: u16, now: Instant) -> u16 {
    let base = detailed_base_height(view);
    if view.len() > 3 {
        return base;
    }
    let cap = view.wrap_term_rows.get() / WRAP_ROWS_TERM_DIVISOR;
    base + detail_wrap_rows(view, width as usize, now).min(cap)
}

/// Wrapped activity rows never take more than 1/N of the terminal, so a
/// long command cannot push the conversation off a short screen.
const WRAP_ROWS_TERM_DIVISOR: u16 = 6;

/// Detailed height without any wrapped activity rows.
fn detailed_base_height(view: &AgentsView) -> u16 {
    let compact = strip_height(view, DETAIL_TERM_ROWS, false);
    if view.len() > 3 {
        return compact;
    }
    compact
        + view
            .agents
            .iter()
            .filter(|a| a.state == AgentState::Running)
            .count() as u16
}

/// Continuation rows the running workers' activity labels need at `width`.
fn detail_wrap_rows(view: &AgentsView, width: usize, now: Instant) -> u16 {
    if width == 0 || view.len() > 3 {
        return 0;
    }
    let rows = collapsed_rows(view);
    let agents: Vec<&AgentInfo> = rows
        .iter()
        .filter_map(|r| match r {
            StripRow::Agent(info) => Some(*info),
            StripRow::More { .. } => None,
        })
        .collect();
    let name_w = name_column_width(agents.iter().copied());
    agents
        .iter()
        .enumerate()
        .filter(|(_, info)| info.state == AgentState::Running)
        .map(|(i, info)| {
            let (_, col) = worker_row(info, name_w, width, now, i, true);
            (running_detail_rows(info, width, col, now, MAX_WRAP_ROWS).len() - 1) as u16
        })
        .sum()
}

/// Most continuation rows one running worker's activity may wrap onto.
const MAX_WRAP_ROWS: usize = 2;
/// Narrowest activity column worth wrapping into; below it the label is
/// clipped on the detail row as before.
const MIN_WRAP_W: usize = 8;

/// Split `text` after at most `width` display columns, never inside a
/// character, preferring the last space when it is not too early.
fn split_at_width(text: &str, width: usize) -> (String, String) {
    let head = truncate_to_width(text, width);
    if head.len() == text.len() {
        return (head, String::new());
    }
    let rest = &text[head.len()..];
    if !rest.starts_with(' ') {
        if let Some(i) = head.rfind(' ') {
            if display_width(&head[..i]) >= width / 2 {
                return (
                    head[..i].trim_end().to_owned(),
                    text[i..].trim_start().to_owned(),
                );
            }
        }
    }
    (head.trim_end().to_owned(), rest.trim_start().to_owned())
}

pub const DETAIL_TERM_ROWS: u16 = 24;

/// Rendering options independent of the cached data itself.
#[derive(Debug, Clone)]
pub struct StripOpts {
    pub expanded: bool,
    pub term_rows: u16,
    pub toggle_key_label: String,
    pub now: Instant,
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod provider_state_tests;

#[cfg(test)]
mod live_strip_tests;
