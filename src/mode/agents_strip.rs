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
    let fm = |key: &str| report.and_then(|r| front_matter_get(r, key)).map(|v| sanitize(&v));
    // How to pick it up again, when the report names the agent.
    let resume = fm("id").map(|id| format!(" · /agents continue {id}")).unwrap_or_default();
    match state {
        AgentState::Completed => "done".to_string(),
        AgentState::LimitReached => match fm("limit").as_deref() {
            // The report's `turns` counts differently from `max_turns`,
            // so no number here: it read as the limit itself.
            Some("max_turns") => format!("stopped: hit the turn limit{resume} · or raise [agent] max_turns"),
            Some("token_budget") => format!(
                "stopped: token budget ({} tokens){resume} · or raise [agent] token_budget",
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

/// Glyph table (D-03). `Interrupted`/`waiting-for-permission` has no
/// dedicated glyph since the current revision never prompts.
pub fn glyph_for(state: AgentState) -> &'static str {
    match state {
        AgentState::Running => "●",
        AgentState::Queued => "◐",
        AgentState::Completed => "✓",
        AgentState::Failed => "✗",
        AgentState::Stopped => "■",
        AgentState::LimitReached => "⏱",
        AgentState::Interrupted => "?",
    }
}

/// Strip control characters from model-influenced text before it ever
/// reaches layout (T-05-01): escape sequences in brief/report/transcript
/// text must not reach the terminal.
pub(crate) fn sanitize(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// Width-aware truncation (CJK-safe) using display columns, not chars.
pub(crate) fn truncate_to_width(s: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > width {
            break;
        }
        used += w;
        out.push(ch);
    }
    out
}

pub(crate) fn display_width(s: &str) -> usize {
    use unicode_width::UnicodeWidthChar;
    s.chars().map(|c| UnicodeWidthChar::width(c).unwrap_or(0)).sum()
}

/// Format an elapsed [`std::time::Duration`] as "Ns" / "MmSSs" / "HhMMm".
pub(crate) fn format_elapsed(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        let m = secs / 60;
        let s = secs % 60;
        format!("{m}m{s:02}s")
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        format!("{h}h{m:02}m")
    }
}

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
    pub turns: Option<String>,
    pub tokens: Option<String>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub report_path: PathBuf,
    pub report_exists: bool,
    pub dir: PathBuf,
    steps: Vec<String>,
    steps_done: usize,
    /// Step count the agent declared itself (`[plan N]`) when the brief
    /// has no step list.
    planned: usize,
    /// Fraction shown when `steps_done` last changed, and when: the bar
    /// eases from there to the new value instead of jumping.
    ease_from: f64,
    ease_at: Option<Instant>,
    pid: Option<u32>,
    last_activity_read: Option<Instant>,
    last_state_for_reread: AgentState,
}

impl AgentInfo {
    fn new(entry: &AgentEntry, now: Instant) -> Self {
        let mut info = AgentInfo {
            id: entry.id.clone(),
            state: entry.state,
            started: entry.started,
            finished_seen: if entry.state.is_terminal() { Some(now) } else { None },
            role: None,
            model: entry.route.short_model().map(sanitize),
            description: String::new(),
            codename: None,
            outcome: None,
            activity: Vec::new(),
            turns: None,
            tokens: None,
            worktree: None,
            branch: None,
            report_path: entry.dir.join("report.md"),
            report_exists: false,
            dir: entry.dir.clone(),
            steps: Vec::new(),
            steps_done: 0,
            planned: 0,
            ease_from: 0.0,
            ease_at: None,
            pid: entry.pid,
            last_activity_read: None,
            last_state_for_reread: entry.state,
        };
        info.reread_brief_and_report();
        info
    }

    fn reread_brief_and_report(&mut self) {
        let brief = std::fs::read_to_string(self.dir.join("brief.md")).unwrap_or_default();
        if self.model.is_none() {
            self.model = front_matter_get(&brief, "model").filter(|s| s != "(inherit)")
                .map(|s| sanitize(s.rsplit('/').next().unwrap_or(&s)));
        }
        self.steps = crate::agent::steps::task_steps(&brief);
        self.role = front_matter_get(&brief, "role").map(|s| sanitize(&s));
        let label = front_matter_get(&brief, "label")
            .filter(|s| !s.trim().is_empty() && s != "(none)");
        let description = label.unwrap_or_else(|| {
            // Fall back to the first non-empty line of the brief body, then role.
            body_first_line(&brief)
                .unwrap_or_else(|| self.role.clone().unwrap_or_default())
        });
        self.description = sanitize(&description);
        self.codename = front_matter_get(&brief, "name")
            .map(|s| sanitize(&s))
            .filter(|s| !s.trim().is_empty() && s != "(none)");

        self.report_path = self.dir.join("report.md");
        let report = std::fs::read_to_string(&self.report_path).ok();
        self.report_exists = report.is_some();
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

    /// Steps to measure progress against: the brief's list, else the
    /// agent's own declared plan; 0 when neither is known.
    pub fn total_steps(&self) -> usize {
        if self.steps.is_empty() { self.planned } else { self.steps.len() }
    }

    /// The bar's fill at `now`: the reported fraction, eased (cubic out,
    /// [`EASE_MS`]) from where it stood when the last step was reported.
    /// `None` while there is no step count to measure against.
    pub fn shown_fraction(&self, now: Instant) -> Option<f64> {
        let total = self.total_steps();
        if total == 0 {
            return None;
        }
        let target = self.steps_done.min(total) as f64 / total as f64;
        let Some(at) = self.ease_at else {
            return Some(target);
        };
        let t = (now.saturating_duration_since(at).as_millis() as f64 / EASE_MS).min(1.0);
        let e = 1.0 - (1.0 - t).powi(3);
        Some(self.ease_from + (target - self.ease_from) * e)
    }

    fn reread_activity(&mut self, now: Instant) {
        self.activity = tail_activity(&self.dir.join("transcript.jsonl"));
        if let Some(pid) = self.pid {
            let path = crate::agent::steps::progress_path(&self.dir, pid);
            let mut state = String::new();
            if std::fs::File::open(path).and_then(|f| f.take(32).read_to_string(&mut state)).is_ok() {
                if let Some((done, total)) = crate::agent::steps::parse_state(&state) {
                    if self.steps.is_empty() {
                        self.planned = total;
                    }
                    if total == self.total_steps() && done > self.steps_done {
                        self.ease_from = self.shown_fraction(now).unwrap_or(0.0);
                        self.ease_at = Some(now);
                        self.steps_done = done;
                    }
                }
            }
        }
        self.last_activity_read = Some(now);
    }
}

/// Body text after the front-matter block: the first non-blank line.
fn body_first_line(brief: &str) -> Option<String> {
    let mut lines = brief.lines();
    let first = lines.next()?;
    if first.trim_end() != "---" {
        // No front matter block; treat whole content as body.
        return brief.lines().map(str::trim).find(|l| !l.is_empty()).map(String::from);
    }
    for line in lines.by_ref() {
        if line.trim_end() == "---" {
            break;
        }
    }
    for line in lines {
        let t = line.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    None
}

/// The complete lines in the last [`TRANSCRIPT_TAIL_BYTES`] of `path`
/// (T-05-02: never reads more than the capped tail), plus whether the file
/// was longer than that window. A missing or unreadable file yields no
/// lines. The first line is dropped when the window starts mid-file (it is
/// a fragment) and a final line without its newline is dropped (it may be
/// half-written); invalid UTF-8 (a window that split a multi-byte char, a
/// garbled file) is replaced rather than discarding everything.
pub(crate) fn read_tail_lines(path: &std::path::Path) -> (Vec<String>, bool) {
    let Ok(mut file) = std::fs::File::open(path) else {
        return (Vec::new(), false);
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return (Vec::new(), false);
    };
    let start = len.saturating_sub(TRANSCRIPT_TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return (Vec::new(), false);
    }
    let mut bytes = Vec::new();
    if file.take(TRANSCRIPT_TAIL_BYTES).read_to_end(&mut bytes).is_err() && bytes.is_empty() {
        return (Vec::new(), false);
    }
    let buf = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = buf.split('\n').collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    if !buf.ends_with('\n') {
        lines.pop();
    }
    let lines = lines
        .into_iter()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    (lines, start > 0)
}

/// Read at most the last [`TRANSCRIPT_TAIL_BYTES`] of `path` and return the
/// last [`ACTIVITY_LINES`] formatted `tool_call` entries. Malformed or
/// partial trailing lines are ignored; a missing file yields no activity.
fn tail_activity(path: &std::path::Path) -> Vec<String> {
    let (lines, _) = read_tail_lines(path);
    let mut out: Vec<String> = Vec::new();
    for line in &lines {
        let v: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if v.get("type").and_then(|t| t.as_str()) != Some("tool_call") {
            continue;
        }
        let tool_name = v.get("tool_name").and_then(|t| t.as_str()).unwrap_or("?");
        let tool_name = truncate_to_width(&sanitize(tool_name), 40);
        let args = v.get("arguments");
        let short_arg = args.and_then(|a| {
            for key in ["path", "command", "pattern", "query"] {
                if let Some(s) = a.get(key).and_then(|x| x.as_str()) {
                    return Some(s.to_string());
                }
            }
            None
        });
        let formatted = match short_arg {
            Some(arg) => {
                let arg = truncate_to_width(&sanitize(&arg), 40);
                format!("{tool_name} {arg}")
            }
            None => tool_name.clone(),
        };
        out.push(formatted);
    }

    let n = out.len();
    if n > ACTIVITY_LINES {
        out.split_off(n - ACTIVITY_LINES)
    } else {
        out
    }
}

/// Cache of all agents observed this run, in last-seen-snapshot order.
#[derive(Debug, Default, Clone)]
pub struct AgentsView {
    agents: Vec<AgentInfo>,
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

    /// Agents still queued or running (the rest are lingering after
    /// they ended).
    pub fn live_count(&self) -> usize {
        self.agents.iter().filter(|a| !a.state.is_terminal()).count()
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
                            && a.finished_seen.is_none_or(|t| now.saturating_duration_since(t) < linger)
                    })
            })
            .collect();
        let seen: HashSet<&str> = live.iter().map(|e| e.id.as_str()).collect();
        self.agents.retain(|a| seen.contains(a.id.as_str()));

        for entry in live {
            if let Some(info) = self.agents.iter_mut().find(|a| a.id == entry.id) {
                let state_changed = info.last_state_for_reread != entry.state;
                info.state = entry.state;
                if let Some(model) = entry.route.short_model() { info.model = Some(sanitize(model)); }
                if info.pid != entry.pid {
                    info.pid = entry.pid;
                    info.steps_done = 0;
                    info.planned = 0;
                    info.ease_from = 0.0;
                    info.ease_at = None;
                    info.last_activity_read = None;
                }
                if state_changed {
                    if entry.state.is_terminal() && info.finished_seen.is_none() {
                        info.finished_seen = Some(now);
                    }
                    info.last_state_for_reread = entry.state;
                    info.reread_brief_and_report();
                }
                if entry.state == AgentState::Running {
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
    let running = rest.iter().filter(|a| a.state == AgentState::Running).count();
    let mut rows: Vec<StripRow> = shown.iter().map(|a| StripRow::Agent(a)).collect();
    rows.push(StripRow::More { count: rest.len(), running });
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

/// Rows the strip wants when it has room to breathe: a blank row above
/// the `main` row and above every agent row. The TUI grows its dock by
/// the difference to [`strip_height`] when the terminal is tall enough.
pub fn spaced_strip_height(view: &AgentsView) -> u16 {
    if view.is_empty() {
        return 0;
    }
    2 + 2 * collapsed_rows(view).len() as u16
}

/// Rendering options independent of the cached data itself.
#[derive(Debug, Clone)]
pub struct StripOpts {
    pub expanded: bool,
    pub term_rows: u16,
    pub toggle_key_label: String,
    pub now: Instant,
    /// The shared agent status check, e.g. `⊙ next check 30s`; shown in
    /// the header row.
    pub watch: Option<String>,
}

fn style_for_state(state: AgentState) -> Style {
    match state {
        AgentState::Running => Style::default().fg(Color::Cyan),
        AgentState::Failed => Style::default().fg(Color::Red),
        AgentState::Completed => Style::default().fg(Color::Green),
        _ => Style::default().fg(Color::DarkGray),
    }
}

fn elapsed_secs_for(info: &AgentInfo, now: Instant) -> u64 {
    let end = info.finished_seen.unwrap_or(now);
    end.saturating_duration_since(info.started).as_secs()
}

/// Glyph shown in front of every worker row (Claude Code style); the
/// row's colour carries the state instead.
const WORKER_GLYPH: &str = "○";
/// Glyph for the orchestrator's own `main` row.
const MAIN_GLYPH: &str = "●";
/// Widest the name column may get before names are truncated.
const MAX_NAME_WIDTH: usize = 24;

/// The name shown for an agent: its label/description, else `#id`.
fn display_name(info: &AgentInfo) -> String {
    if info.description.trim().is_empty() {
        format!("#{}", info.id)
    } else {
        info.description.clone()
    }
}

/// What the agent is doing right now: its latest tool call while
/// running, otherwise a word for its state.
fn status_text(info: &AgentInfo) -> String {
    match info.state {
        AgentState::Running => info
            .activity
            .last()
            .cloned()
            .unwrap_or_else(|| "starting…".to_string()),
        AgentState::Queued => "queued".to_string(),
        other => info.outcome.clone().unwrap_or_else(|| other.as_str().to_string()),
    }
}

/// Width of the name column across exactly the agents passed in, so
/// statuses line up under each other.
///
/// Takes the agents rather than the whole view because the collapsed
/// strip draws only `collapsed_rows` — at most two agents plus a
/// `+N more` row. Measuring every agent in the view would pad the
/// column to the width of a name that is not on screen, and the gap
/// would jump whenever a hidden agent started or finished.
fn name_column_width<'a>(agents: impl Iterator<Item = &'a AgentInfo>) -> usize {
    agents
        .map(|a| display_width(&display_name(a)))
        .max()
        .unwrap_or(0)
        .min(MAX_NAME_WIDTH)
}

/// Build the single-line text for one worker row:
/// `○ <name padded to name_w>  <status> … <elapsed>`. The status is
/// dropped below 40 columns, the name is truncated further below that.
/// Never exceeds `width` display columns (CJK-safe).
fn agent_line(info: &AgentInfo, name_w: usize, width: usize, now: Instant) -> String {
    let elapsed = format_elapsed(elapsed_secs_for(info, now));
    let name = truncate_to_width(&display_name(info), name_w);
    let name_pad = " ".repeat(name_w.saturating_sub(display_width(&name)));
    let who = info.codename.as_deref().map(|c| format!("{c} ({}) ", info.id)).unwrap_or_default();
    let model = info.model.as_ref().map(|m| format!(" {}", truncate_to_width(m, 20))).unwrap_or_default();
    let left = if width < 40 {
        format!("{WORKER_GLYPH} {who}{name}{model}")
    } else {
        format!("{WORKER_GLYPH} {who}{name}{name_pad}{model}  {}", status_text(info))
    };
    let total = info.total_steps();
    let meter = if total == 0 || width < 24 {
        String::new()
    } else if width < 45 {
        format!(" {}/{total}", info.steps_done)
    } else {
        // Eighths for a smooth leading edge.
        let units = 64 * info.steps_done / total;
        let mut bar = "█".repeat(units / 8);
        if units % 8 > 0 {
            bar.push_str(["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"][units % 8]);
        }
        let cells = bar.chars().count();
        format!(" {bar}{} {}/{total}", "░".repeat(8 - cells), info.steps_done)
    };
    pad_line(&left, &format!("{meter} {elapsed}"), width)
}

/// The orchestrator's own row: `● agents` plus a dim summary of how many
/// agents it is waiting on and the details key.
/// The header row: what the rows below are, how many are working, the
/// shared status check, and the details key.
fn main_line(view: &AgentsView, opts: &StripOpts) -> (String, String) {
    let live = view.live_count();
    let ended = view.len() - live;
    let watch = opts.watch.as_deref().map(|w| format!(" · {w}")).unwrap_or_default();
    let working = if live > 0 { format!("{live} working") } else { "none working".to_string() };
    let just = if ended > 0 { format!(" · {ended} just ended") } else { String::new() };
    let hint = format!("  {working}{just}{watch} · {} details", opts.toggle_key_label);
    (format!("{MAIN_GLYPH} agents"), hint)
}

fn pad_line(left: &str, right: &str, width: usize) -> String {
    let left = truncate_to_width(left, width.saturating_sub(display_width(right).min(width)));
    let left_w = display_width(&left);
    let right_w = display_width(right);
    if left_w + right_w >= width {
        return truncate_to_width(&format!("{left}{right}"), width);
    }
    let pad = width - left_w - right_w;
    format!("{left}{}{right}", " ".repeat(pad))
}

/// Per-agent expanded detail lines (D-04): the agent line, up to 3
/// activity lines, "turns N · tokens M" when known, "worktree <path>
/// (<branch>)" when present, "report <dir>/report.md".
pub fn expanded_detail_lines(view: &AgentsView, width: usize, now: Instant) -> Vec<String> {
    // This path lists EVERY agent, so measure every agent.
    let name_w = name_column_width(view.agents.iter());
    let mut out = Vec::new();
    for info in ordered_agents(view) {
        out.push(agent_line(info, name_w, width, now));
        for (index, step) in info.steps.iter().enumerate() {
            let mark = if index < info.steps_done { "✓" } else { "○" };
            out.push(truncate_to_width(&format!("  {mark} {}. {}", index + 1, sanitize(step)), width));
        }
        if info.steps.is_empty() && info.planned > 0 {
            out.push(truncate_to_width(
                &format!("  progress {}/{} steps (the agent's own plan)", info.steps_done, info.planned),
                width,
            ));
        }
        for act in &info.activity {
            out.push(truncate_to_width(&format!("  {act}"), width));
        }
        if info.turns.is_some() || info.tokens.is_some() {
            let turns = info.turns.clone().unwrap_or_else(|| "?".to_string());
            let tokens = info.tokens.clone().unwrap_or_else(|| "?".to_string());
            out.push(truncate_to_width(&format!("  turns {turns} · tokens {tokens}"), width));
        }
        if let Some(w) = &info.worktree {
            let branch = info.branch.clone().unwrap_or_default();
            let line = if branch.is_empty() {
                format!("  worktree {w}")
            } else {
                format!("  worktree {w} ({branch})")
            };
            out.push(truncate_to_width(&line, width));
        }
        out.push(truncate_to_width(&format!("  report {}", info.report_path.display()), width));
    }
    out
}

/// Each agent row's name colour, by position, so names are told apart
/// at a glance.
fn name_color(index: usize) -> Color {
    const NAMES: [u8; 6] = [117, 183, 150, 216, 152, 225];
    Color::Indexed(NAMES[index % NAMES.len()])
}

fn spinner_color(phase: usize) -> Color {
    const RAMP: [u8; 8] = [51, 45, 39, 33, 63, 99, 135, 171];
    Color::Indexed(RAMP[phase % RAMP.len()])
}

/// One worker row, with its elapsed time beside the name and id. The
/// task and progress fields are secondary when the terminal is narrow.
fn agent_row<'a>(info: &AgentInfo, name_w: usize, width: usize, now: Instant, index: usize) -> ratatui::text::Line<'a> {
    use ratatui::style::Modifier;
    use ratatui::text::Span;
    let ms = now.saturating_duration_since(info.started).as_millis();
    let dim = Style::default().fg(Color::DarkGray);
    let (glyph, glyph_style) = match info.state {
        AgentState::Running => {
            const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let f = (ms / 80) as usize + index * 3;
            (FRAMES[f % FRAMES.len()], Style::default().fg(spinner_color((ms / 160) as usize + index)).add_modifier(Modifier::BOLD))
        }
        AgentState::Queued => ("◌", Style::default().fg(if (ms / 600) % 2 == 0 { Color::Gray } else { Color::DarkGray })),
        AgentState::Failed => ("✗", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
        AgentState::LimitReached => ("⏱", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
        AgentState::Completed => ("✓", Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)),
        other => (glyph_for(other), style_for_state(other)),
    };
    let elapsed = format_elapsed(elapsed_secs_for(info, now));
    let mut spans = Vec::new();
    let mut room = width;
    let mut push = |span: Span<'a>| {
        let size = display_width(&span.content);
        if size <= room && size > 0 {
            room -= size;
            spans.push(span);
        }
        room
    };
    // Reserve the id and clock before sizing the optional codename.
    // At extreme widths drop the decorative padding and state glyph first.
    let core_w = display_width(&info.id) + 3 + display_width(&elapsed);
    let head_w = display_width(glyph) + 2;
    if width >= core_w + head_w {
        push(Span::raw(" "));
        push(Span::styled(glyph, glyph_style));
        push(Span::raw(" "));
    }
    let who_w = width.saturating_sub(core_w + head_w + 1).min(14);
    let who = info.codename.as_deref().map(|name| truncate_to_width(name, who_w)).unwrap_or_default();
    let who_style = Style::default().fg(name_color(index)).add_modifier(Modifier::BOLD);
    if !who.is_empty() {
        push(Span::styled(who, who_style));
        push(Span::raw(" "));
    }
    if width < core_w {
        // Not even the bare identity and clock fit together.
        push(Span::styled(truncate_to_width(&format!("{} {elapsed}", info.id), width), who_style));
        return ratatui::text::Line::from(spans);
    }
    push(Span::styled(info.id.clone(), if info.codename.is_some() && who_w > 0 { dim } else { who_style }));
    let mut room = push(Span::styled(format!(" · {elapsed}"), Style::default().fg(Color::Gray)));
    if let Some(model) = &info.model {
        if room > 3 {
            room = push(Span::styled(format!("  {}", truncate_to_width(model, room.saturating_sub(2).min(20))), dim));
        }
    }
    if !info.description.trim().is_empty() && room > 2 {
        let label_w = name_w.min(room - 2);
        let label = truncate_to_width(&info.description, label_w);
        let pad = " ".repeat(label_w.saturating_sub(display_width(&label)));
        room = push(Span::styled(format!("  {label}{pad}"), Style::default().fg(Color::White)));
    }
    if info.state.is_terminal() {
        let outcome = info.outcome.as_deref().unwrap_or_else(|| info.state.as_str());
        let colour = match info.state {
            AgentState::Completed => Color::Green,
            AgentState::LimitReached => Color::Yellow,
            AgentState::Failed => Color::Red,
            _ => Color::Gray,
        };
        if room > 2 {
            push(Span::styled(format!("  {}", truncate_to_width(outcome, room - 2)), Style::default().fg(colour)));
        }
        return ratatui::text::Line::from(spans);
    }
    let total = info.total_steps();
    let count = match (info.state, total) {
        (AgentState::Queued, _) => " queued".to_string(),
        (_, 0) => " plan…".to_string(),
        _ => format!(" {}/{total}", info.steps_done.min(total)),
    };
    let count_w = display_width(&count);
    if width >= 70 && room >= BAR_W + 4 + count_w {
        let frac = info.shown_fraction(now);
        let edge = Style::default().fg(Color::Indexed(238));
        push(Span::raw("  "));
        push(Span::styled("▕", edge));
        let cells = match info.state {
            AgentState::Running => crate::mode::compact_bar::bar_cells(BAR_W, frac, false, ms),
            _ => crate::mode::compact_bar::bar_cells(BAR_W, Some(frac.unwrap_or(0.0)), false, 0),
        };
        for (sym, st) in cells {
            push(Span::styled(sym, st));
        }
        room = push(Span::styled("▏", edge));
    }
    if (width >= 45 || info.state == AgentState::Queued) && room >= count_w {
        let st = if total > 0 { Style::default().fg(Color::White).add_modifier(Modifier::BOLD) } else { dim };
        room = push(Span::styled(count, st));
    }
    if width >= 40 && info.state != AgentState::Queued && room >= 8 {
        push(Span::styled(format!("  {}", truncate_to_width(&status_text(info), room - 2)), Style::default().fg(Color::Gray)));
    }
    ratatui::text::Line::from(spans)
}

/// Pure draw function: writes the `● agents` row and one row per agent
/// into `buf` at `area`. Reads only in-memory cached data from `view`;
/// never touches the filesystem (UI-04). Calling twice with the same
/// `view`/`opts` yields an identical buffer. When `area` is as tall as
/// [`spaced_strip_height`], every row gets a blank row above it.
pub fn draw_agents_strip(buf: &mut Buffer, area: Rect, view: &AgentsView, opts: &StripOpts) {
    if view.is_empty() || area.height == 0 || area.width == 0 {
        return;
    }
    let width = area.width as usize;
    let spaced = opts.term_rows >= 15 && area.height >= spaced_strip_height(view);
    let step: u16 = if spaced { 2 } else { 1 };
    let top = area.y + u16::from(spaced);

    let (main, hint) = main_line(view, opts);
    let main = truncate_to_width(&main, width);
    buf.set_string(
        area.x,
        top,
        &main,
        Style::default().fg(Color::White).add_modifier(ratatui::style::Modifier::BOLD),
    );
    let hint_x = display_width(&main);
    let hint = truncate_to_width(&hint, width.saturating_sub(hint_x));
    buf.set_string(area.x + hint_x as u16, top, &hint, Style::default().fg(Color::DarkGray));

    if opts.term_rows < 15 || area.height < 2 {
        return;
    }

    // Measure only the agents that actually get a row — see
    // `name_column_width`.
    let rows = collapsed_rows(view);
    let drawn = || rows.iter().filter_map(|r| match r {
        StripRow::Agent(info) => Some(*info),
        StripRow::More { .. } => None,
    });
    let name_w = name_column_width(drawn());
    for (i, row) in rows.iter().enumerate() {
        let y = top + step * (i as u16 + 1);
        if y >= area.y + area.height {
            break;
        }
        match row {
            StripRow::Agent(info) => {
                buf.set_line(area.x, y, &agent_row(info, name_w, width, opts.now, i), area.width);
            }
            StripRow::More { count, running } => {
                let text = truncate_to_width(&format!(" {WORKER_GLYPH} +{count} more ({running} running)"), width);
                buf.set_string(area.x, y, &text, Style::default().fg(Color::DarkGray));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::time::Duration;

    fn entry(id: &str, state: AgentState, started: Instant, dir: PathBuf) -> AgentEntry {
        AgentEntry { route: Default::default(),
            id: id.to_string(), pid: None, state, started, finished: None, dir }
    }

    fn tmp_dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// A running agent's progress shows on its row: from the brief's
    /// step list, or from the plan the agent declared itself.
    #[test]
    fn running_agent_row_shows_reported_progress() {
        let now = Instant::now();
        let d = tmp_dir();
        std::fs::write(d.path().join("brief.md"), "---\nid: a1\nlabel: list_calls\n---\n\n# Brief\n\n## Task\n\nfix it in prose\n\n## Role\n\n(default)\n").unwrap();
        let mut e = entry("a1", AgentState::Running, now, d.path().to_path_buf());
        e.pid = Some(4242);
        let mut view = AgentsView::new();
        view.refresh(&[e.clone()], now);
        let line = agent_line(&view.agents()[0], 10, 100, now);
        assert!(!line.contains('░'), "no plan yet, no bar: {line}");
        std::fs::write(crate::agent::steps::progress_path(d.path(), 4242), "1/4").unwrap();
        view.refresh(&[e.clone()], now + std::time::Duration::from_secs(2));
        let line = agent_line(&view.agents()[0], 10, 100, now);
        assert!(line.contains("██░░░░░░ 1/4"), "{line}");
        let detail = expanded_detail_lines(&view, 100, now).join("\n");
        assert!(detail.contains("progress 1/4 steps"), "{detail}");
    }

    fn strip_text(buf: &Buffer) -> Vec<String> {
        let a = buf.area;
        (a.y..a.y + a.height).map(|y| (a.x..a.x + a.width).map(|x| buf[(x, y)].symbol()).collect()).collect()
    }

    /// With room, every row gets a blank row above it; the running row
    /// animates (spinner, bar) and the bar glides to a new step.
    #[test]
    fn spaced_strip_breathes_and_animates() {
        let t0 = Instant::now();
        let d = tmp_dir();
        std::fs::write(d.path().join("brief.md"), "---\nid: a1\nlabel: list_calls\nname: Curie\n---\n\n# Brief\n\n## Task\n\n1. read\n2. fix\n3. test\n4. report\n\n## Role\n\n(default)\n").unwrap();
        let mut e = entry("a1", AgentState::Running, t0, d.path().to_path_buf());
        e.pid = Some(777);
        std::fs::write(crate::agent::steps::progress_path(d.path(), 777), "1/4").unwrap();
        let mut view = AgentsView::new();
        view.refresh(&[e.clone()], t0);
        assert_eq!(spaced_strip_height(&view), 4);
        let draw = |now: Instant| {
            let area = Rect::new(0, 0, 100, 4);
            let mut buf = Buffer::empty(area);
            let opts = StripOpts { expanded: false, term_rows: 40, toggle_key_label: "Ctrl+G".into(), now, watch: None };
            draw_agents_strip(&mut buf, area, &view, &opts);
            strip_text(&buf)
        };
        let rows = draw(t0);
        assert!(rows[0].trim().is_empty() && rows[2].trim().is_empty(), "{rows:#?}");
        assert!(rows[1].starts_with("● agents"), "{rows:#?}");
        assert!(rows[3].contains("Curie a1 · 0s  list_calls") && rows[3].contains("▕") && rows[3].contains("1/4"), "the name, the id, then the task: {rows:#?}");
        assert_ne!(draw(t0 + std::time::Duration::from_millis(400))[3], rows[3], "the row animates");

        // The next step glides in rather than jumping.
        std::fs::write(crate::agent::steps::progress_path(d.path(), 777), "3/4").unwrap();
        let t1 = t0 + std::time::Duration::from_secs(2);
        view.refresh(&[e.clone()], t1);
        let info = &view.agents()[0];
        assert_eq!(info.shown_fraction(t1), Some(0.25));
        let mid = info.shown_fraction(t1 + std::time::Duration::from_millis(200)).unwrap();
        assert!(0.25 < mid && mid < 0.75, "{mid}");
        assert_eq!(info.shown_fraction(t1 + std::time::Duration::from_secs(1)), Some(0.75));
        // A short area keeps the compact layout.
        let area = Rect::new(0, 0, 100, 2);
        let mut buf = Buffer::empty(area);
        let opts = StripOpts { expanded: false, term_rows: 40, toggle_key_label: "Ctrl+G".into(), now: t1, watch: None };
        draw_agents_strip(&mut buf, area, &view, &opts);
        let rows = strip_text(&buf);
        assert!(rows[0].starts_with("● agents") && rows[1].contains("list_calls"), "{rows:#?}");
    }

    /// The bug seen in use: an agent hit its turn limit and simply
    /// vanished from the strip. It now says how it ended, and how to
    /// change the limit.
    #[test]
    fn outcomes_say_why_an_agent_ended() {
        let report = |extra: &str| format!("---\nid: a1\nstate: limit_reached\nturns: 50\ntokens: 300412\n{extra}---\n\n# Report\n\n## Summary\n\nwhy line\n");
        assert_eq!(
            outcome_from_report(AgentState::LimitReached, Some(&report("limit: max_turns\n"))),
            "stopped: hit the turn limit · /agents continue a1 · or raise [agent] max_turns"
        );
        assert_eq!(
            outcome_from_report(AgentState::LimitReached, Some(&report("limit: token_budget\n"))),
            "stopped: token budget (300412 tokens) · /agents continue a1 · or raise [agent] token_budget"
        );
        assert!(outcome_from_report(AgentState::LimitReached, Some(&report(""))).contains("[agent]"), "older reports without limit:");
        let failed = "---\nid: a1\nstate: failed\n---\n\n# Report\n\n## Summary\n\ntimed out after 1800s\n";
        assert_eq!(
            outcome_from_report(AgentState::Failed, Some(failed)),
            "failed: timed out after 1800s · /agents continue a1 · or raise [agent] timeout_secs"
        );
        assert_eq!(outcome_from_report(AgentState::Completed, None), "done");
    }

    /// While it lingers the row shows the outcome in place of the bar, and
    /// the header counts only agents still working.
    #[test]
    fn an_ended_agent_lingers_with_its_outcome() {
        let t0 = Instant::now();
        let d = tmp_dir();
        std::fs::write(d.path().join("brief.md"), "---\nid: a1\nlabel: full scan\nname: Fourier\n---\nbody\n").unwrap();
        let mut view = AgentsView::new();
        view.refresh(&[entry("a1", AgentState::Running, t0, d.path().to_path_buf())], t0);
        std::fs::write(
            d.path().join("report.md"),
            "---\nid: a1\nstate: limit_reached\nturns: 50\nlimit: max_turns\n---\n\n# Report\n",
        )
        .unwrap();
        let t1 = t0 + Duration::from_secs(5);
        view.refresh(&[entry("a1", AgentState::LimitReached, t0, d.path().to_path_buf())], t1);
        let area = Rect::new(0, 0, 120, 4);
        let mut buf = Buffer::empty(area);
        let opts = StripOpts { expanded: false, term_rows: 40, toggle_key_label: "Ctrl+G".into(), now: t1, watch: None };
        draw_agents_strip(&mut buf, area, &view, &opts);
        let rows = strip_text(&buf);
        assert!(rows[1].contains("none working · 1 just ended"), "{rows:#?}");
        assert!(rows[3].contains("⏱ Fourier a1") && rows[3].contains("stopped: hit the turn limit · /agents continue a1"), "{rows:#?}");
        assert!(!rows[3].contains('▕'), "no progress bar once ended: {rows:#?}");
    }

    #[test]
    fn glyph_table_covers_all_states() {
        assert_eq!(glyph_for(AgentState::Running), "●");
        assert_eq!(glyph_for(AgentState::Queued), "◐");
        assert_eq!(glyph_for(AgentState::Completed), "✓");
        assert_eq!(glyph_for(AgentState::Failed), "✗");
        assert_eq!(glyph_for(AgentState::Stopped), "■");
        assert_eq!(glyph_for(AgentState::LimitReached), "⏱");
        assert_eq!(glyph_for(AgentState::Interrupted), "?");
    }

    #[test]
    fn empty_snapshot_is_empty_and_zero_height() {
        let mut view = AgentsView::new();
        view.refresh(&[], Instant::now());
        assert!(view.is_empty());
        assert_eq!(strip_height(&view, 40, false), 0);
        assert_eq!(strip_height(&view, 40, true), 0);
    }

    #[test]
    fn ordering_running_then_queued_finished_agents_dropped() {
        // Finished agents (terminal states) must not appear in the view at
        // all: only `Running`/`Queued` are live. "fail3" (Failed) and
        // "done1" (Completed) are both terminal and are dropped on refresh.
        let now = Instant::now();
        let d1 = tmp_dir();
        let d2 = tmp_dir();
        let d3 = tmp_dir();
        let d4 = tmp_dir();
        let snapshot = vec![
            entry("done1", AgentState::Completed, now, d1.path().to_path_buf()),
            entry("run2", AgentState::Running, now, d2.path().to_path_buf()),
            entry("fail3", AgentState::Failed, now, d3.path().to_path_buf()),
            entry("queued4", AgentState::Queued, now, d4.path().to_path_buf()),
        ];
        let mut view = AgentsView::new();
        view.refresh(&snapshot, now);
        let ids: Vec<&str> = ordered_agents(&view).iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, vec!["run2", "queued4"]);
    }

    #[test]
    fn finished_agent_is_removed_from_view_and_strip_becomes_empty() {
        // An agent present while Running must be removed from the view
        // after a refresh in which its state is terminal (Completed or
        // Failed); if it was the only agent, the strip becomes empty
        // (height 0 / hidden).
        let t0 = Instant::now();
        let d1 = tmp_dir();
        let mut view = AgentsView::new();

        let snap1 = vec![entry("a", AgentState::Running, t0, d1.path().to_path_buf())];
        view.refresh(&snap1, t0);
        assert_eq!(view.len(), 1);
        assert_eq!(strip_height(&view, 40, false), 2);

        let t1 = t0 + Duration::from_millis(10);
        let snap2 = vec![entry("a", AgentState::Completed, t0, d1.path().to_path_buf())];
        view.refresh(&snap2, t1);
        // It stays a while, showing how it ended, then leaves.
        assert_eq!(view.len(), 1, "a just-ended agent lingers");
        assert_eq!(view.live_count(), 0);
        let gone = t1 + Duration::from_secs(LINGER_SECS + 1);
        view.refresh(&snap2, gone);
        assert!(view.is_empty(), "completed agent leaves after the linger");
        assert_eq!(strip_height(&view, 40, false), 0);

        // Same for Failed.
        let d2 = tmp_dir();
        let mut view2 = AgentsView::new();
        let snap3 = vec![entry("b", AgentState::Running, t0, d2.path().to_path_buf())];
        view2.refresh(&snap3, t0);
        let snap4 = vec![entry("b", AgentState::Failed, t0, d2.path().to_path_buf())];
        view2.refresh(&snap4, t1);
        view2.refresh(&snap4, gone);
        assert!(view2.is_empty(), "failed agent leaves after the linger");
        assert_eq!(strip_height(&view2, 40, false), 0);
    }

    #[test]
    fn height_scales_with_count_and_caps_at_three_rows() {
        let now = Instant::now();
        let mut view = AgentsView::new();
        let d1 = tmp_dir();
        view.refresh(&[entry("a", AgentState::Running, now, d1.path().to_path_buf())], now);
        assert_eq!(strip_height(&view, 40, false), 2);

        let dirs: Vec<_> = (0..3).map(|_| tmp_dir()).collect();
        let snap: Vec<_> = dirs
            .iter()
            .enumerate()
            .map(|(i, d)| entry(&format!("a{i}"), AgentState::Running, now, d.path().to_path_buf()))
            .collect();
        let mut view3 = AgentsView::new();
        view3.refresh(&snap, now);
        assert_eq!(strip_height(&view3, 40, false), 4);

        // 5 live agents (Failed is terminal and is excluded entirely) ->
        // capped to 3 rows + header = 4; the 2 shown are the first two
        // running agents, leaving 2 running (plus queued) collapsed into
        // "+3 more (2 running)".
        let dirs5: Vec<_> = (0..5).map(|_| tmp_dir()).collect();
        let states = [
            AgentState::Failed,
            AgentState::Running,
            AgentState::Running,
            AgentState::Running,
            AgentState::Queued,
        ];
        let snap5: Vec<_> = dirs5
            .iter()
            .zip(states.iter())
            .enumerate()
            .map(|(i, (d, s))| entry(&format!("b{i}"), *s, now, d.path().to_path_buf()))
            .collect();
        let mut view5 = AgentsView::new();
        view5.refresh(&snap5, now);
        // Only the 3 Running + 1 Queued are live (Failed is dropped).
        assert_eq!(view5.len(), 4);
        assert_eq!(strip_height(&view5, 40, false), 4);
        let rows = collapsed_rows(&view5);
        assert_eq!(rows.len(), 3);
        match rows.last().unwrap() {
            StripRow::More { count, running } => {
                assert_eq!(*count, 2);
                assert_eq!(*running, 1);
            }
            StripRow::Agent(_) => panic!("expected More row"),
        }
    }

    #[test]
    fn main_row_heads_the_strip_with_agent_count() {
        let now = Instant::now();
        let d1 = tmp_dir();
        let mut view = AgentsView::new();
        view.refresh(&[entry("a", AgentState::Running, now, d1.path().to_path_buf())], now);
        let opts = StripOpts {
            expanded: false,
            term_rows: 40,
            toggle_key_label: "Ctrl+G".to_string(),
            now,
            watch: None,
        };
        let area = Rect::new(0, 0, 60, 2);
        let mut buf = Buffer::empty(area);
        draw_agents_strip(&mut buf, area, &view, &opts);
        let row = |y: u16| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>();
        assert!(row(0).starts_with("● agents"), "{:?}", row(0));
        assert!(row(0).contains("1 working · Ctrl+G details"), "{:?}", row(0));
        assert!(row(1).contains(" a "), "the id leads the row: {:?}", row(1));
        assert!(!row(1).contains("#a"), "no duplicate id for an unlabeled agent: {:?}", row(1));
    }

    /// The collapsed strip draws at most 2 agents plus a `+N more`
    /// row, so the name column must be measured over those rows only.
    /// Measuring the whole view padded the column to the width of a
    /// name nobody can see, and the gap jumped whenever a HIDDEN agent
    /// started or finished.
    #[test]
    fn name_column_ignores_agents_that_are_not_drawn() {
        let now = Instant::now();
        let dirs: Vec<_> = (0..5).map(|_| tmp_dir()).collect();
        let labels = ["x", "y", "a-really-long-hidden-name", "z", "w"];
        let mut entries = Vec::new();
        for (i, d) in dirs.iter().enumerate() {
            std::fs::write(
                d.path().join("brief.md"),
                format!(
                    "---\nid: a{i}\nstate: running\nstarted: x\nparent: none\nlabel: {}\n---\nbody\n",
                    labels[i]
                ),
            )
            .unwrap();
            entries.push(entry(
                &format!("a{i}"),
                AgentState::Running,
                now,
                d.path().to_path_buf(),
            ));
        }
        let mut view = AgentsView::new();
        view.refresh(&entries, now);

        let area = Rect::new(0, 0, 70, 4);
        let mut buf = Buffer::empty(area);
        draw_agents_strip(
            &mut buf,
            area,
            &view,
            &StripOpts {
                expanded: false,
                term_rows: 40,
                toggle_key_label: "Ctrl+G".to_string(),
                now,
                watch: None,
            },
        );
        let row = |y: u16| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>();

        // The long name is NOT on screen...
        let all = (0..area.height).map(row).collect::<Vec<_>>().join("\n");
        assert!(!all.contains("a-really-long-hidden-name"), "{all}");
        // ...so it must not push the status column rightwards either.
        // ` ⠋ a0 · 0s  x` (an unnamed agent shows its id), then the 2-space
        // gap: the bar right after.
        assert!(
            row(1).starts_with(" ⠋ a0 · 0s  x  ▕"),
            "status column padded by an unseen name: {:?}",
            row(1)
        );
        assert!(row(3).contains("+3 more"), "{:?}", row(3));
    }

    #[test]
    fn strip_keeps_elapsed_next_to_identity_at_all_practical_widths() {
        let now = Instant::now();
        let started = now - Duration::from_secs(117);
        let d = tmp_dir();
        let mut info = AgentInfo::new(&entry("a1", AgentState::Running, started, d.path().to_path_buf()), now);
        info.codename = Some("Ritchie".into());
        info.description = "优化启动与终端底栏".into();
        info.activity = vec!["cargo test".into()];
        for state in [AgentState::Running, AgentState::Queued, AgentState::Completed] {
            info.state = state;
            info.finished_seen = state.is_terminal().then_some(now - Duration::from_secs(1));
            let expected = if state.is_terminal() { "1m56s" } else { "1m57s" };
            for w in [240u16, 25, 16] {
                let area = Rect::new(0, 0, w, 2);
                let mut buf = Buffer::empty(area);
                let view = AgentsView { agents: vec![info.clone()] };
                draw_agents_strip(&mut buf, area, &view, &StripOpts {
                    expanded: false, term_rows: 40, toggle_key_label: "Ctrl+G".into(), now, watch: None,
                });
                let rows = strip_text(&buf);
                assert!(rows[1].contains(&format!("a1 · {expected}")), "{}", rows[1]);
                let clock_x = rows[1].find(expected).unwrap();
                let clock_x = display_width(&rows[1][..clock_x]);
                assert_eq!(buf[(clock_x as u16, 1)].fg, Color::Gray);
                if w == 240 {
                    assert!(rows[1].contains(&format!("Ritchie a1 · {expected}  优")), "{}", rows[1]);
                    for ch in info.description.chars() {
                        assert!(rows[1].contains(ch), "{}", rows[1]);
                    }
                } else {
                    assert!(!rows[1].contains('▕'), "{}", rows[1]);
                }
            }
        }
    }

    #[test]
    fn worker_row_shows_name_then_live_status() {
        let now = Instant::now();
        let d1 = tmp_dir();
        std::fs::write(
            d1.path().join("brief.md"),
            "---\nid: a\nstate: running\nstarted: x\nparent: none\nlabel: msg-framework-dev\n---\nbody\n",
        )
        .unwrap();
        write_transcript_lines(d1.path(), &[("read", "src/msg_gateway.rs")]);
        let mut view = AgentsView::new();
        view.refresh(&[entry("a", AgentState::Running, now, d1.path().to_path_buf())], now);
        let line = agent_line(&view.agents()[0], name_column_width(view.agents().iter()), 80, now);
        assert!(line.starts_with("○ msg-framework-dev  read src/msg_gateway.rs"), "{line:?}");
        assert!(display_width(&line) <= 80);
    }

    #[test]
    fn line_layout_width_80_contains_all_fields() {
        let now = Instant::now();
        let d1 = tmp_dir();
        std::fs::write(
            d1.path().join("brief.md"),
            "---\nid: a\nstate: running\nstarted: x\nparent: none\nlabel: do the thing\n---\nbody\n",
        )
        .unwrap();
        let mut view = AgentsView::new();
        view.refresh(&[entry("a", AgentState::Running, now, d1.path().to_path_buf())], now);
        let line = agent_line(&view.agents()[0], MAX_NAME_WIDTH, 80, now);
        assert!(line.contains("○"));
        assert!(line.contains("do the thing"));
        assert!(display_width(&line) <= 80);
    }

    #[test]
    fn narrow_width_drops_activity_then_description() {
        let now = Instant::now();
        let d1 = tmp_dir();
        std::fs::write(
            d1.path().join("brief.md"),
            "---\nid: a\nstate: running\nstarted: x\nparent: none\nlabel: 读取 src/config and more text here\n---\nbody\n",
        )
        .unwrap();
        let mut view = AgentsView::new();
        view.refresh(&[entry("a", AgentState::Running, now, d1.path().to_path_buf())], now);
        let info = &view.agents()[0];

        let at_50 = agent_line(info, MAX_NAME_WIDTH, 50, now);
        assert!(display_width(&at_50) <= 50);

        let at_30 = agent_line(info, MAX_NAME_WIDTH, 30, now);
        assert!(display_width(&at_30) <= 30);
        assert!(at_30.starts_with("○ 读取"), "{at_30:?}");
    }

    #[test]
    fn cjk_description_never_exceeds_width() {
        let now = Instant::now();
        let d1 = tmp_dir();
        std::fs::write(
            d1.path().join("brief.md"),
            "---\nid: a\nstate: running\nstarted: x\nparent: none\nlabel: 读取 src/config 这是一段很长的中文描述用来测试宽度截断\n---\nbody\n",
        )
        .unwrap();
        let mut view = AgentsView::new();
        view.refresh(&[entry("a", AgentState::Running, now, d1.path().to_path_buf())], now);
        for w in [80usize, 50, 30, 20] {
            let line = agent_line(&view.agents()[0], MAX_NAME_WIDTH, w, now);
            assert!(display_width(&line) <= w, "width {w}: {line:?} ({})", display_width(&line));
        }
    }

    #[test]
    fn short_terminal_forces_header_only_height() {
        let now = Instant::now();
        let mut view = AgentsView::new();
        let d1 = tmp_dir();
        view.refresh(&[entry("a", AgentState::Running, now, d1.path().to_path_buf())], now);
        assert_eq!(strip_height(&view, 14, false), 1);
        assert_eq!(strip_height(&view, 14, true), 1);
    }

    fn write_transcript_lines(dir: &std::path::Path, calls: &[(&str, &str)]) {
        let mut f = std::fs::File::create(dir.join("transcript.jsonl")).unwrap();
        for (name, arg) in calls {
            let line = serde_json::json!({
                "type": "tool_call",
                "tool_name": name,
                "arguments": {"path": arg},
            });
            writeln!(f, "{line}").unwrap();
        }
    }

    #[test]
    fn activity_keeps_last_three_formatted_entries() {
        let now = Instant::now();
        let d1 = tmp_dir();
        write_transcript_lines(
            d1.path(),
            &[("read", "a.rs"), ("read", "b.rs"), ("grep", "c.rs"), ("read", "d.rs"), ("write", "e.rs")],
        );
        let mut view = AgentsView::new();
        view.refresh(&[entry("a", AgentState::Running, now, d1.path().to_path_buf())], now);
        let info = &view.agents()[0];
        assert_eq!(info.activity.len(), 3);
        assert_eq!(info.activity[0], "grep c.rs");
        assert_eq!(info.activity[1], "read d.rs");
        assert_eq!(info.activity[2], "write e.rs");
    }

    #[test]
    fn activity_sanitizes_and_bounds_tool_name_from_untrusted_transcript() {
        // CR-01 regression: `tool_name` is attacker/model-influenced text
        // read straight from transcript.jsonl and must be stripped of
        // control characters (T-05-01) and bounded in width just like `arg`.
        let now = Instant::now();
        let d1 = tmp_dir();
        let malicious_name = format!("evil\x1b[31m{}", "x".repeat(100));
        write_transcript_lines(d1.path(), &[(&malicious_name, "a.rs")]);
        let mut view = AgentsView::new();
        view.refresh(&[entry("a", AgentState::Running, now, d1.path().to_path_buf())], now);
        let info = &view.agents()[0];
        assert_eq!(info.activity.len(), 1);
        let line = &info.activity[0];
        assert!(!line.contains('\x1b'), "escape byte leaked into activity: {line:?}");
        assert!(!line.chars().any(|c| c.is_control()), "control char leaked: {line:?}");
        assert!(display_width(line) <= 40 + 1 + display_width("a.rs"));
    }

    #[test]
    fn activity_sanitizes_tool_name_with_no_arg() {
        // Same as above but exercising the `None` branch of `short_arg`,
        // where `tool_name` is used standalone.
        let now = Instant::now();
        let d1 = tmp_dir();
        let mut f = std::fs::File::create(d1.path().join("transcript.jsonl")).unwrap();
        let line = serde_json::json!({
            "type": "tool_call",
            "tool_name": format!("bad\x07name{}", "z".repeat(100)),
            "arguments": {},
        });
        writeln!(f, "{line}").unwrap();
        drop(f);
        let mut view = AgentsView::new();
        view.refresh(&[entry("a", AgentState::Running, now, d1.path().to_path_buf())], now);
        let info = &view.agents()[0];
        assert_eq!(info.activity.len(), 1);
        assert!(!info.activity[0].contains('\x07'));
        assert!(display_width(&info.activity[0]) <= 40);
    }

    #[test]
    fn activity_ignores_partial_trailing_line_and_missing_file() {
        let now = Instant::now();
        let d1 = tmp_dir();
        let path = d1.path().join("transcript.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, r#"{{"type":"tool_call","tool_name":"read","arguments":{{"path":"a.rs"}}}}"#).unwrap();
        write!(f, r#"{{"type":"tool_call","tool_name":"read","arguments":{{"path":"b.rs""#).unwrap(); // partial
        drop(f);
        let mut view = AgentsView::new();
        view.refresh(&[entry("a", AgentState::Running, now, d1.path().to_path_buf())], now);
        assert_eq!(view.agents()[0].activity, vec!["read a.rs".to_string()]);

        let d2 = tmp_dir();
        let mut view2 = AgentsView::new();
        view2.refresh(&[entry("b", AgentState::Running, now, d2.path().to_path_buf())], now);
        assert!(view2.agents()[0].activity.is_empty());
    }

    #[test]
    fn throttle_skips_reread_without_state_change() {
        let now = Instant::now();
        let d1 = tmp_dir();
        std::fs::write(
            d1.path().join("brief.md"),
            "---\nid: a\nstate: running\nstarted: x\nparent: none\nlabel: original\n---\nbody\n",
        )
        .unwrap();
        let mut view = AgentsView::new();
        view.refresh(&[entry("a", AgentState::Running, now, d1.path().to_path_buf())], now);
        assert_eq!(view.agents()[0].description, "original");

        std::fs::remove_file(d1.path().join("brief.md")).unwrap();
        let later = now + Duration::from_millis(200);
        view.refresh(&[entry("a", AgentState::Running, now, d1.path().to_path_buf())], later);
        assert_eq!(view.agents()[0].description, "original");
    }

    #[test]
    fn draw_is_pure_and_deterministic() {
        let now = Instant::now();
        let mut view = AgentsView::new();
        let d1 = tmp_dir();
        view.refresh(&[entry("a", AgentState::Running, now, d1.path().to_path_buf())], now);
        let opts = StripOpts {
            expanded: false,
            term_rows: 40,
            toggle_key_label: "Ctrl+G".to_string(),
            now,
            watch: None,
        };
        let area = Rect::new(0, 0, 40, 4);
        let mut buf1 = Buffer::empty(area);
        let mut buf2 = Buffer::empty(area);
        draw_agents_strip(&mut buf1, area, &view, &opts);
        draw_agents_strip(&mut buf2, area, &view, &opts);
        assert_eq!(buf1, buf2);
    }

    #[test]
    fn agent_line_elapsed_is_pinned_to_opts_now_not_wall_clock() {
        // WR-01 regression: `agent_line`/`draw_agents_strip` must derive the
        // elapsed-seconds column from the caller-supplied `now`, not from a
        // fresh `Instant::now()` call, so output is a pure function of
        // (view, opts) as the module doc promises (UI-04).
        let started = Instant::now();
        let d1 = tmp_dir();
        let mut view = AgentsView::new();
        view.refresh(&[entry("a", AgentState::Running, started, d1.path().to_path_buf())], started);
        let info = &view.agents()[0];

        let now_a = started + Duration::from_secs(5);
        let line_a = agent_line(info, MAX_NAME_WIDTH, 80, now_a);
        let line_a_again = agent_line(info, MAX_NAME_WIDTH, 80, now_a);
        assert_eq!(line_a, line_a_again, "same `now` must yield identical output");

        let now_b = started + Duration::from_secs(65);
        let line_b = agent_line(info, MAX_NAME_WIDTH, 80, now_b);
        assert_ne!(line_a, line_b, "different `now` must change the elapsed column");
        assert!(line_a.contains("5s"), "{line_a:?}");
        assert!(line_b.contains("1m05s"), "{line_b:?}");

        // Sleeping real wall-clock time between two calls with the SAME
        // `now` must not change the output (catches direct
        // `Instant::now()` calls inside `agent_line`).
        let before_sleep = agent_line(info, MAX_NAME_WIDTH, 80, now_a);
        std::thread::sleep(Duration::from_millis(20));
        let after_sleep = agent_line(info, MAX_NAME_WIDTH, 80, now_a);
        assert_eq!(before_sleep, after_sleep);
    }

    #[test]
    fn expanded_detail_lines_elapsed_uses_passed_now() {
        let started = Instant::now();
        let d1 = tmp_dir();
        let mut view = AgentsView::new();
        view.refresh(&[entry("a", AgentState::Running, started, d1.path().to_path_buf())], started);

        let now_a = started + Duration::from_secs(10);
        let lines_a = expanded_detail_lines(&view, 80, now_a);
        let now_b = started + Duration::from_secs(70);
        let lines_b = expanded_detail_lines(&view, 80, now_b);
        assert!(lines_a[0].contains("10s"), "{:?}", lines_a[0]);
        assert!(lines_b[0].contains("1m10s"), "{:?}", lines_b[0]);
    }

    #[test]
    fn draw_works_with_nonexistent_dir() {
        let now = Instant::now();
        let mut view = AgentsView::new();
        let missing = PathBuf::from("/nonexistent/path/for/test/agents_strip");
        view.refresh(&[entry("a", AgentState::Running, now, missing)], now);
        let opts = StripOpts {
            expanded: false,
            term_rows: 40,
            toggle_key_label: "Ctrl+G".to_string(),
            now,
            watch: None,
        };
        let area = Rect::new(0, 0, 40, 4);
        let mut buf = Buffer::empty(area);
        draw_agents_strip(&mut buf, area, &view, &opts);
    }

    #[test]
    fn expanded_detail_lines_include_report_and_worktree() {
        let now = Instant::now();
        let d1 = tmp_dir();
        std::fs::write(
            d1.path().join("brief.md"),
            "---\nid: a\nstate: done\nstarted: x\nparent: none\nlabel: task\n---\nbody\n",
        )
        .unwrap();
        std::fs::write(
            d1.path().join("report.md"),
            "---\nturns: 3\ntokens: 1200\nworktree: /tmp/wt\nbranch: feature/x\n---\nsummary\n",
        )
        .unwrap();
        let mut view = AgentsView::new();
        view.refresh(&[entry("a", AgentState::Running, now, d1.path().to_path_buf())], now);
        let lines = expanded_detail_lines(&view, 80, now);
        assert!(lines.iter().any(|l| l.contains("turns 3") && l.contains("tokens 1200")));
        assert!(lines.iter().any(|l| l.contains("worktree /tmp/wt (feature/x)")));
        assert!(lines.iter().any(|l| l.contains("report") && l.contains("report.md")));
    }

}
