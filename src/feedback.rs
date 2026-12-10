//! Task ratings: did a delegated task get solved, and by which model?
//!
//! The ratings evaluate MODELS (the last segment of the model name, see
//! [`canonical_model_label`]), not agent ids: ids are reused across runs.
//! Collected as training data for model selection. Every worker that ran
//! at least [`REVIEW_MIN_DURATION_SECS`] is queued (`review_queue`, schema
//! v4) when it finishes; a background, strictly serial pipeline
//! (`crate::review_pipeline`) has a read-only reviewer agent check the work
//! item by item against the dispatched brief and records a checklist, a
//! verdict and a rationale with rater `reviewer:<model>`. Reviews are never
//! shown in the conversation; the user can correct any rating with
//! `/feedback revise`.
//!
//! Storage is SQLite at `<nanopi_home>/feedback/ratings.db` (dir 0700,
//! file 0600), with a `revisions` table so a re-review or `/feedback
//! revise` keeps history. Every insert/revise also writes `rating.json`
//! into the agent's archive dir next to `brief.md` / `report.md`.
//!
//! `/feedback recent` shows the model of each row and `/feedback models`
//! aggregates per model ([`model_summary`]).
//!
//! On/off switch ([`enabled`]): `[feedback] enabled = false` in
//! `settings.toml` (or `NANOPI_FEEDBACK=0|off`, which wins) pauses the
//! review pipeline (queued rows stay pending), stops queueing, and skips
//! decision-history writes and `rating.json`.
//! Reading existing data keeps working.

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

/// v1: ratings + revisions. v2: `checklist` (JSON) on ratings, and
/// `old_checklist` / `new_checklist` on revisions. v3: decision history.
/// v4: `review_queue` (the background review pipeline). v5:
/// `tool_durations` (the watchdog's per-class tool duration baseline).
pub const SCHEMA_VERSION: i64 = 5;
/// Agents that ran shorter than this are not queued for review.
pub const REVIEW_MIN_DURATION_SECS: u64 = 120;
/// Review attempts per queued agent before it is `failed` for good.
pub const REVIEW_MAX_ATTEMPTS: i64 = 3;

// ─────────────────────────────────────────────────────────────────────
// Enums
// ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Solved,
    SolvedWithRegressions,
    NotSolved,
    Unsure,
}

impl Verdict {
    pub const ALL: [Verdict; 4] = [Verdict::Solved, Verdict::SolvedWithRegressions, Verdict::NotSolved, Verdict::Unsure];

    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Solved => "solved",
            Verdict::SolvedWithRegressions => "solved_with_regressions",
            Verdict::NotSolved => "not_solved",
            Verdict::Unsure => "unsure",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().replace([' ', '-'], "_").as_str() {
            "solved" | "solved_well" | "yes" | "good" => Some(Verdict::Solved),
            "solved_with_regressions" | "solved_with_regression" | "regressions" | "solved_but_regressed" => {
                Some(Verdict::SolvedWithRegressions)
            }
            "not_solved" | "unsolved" | "no" | "failed" => Some(Verdict::NotSolved),
            "unsure" | "unknown" | "hard_to_say" | "unclear" => Some(Verdict::Unsure),
            _ => None,
        }
    }
}

/// Task difficulty. Ordered `Easy < Medium < Hard`; a dispatch's
/// difficulty is decided by its plan's step count ([`Difficulty::from_steps`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Difficulty {
    Easy,
    Medium,
    Hard,
}

impl Difficulty {
    /// 1–4 steps easy, 5–8 medium, 9–12 (or more) hard.
    pub fn from_steps(steps: usize) -> Self {
        match steps {
            0..=4 => Difficulty::Easy,
            5..=8 => Difficulty::Medium,
            _ => Difficulty::Hard,
        }
    }

    /// The most plan steps a task of this difficulty may have.
    pub fn max_steps(self) -> usize {
        match self {
            Difficulty::Easy => 4,
            Difficulty::Medium => 8,
            Difficulty::Hard => 12,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Difficulty::Easy => "easy",
            Difficulty::Medium => "medium",
            Difficulty::Hard => "hard",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "easy" => Some(Difficulty::Easy),
            "medium" => Some(Difficulty::Medium),
            "hard" => Some(Difficulty::Hard),
            _ => None,
        }
    }
}

/// One checklist item's status in a review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Met,
    Partial,
    Unmet,
    Unverified,
}

impl ItemStatus {
    pub const ALL: [ItemStatus; 4] = [ItemStatus::Met, ItemStatus::Partial, ItemStatus::Unmet, ItemStatus::Unverified];

    pub fn as_str(self) -> &'static str {
        match self {
            ItemStatus::Met => "met",
            ItemStatus::Partial => "partial",
            ItemStatus::Unmet => "unmet",
            ItemStatus::Unverified => "unverified",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.as_str() == s.trim().to_ascii_lowercase())
    }
}

/// One requirement from the dispatched brief, checked against the result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecklistItem {
    pub requirement: String,
    pub status: ItemStatus,
    pub evidence: String,
}

/// `(met, total)` of a stored checklist JSON; `None` without one.
pub fn checklist_counts(json: Option<&str>) -> Option<(usize, usize)> {
    let items: Vec<ChecklistItem> = serde_json::from_str(json?).ok()?;
    Some((items.iter().filter(|i| i.status == ItemStatus::Met).count(), items.len()))
}

// ─────────────────────────────────────────────────────────────────────
// What we know about a finished agent (all read from its archive dir)
// ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AgentFacts {
    pub agent_id: String,
    pub archive_dir: PathBuf,
    /// The label, else the first line of the task.
    pub task_description: String,
    pub brief_sha256: Option<String>,
    pub account: Option<String>,
    pub model: Option<String>,
    pub route_source: Option<String>,
    pub route_reason: Option<String>,
    pub difficulty_prior: Option<Difficulty>,
    pub duration_secs: Option<u64>,
    pub turns: Option<u64>,
    pub tokens: Option<u64>,
    pub end_state: Option<String>,
    pub worktree_outcome: Option<String>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub started: Option<String>,
}

fn fm_opt(fm: &[(String, String)], key: &str) -> Option<String> {
    fm.iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty() && v != "(none)" && v != "(unknown)" && v != "(inherit)")
}

fn read_capped(path: &Path, cap: usize) -> Option<String> {
    crate::memory::read_limited(path, cap).ok()
}

/// The task section of a brief (between `## Task` and the next `## `).
pub fn brief_task(brief: &str) -> String {
    let body = brief.split_once("\n## Task\n").map(|(_, b)| b).unwrap_or(brief);
    let end = body.find("\n## ").unwrap_or(body.len());
    body[..end].trim().to_string()
}

fn sha256_hex(s: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, s.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn clip_chars(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= max {
        return s;
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// Group key used for rows without a model (no model recorded).
pub const UNKNOWN_MODEL: &str = "(unknown)";

/// The ONE model identity used to store, group and display ratings: the
/// last non-empty `/`-separated segment of the model name, so
/// `anthropic/claude-haiku-5-5`, `office/anthropic/claude-haiku-5-5` and a
/// bare `claude-haiku-5-5` are all `claude-haiku-5-5`. No account or provider
/// prefix. `None` for an empty or inherited model.
pub fn canonical_model_label(model: Option<&str>) -> Option<String> {
    let model = model?.trim();
    if model == "(inherit)" {
        return None;
    }
    model.rsplit('/').map(str::trim).find(|seg| !seg.is_empty()).map(str::to_string)
}

impl AgentFacts {
    /// The model identity (see [`canonical_model_label`]); no account.
    pub fn model_label(&self) -> Option<String> {
        canonical_model_label(self.model.as_deref())
    }

    /// Gather everything from `dir` (`brief.md`, `report.md`,
    /// `worker-timings.json`). `None` without a brief.
    pub fn from_dir(dir: &Path) -> Option<Self> {
        let brief = read_capped(&dir.join("brief.md"), 256 * 1024)?;
        let fm = crate::agent::brief::parse_front_matter(&brief);
        let report = read_capped(&dir.join("report.md"), 256 * 1024).unwrap_or_default();
        let rfm = crate::agent::brief::parse_front_matter(&report);
        let task = brief_task(&brief);
        let task_description = fm_opt(&fm, "label")
            .unwrap_or_else(|| clip_chars(task.lines().find(|l| !l.trim().is_empty()).unwrap_or(""), 80));
        let timings = crate::agent::brief::LifecycleTimings::load(dir);
        let mut duration_secs = timings.execution_ms.map(|ms| ms / 1000);
        if duration_secs.is_none() {
            let parse = |s: Option<String>| s.and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok());
            if let (Some(a), Some(b)) = (parse(fm_opt(&fm, "started")), parse(fm_opt(&rfm, "ended"))) {
                duration_secs = u64::try_from((b - a).num_seconds()).ok();
            }
        }
        let num = |k: &str| fm_opt(&rfm, k).and_then(|v| v.parse::<u64>().ok());
        Some(Self {
            agent_id: fm_opt(&fm, "id").unwrap_or_else(|| {
                dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
            }),
            archive_dir: dir.to_path_buf(),
            task_description,
            brief_sha256: (!task.is_empty()).then(|| sha256_hex(&task)),
            account: fm_opt(&fm, "account"),
            model: fm_opt(&fm, "model"),
            route_source: fm_opt(&fm, "route_source"),
            route_reason: fm_opt(&fm, "route_reason"),
            difficulty_prior: fm_opt(&fm, "difficulty").as_deref().and_then(Difficulty::parse),
            duration_secs,
            turns: num("turns"),
            tokens: num("tokens"),
            end_state: fm_opt(&rfm, "state").or_else(|| fm_opt(&fm, "state")),
            worktree_outcome: fm_opt(&fm, "worktree_outcome"),
            worktree: fm_opt(&fm, "worktree"),
            branch: fm_opt(&fm, "branch"),
            started: fm_opt(&fm, "started"),
        })
    }
}

// ─────────────────────────────────────────────────────────────────────
// Formatting
// ─────────────────────────────────────────────────────────────────────

pub fn format_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Rating rows
// ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Rating {
    pub id: i64,
    pub created_at: String,
    pub updated_at: String,
    pub session_id: Option<String>,
    pub agent_id: String,
    pub archive_dir: String,
    pub task_description: String,
    pub brief_sha256: Option<String>,
    pub account: Option<String>,
    pub model: Option<String>,
    pub route_source: Option<String>,
    pub route_reason: Option<String>,
    pub difficulty_prior: Option<String>,
    /// The rater's estimate after the fact (the review's `difficulty_actual`).
    pub difficulty_post: Option<String>,
    pub duration_secs: Option<i64>,
    pub turns: Option<i64>,
    pub tokens: Option<i64>,
    pub end_state: Option<String>,
    pub worktree_outcome: Option<String>,
    pub verdict: String,
    /// `orchestrator` | `user` (older rows may say `reviewer:…`).
    pub rater: String,
    pub rationale: Option<String>,
    pub language: Option<String>,
    pub revised_count: i64,
    /// `[ChecklistItem]` as JSON (schema v2; `None` on v1 rows and user revisions).
    pub checklist: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Revision {
    pub rating_id: i64,
    pub revised_at: String,
    pub old_verdict: String,
    pub old_rater: String,
    pub old_rationale: Option<String>,
    pub new_verdict: String,
    pub new_rater: String,
    pub new_rationale: Option<String>,
    pub old_checklist: Option<String>,
    pub new_checklist: Option<String>,
}

impl Rating {
    /// The model that did the task (last path segment, so old rows stored
    /// as `provider/model` group with new ones); `None` when unknown.
    pub fn model_label(&self) -> Option<String> {
        canonical_model_label(self.model.as_deref())
    }

    pub fn new(facts: &AgentFacts, verdict: Verdict, rater: &str) -> Self {
        let now = crate::util::time::now_iso8601();
        let i = |v: Option<u64>| v.and_then(|n| i64::try_from(n).ok());
        Self {
            id: 0,
            created_at: now.clone(),
            updated_at: now,
            session_id: None,
            agent_id: facts.agent_id.clone(),
            archive_dir: facts.archive_dir.to_string_lossy().into_owned(),
            task_description: facts.task_description.clone(),
            brief_sha256: facts.brief_sha256.clone(),
            account: facts.account.clone(),
            // Stored normalised; `account` stays raw and is never displayed.
            model: facts.model_label(),
            route_source: facts.route_source.clone(),
            route_reason: facts.route_reason.clone(),
            difficulty_prior: facts.difficulty_prior.map(|d| d.as_str().to_string()),
            difficulty_post: None,
            duration_secs: i(facts.duration_secs),
            turns: i(facts.turns),
            tokens: i(facts.tokens),
            end_state: facts.end_state.clone(),
            worktree_outcome: facts.worktree_outcome.clone(),
            verdict: verdict.as_str().to_string(),
            rater: rater.to_string(),
            rationale: None,
            language: None,
            revised_count: 0,
            checklist: None,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Store
// ─────────────────────────────────────────────────────────────────────

/// Where the effective on/off value of the feedback switch came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchSource {
    /// `NANOPI_FEEDBACK` (wins over the file).
    Env,
    /// `[feedback] enabled` in settings.toml.
    Settings,
    /// Neither set: on.
    Default,
}

impl SwitchSource {
    pub fn as_str(self) -> &'static str {
        match self {
            SwitchSource::Env => "NANOPI_FEEDBACK",
            SwitchSource::Settings => "settings.toml",
            SwitchSource::Default => "default",
        }
    }
}

/// Parse a `NANOPI_FEEDBACK` value; `None` for unset/unknown (ignored).
pub fn parse_switch(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        _ => None,
    }
}

/// Effective feedback switch and its source. Read fresh on every call
/// (env + a small TOML file), so `/feedback off|on` applies at once.
/// Test builds read the file only on a thread that opted in
/// ([`test_switch::read_file`]), so a test turning feedback off in its temp
/// `$NANOPI_HOME` cannot leak into tests running in parallel.
pub fn switch_state() -> (bool, SwitchSource) {
    let env = std::env::var("NANOPI_FEEDBACK").ok();
    if let Some(v) = env.as_deref().and_then(parse_switch) {
        return (v, SwitchSource::Env);
    }
    #[cfg(test)]
    if !test_switch::reads_file() {
        return (true, SwitchSource::Default);
    }
    resolve_switch(env.as_deref(), crate::settings_toml::load().feedback.enabled)
}

#[cfg(test)]
pub(crate) mod test_switch {
    thread_local!(static READ: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    /// Let this test thread's `switch_state` read settings.toml.
    pub(crate) fn read_file() {
        READ.with(|r| r.set(true));
    }
    pub(super) fn reads_file() -> bool {
        READ.with(|r| r.get()) && crate::paths::base_override().is_some()
    }
}

/// Precedence: a valid `NANOPI_FEEDBACK` value, then the file, then on.
pub fn resolve_switch(env: Option<&str>, file: Option<bool>) -> (bool, SwitchSource) {
    if let Some(v) = env.and_then(parse_switch) {
        return (v, SwitchSource::Env);
    }
    match file {
        Some(v) => (v, SwitchSource::Settings),
        None => (true, SwitchSource::Default),
    }
}

/// Is feedback data collection on? (review queue + pipeline, decision
/// history, `rating.json`.) Default on.
pub fn enabled() -> bool {
    switch_state().0
}

/// Persist the switch to settings.toml (`[feedback] enabled`).
pub fn set_enabled(on: bool) -> std::io::Result<()> {
    let mut f = crate::settings_toml::load();
    f.feedback.enabled = Some(on);
    crate::settings_toml::save(&f)
}

/// Number of ratings in the store, without creating it when missing.
pub fn ratings_count() -> Result<usize, String> {
    match db_path() {
        Some(p) if p.exists() => Store::open(&p)?.count(),
        _ => Ok(0),
    }
}

pub fn db_path() -> Option<PathBuf> {
    Some(crate::paths::nanopi_home()?.join("feedback").join("ratings.db"))
}

/// Schema v3: SystemOne decision linkage. Additive; the contract is in
/// `docs/systemone.md`. Nothing here is ever sent over the network.
const DECISIONS_V3: &str = "CREATE TABLE IF NOT EXISTS decisions (
    decision_id TEXT PRIMARY KEY,
    created_at TEXT NOT NULL,
    session_id TEXT,
    agent_id TEXT,
    archive_dir TEXT,
    service_host TEXT,
    chosen_model TEXT,
    explore INTEGER,
    needs_review INTEGER,
    tier TEXT
);
CREATE INDEX IF NOT EXISTS decisions_archive ON decisions(archive_dir);
CREATE TABLE IF NOT EXISTS decision_attempts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    decision_id TEXT NOT NULL,
    attempt_index INTEGER NOT NULL,
    model_used TEXT NOT NULL,
    escalated_from TEXT,
    failure_kind TEXT,
    latency_ms INTEGER,
    end_state TEXT,
    verify_outcome TEXT,
    created_at TEXT NOT NULL,
    UNIQUE(decision_id, attempt_index)
);";

/// Schema v4: the background review queue (`crate::review_pipeline`).
const REVIEW_QUEUE_V4: &str = "CREATE TABLE IF NOT EXISTS review_queue (
    archive_dir TEXT PRIMARY KEY,
    agent_id TEXT,
    enqueued_at TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending','running','done','failed','skipped')),
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    updated_at TEXT,
    owner_pid INTEGER
);
CREATE INDEX IF NOT EXISTS review_queue_state ON review_queue(state, enqueued_at);";

/// Schema v5: the watchdog's tool duration baseline, one row per
/// `(repo, tool, class)`. `repo` is the repo root's directory name, `class`
/// the command class (`cargo build`) or the tool name; no command text.
const TOOL_DURATIONS_V5: &str = "CREATE TABLE IF NOT EXISTS tool_durations (
    repo TEXT NOT NULL, tool TEXT NOT NULL, class TEXT NOT NULL,
    calls INTEGER NOT NULL, total_ms INTEGER NOT NULL, avg_ms REAL NOT NULL,
    max_ms INTEGER NOT NULL, last_ms INTEGER NOT NULL, updated_at INTEGER NOT NULL,
    PRIMARY KEY (repo, tool, class));
CREATE INDEX IF NOT EXISTS tool_durations_class ON tool_durations(tool, class);";

/// Weight of the newest sample in `tool_durations.avg_ms` (an exponential
/// moving average: the first call sets it, then `avg * 0.9 + ms * 0.1`).
pub const TOOL_DURATION_EMA_ALPHA: f64 = 0.1;

/// One successful tool call to fold into `tool_durations`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSample {
    pub repo: String,
    pub tool: String,
    pub class: String,
    pub ms: u64,
}

/// One `tool_durations` row.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDurationRow {
    pub repo: String,
    pub tool: String,
    pub class: String,
    pub calls: u64,
    pub total_ms: u64,
    pub avg_ms: f64,
    pub max_ms: u64,
    pub last_ms: u64,
    /// Unix ms of the last update.
    pub updated_at: i64,
}

fn tool_duration_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ToolDurationRow> {
    let u = |i: usize| -> rusqlite::Result<u64> { r.get::<_, i64>(i).map(|v| v.max(0) as u64) };
    Ok(ToolDurationRow {
        repo: r.get(0)?,
        tool: r.get(1)?,
        class: r.get(2)?,
        calls: u(3)?,
        total_ms: u(4)?,
        avg_ms: r.get(5)?,
        max_ms: u(6)?,
        last_ms: u(7)?,
        updated_at: r.get(8)?,
    })
}

/// The pre-v5 JSON baseline files, removed by the v5 migration (their data
/// is not carried over): `<nanopi_home>/cache/{tool-durations.json,baseline.key}`,
/// with `nanopi_home` taken as the parent of the store's `feedback/` dir.
fn legacy_baseline_files(db: &Path) -> Vec<PathBuf> {
    let Some(dir) = db.parent().filter(|dir| dir.file_name().is_some_and(|n| n == "feedback")) else { return Vec::new() };
    if db.file_name().is_none_or(|name| name != "ratings.db") { return Vec::new() }
    let Some(home) = dir.parent() else { return Vec::new() };
    let cache = home.join("cache");
    vec![cache.join("tool-durations.json"), cache.join("baseline.key")]
}

/// State of a `review_queue` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueState {
    Pending,
    Running,
    Done,
    Failed,
    Skipped,
}

impl QueueState {
    pub fn as_str(self) -> &'static str {
        match self {
            QueueState::Pending => "pending",
            QueueState::Running => "running",
            QueueState::Done => "done",
            QueueState::Failed => "failed",
            QueueState::Skipped => "skipped",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Pending, Self::Running, Self::Done, Self::Failed, Self::Skipped].into_iter().find(|q| q.as_str() == s)
    }
}

/// One `review_queue` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueRow {
    pub archive_dir: String,
    pub agent_id: Option<String>,
    pub enqueued_at: String,
    pub state: QueueState,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub updated_at: Option<String>,
}

/// Row counts per queue state (`/feedback`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueCounts {
    pub pending: usize,
    pub running: usize,
    pub done: usize,
    pub failed: usize,
    pub skipped: usize,
}

impl QueueCounts {
    pub fn summary(&self) -> String {
        let mut s = format!(
            "reviews: {} pending, {} running, {} done, {} failed",
            self.pending, self.running, self.done, self.failed
        );
        if self.skipped > 0 {
            s.push_str(&format!(", {} skipped", self.skipped));
        }
        s
    }
}

fn row_to_queue(r: &rusqlite::Row<'_>) -> rusqlite::Result<QueueRow> {
    let state: String = r.get(3)?;
    Ok(QueueRow {
        archive_dir: r.get(0)?,
        agent_id: r.get(1)?,
        enqueued_at: r.get(2)?,
        state: QueueState::parse(&state).unwrap_or(QueueState::Failed),
        attempts: r.get(4)?,
        last_error: r.get(5)?,
        updated_at: r.get(6)?,
    })
}

const QUEUE_COLUMNS: &str = "archive_dir, agent_id, enqueued_at, state, attempts, last_error, updated_at";

/// Busy wait for the decision-event writer. Short on purpose: these writes
/// run on a detached thread and must never hold anything up.
pub const EVENT_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

/// `host[:port]` of a service URL; credentials, path and query are dropped.
pub fn service_host(base_url: &str) -> Option<String> {
    let u = reqwest::Url::parse(base_url).ok()?;
    let host = u.host_str()?;
    Some(match u.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    })
}

/// One SystemOne decision made for an agent dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DecisionRow {
    pub decision_id: String,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub archive_dir: Option<String>,
    pub service_host: Option<String>,
    pub chosen_model: Option<String>,
    pub explore: bool,
    pub needs_review: bool,
    pub tier: Option<String>,
}

/// One provider attempt under a decision. Upserted by
/// `(decision_id, attempt_index)`; `None` fields never erase stored values.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AttemptRow {
    pub decision_id: String,
    pub attempt_index: i64,
    pub model_used: String,
    pub escalated_from: Option<String>,
    pub failure_kind: Option<String>,
    pub latency_ms: Option<i64>,
    pub end_state: Option<String>,
    pub verify_outcome: Option<String>,
}

pub struct Store {
    conn: Connection,
}

/// New values for an existing rating ([`Store::apply_update`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub verdict: Verdict,
    pub rater: String,
    pub rationale: Option<String>,
    pub checklist: Option<String>,
    pub difficulty_post: Option<String>,
}

const COLUMNS: &str = "id, created_at, updated_at, session_id, agent_id, archive_dir, task_description, \
    brief_sha256, account, model, route_source, route_reason, difficulty_prior, difficulty_post, \
    duration_secs, turns, tokens, end_state, worktree_outcome, verdict, rater, rationale, language, revised_count, checklist";

fn row_to_rating(r: &rusqlite::Row<'_>) -> rusqlite::Result<Rating> {
    Ok(Rating {
        id: r.get(0)?,
        created_at: r.get(1)?,
        updated_at: r.get(2)?,
        session_id: r.get(3)?,
        agent_id: r.get(4)?,
        archive_dir: r.get(5)?,
        task_description: r.get(6)?,
        brief_sha256: r.get(7)?,
        account: r.get(8)?,
        model: r.get(9)?,
        route_source: r.get(10)?,
        route_reason: r.get(11)?,
        difficulty_prior: r.get(12)?,
        difficulty_post: r.get(13)?,
        duration_secs: r.get(14)?,
        turns: r.get(15)?,
        tokens: r.get(16)?,
        end_state: r.get(17)?,
        worktree_outcome: r.get(18)?,
        verdict: r.get(19)?,
        rater: r.get(20)?,
        rationale: r.get(21)?,
        language: r.get(22)?,
        revised_count: r.get(23)?,
        checklist: r.get(24)?,
    })
}

fn sql_err(e: rusqlite::Error) -> String {
    format!("feedback store: {e}")
}

impl Store {
    /// Raw connection for tests that inspect tables directly.
    #[cfg(test)]
    pub(crate) fn conn_for_test(&self) -> &Connection {
        &self.conn
    }

    /// Open (creating) the store under `nanopi_home`.
    pub fn open_default() -> Result<Self, String> {
        Self::open(&db_path().ok_or("cannot resolve NANOPI_HOME")?)
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        Self::open_with_timeout(path, std::time::Duration::from_secs(5))
    }

    /// As [`open`](Self::open), waiting at most `busy` on a locked database.
    pub fn open_with_timeout(path: &Path, busy: std::time::Duration) -> Result<Self, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Create with 0600 before SQLite ever sees it.
            let _ = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path);
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        let conn = Connection::open(path).map_err(sql_err)?;
        conn.busy_timeout(busy).map_err(sql_err)?;
        let mut s = Self { conn };
        let upgraded_to_v5 = s.migrate()?;
        if upgraded_to_v5 {
            // Only these two files, and a missing one is fine.
            for f in legacy_baseline_files(path) {
                let _ = std::fs::remove_file(f);
            }
        }
        Ok(s)
    }

    /// Bring the schema to [`SCHEMA_VERSION`]. Returns whether this call
    /// crossed v5 (the caller then removes the old JSON baseline files).
    fn migrate(&mut self) -> Result<bool, String> {
        let version = |conn: &Connection| conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).map_err(sql_err);
        match version(&self.conn)? {
            SCHEMA_VERSION => return Ok(false),
            v if v > SCHEMA_VERSION => return Err(format!("feedback store schema v{v} is newer than this nanopi (v{SCHEMA_VERSION})")),
            _ => {}
        }
        // Serialize upgrades and recheck inside the write lock: another
        // connection may have migrated after our first version read.
        let tx = self.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(sql_err)?;
        let version = version(&tx)?;
        if version >= SCHEMA_VERSION {
            return if version == SCHEMA_VERSION { Ok(false) } else {
                Err(format!("feedback store schema v{version} is newer than this nanopi (v{SCHEMA_VERSION})"))
            };
        }
        if version < 1 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS ratings (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    session_id TEXT,
                    agent_id TEXT NOT NULL,
                    archive_dir TEXT NOT NULL,
                    task_description TEXT NOT NULL,
                    brief_sha256 TEXT,
                    account TEXT,
                    model TEXT,
                    route_source TEXT,
                    route_reason TEXT,
                    difficulty_prior TEXT CHECK (difficulty_prior IN ('easy','medium','hard')),
                    difficulty_post TEXT CHECK (difficulty_post IN ('easy','medium','hard')),
                    duration_secs INTEGER,
                    turns INTEGER,
                    tokens INTEGER,
                    end_state TEXT,
                    worktree_outcome TEXT,
                    verdict TEXT NOT NULL CHECK (verdict IN ('solved','solved_with_regressions','not_solved','unsure')),
                    rater TEXT NOT NULL,
                    rationale TEXT,
                    language TEXT,
                    revised_count INTEGER NOT NULL DEFAULT 0
                );
                CREATE INDEX IF NOT EXISTS ratings_agent ON ratings(agent_id);
                CREATE INDEX IF NOT EXISTS ratings_archive ON ratings(archive_dir);
                CREATE TABLE IF NOT EXISTS revisions (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    rating_id INTEGER NOT NULL REFERENCES ratings(id),
                    revised_at TEXT NOT NULL,
                    old_verdict TEXT NOT NULL,
                    old_rater TEXT NOT NULL,
                    old_rationale TEXT,
                    new_verdict TEXT NOT NULL,
                    new_rater TEXT NOT NULL,
                    new_rationale TEXT
                );
                CREATE INDEX IF NOT EXISTS revisions_rating ON revisions(rating_id);",
            )
            .map_err(sql_err)?;
        }
        if version < 2 {
            // Additive: v1 rows keep working with NULL checklists.
            tx.execute_batch(
                "ALTER TABLE ratings ADD COLUMN checklist TEXT;
                 ALTER TABLE revisions ADD COLUMN old_checklist TEXT;
                 ALTER TABLE revisions ADD COLUMN new_checklist TEXT;",
            )
            .map_err(sql_err)?;
        }
        if version < 3 {
            // Additive: new tables only; ratings are untouched.
            tx.execute_batch(DECISIONS_V3).map_err(sql_err)?;
        }
        if version < 4 {
            // Additive: the background review queue.
            tx.execute_batch(REVIEW_QUEUE_V4).map_err(sql_err)?;
        }
        if version < 5 {
            // Additive: the tool duration baseline.
            tx.execute_batch(TOOL_DURATIONS_V5).map_err(sql_err)?;
        }
        tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}")).map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(version < 5)
    }

    /// Fold successful tool calls into `tool_durations`, one UPSERT per
    /// sample, all in one transaction: `calls + 1`, `total_ms + ms`,
    /// `max_ms = max`, `last_ms = ms`, `avg_ms` an EMA
    /// ([`TOOL_DURATION_EMA_ALPHA`]; the first call sets it).
    pub fn record_tool_durations(&mut self, samples: &[ToolSample], now_ms: i64) -> Result<usize, String> {
        if samples.is_empty() {
            return Ok(0);
        }
        let keep = 1.0 - TOOL_DURATION_EMA_ALPHA;
        let tx = self.conn.transaction().map_err(sql_err)?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO tool_durations (repo, tool, class, calls, total_ms, avg_ms, max_ms, last_ms, updated_at)
                     VALUES (?1, ?2, ?3, 1, ?4, ?4, ?4, ?4, ?5)
                     ON CONFLICT(repo, tool, class) DO UPDATE SET
                        calls = calls + 1,
                        total_ms = total_ms + excluded.last_ms,
                        avg_ms = avg_ms * ?6 + excluded.last_ms * ?7,
                        max_ms = MAX(max_ms, excluded.last_ms),
                        last_ms = excluded.last_ms,
                        updated_at = excluded.updated_at",
                )
                .map_err(sql_err)?;
            for s in samples {
                let ms = s.ms.min(i64::MAX as u64) as i64;
                stmt.execute(params![s.repo, s.tool, s.class, ms, now_ms, keep, TOOL_DURATION_EMA_ALPHA]).map_err(sql_err)?;
            }
        }
        tx.commit().map_err(sql_err)?;
        Ok(samples.len())
    }

    /// The row for one `(repo, tool, class)`, if any call was recorded.
    pub fn tool_duration(&self, repo: &str, tool: &str, class: &str) -> Result<Option<ToolDurationRow>, String> {
        self.conn
            .prepare_cached(
                "SELECT repo, tool, class, calls, total_ms, avg_ms, max_ms, last_ms, updated_at
                 FROM tool_durations WHERE repo = ?1 AND tool = ?2 AND class = ?3",
            )
            .and_then(|mut s| s.query_row(params![repo, tool, class], tool_duration_row).optional())
            .map_err(sql_err)
    }

    /// Rows by `total_ms` descending, at most `limit`. `repo: None` is every
    /// repo; `filter` keeps classes containing it (plain substring).
    pub fn tool_durations(&self, repo: Option<&str>, filter: Option<&str>, limit: usize) -> Result<Vec<ToolDurationRow>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT repo, tool, class, calls, total_ms, avg_ms, max_ms, last_ms, updated_at
                 FROM tool_durations
                 WHERE (?1 IS NULL OR repo = ?1) AND (?2 IS NULL OR instr(class, ?2) > 0)
                 ORDER BY total_ms DESC, repo, tool, class LIMIT ?3",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![repo, filter, limit.min(i64::MAX as usize) as i64], tool_duration_row)
            .map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }

    pub fn insert(&self, r: &Rating) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO ratings (created_at, updated_at, session_id, agent_id, archive_dir, task_description,
                    brief_sha256, account, model, route_source, route_reason, difficulty_prior, difficulty_post,
                    duration_secs, turns, tokens, end_state, worktree_outcome, verdict, rater, rationale, language,
                    revised_count, checklist)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,0,?23)",
                params![
                    r.created_at, r.updated_at, r.session_id, r.agent_id, r.archive_dir, r.task_description,
                    r.brief_sha256, r.account, r.model, r.route_source, r.route_reason, r.difficulty_prior,
                    r.difficulty_post, r.duration_secs, r.turns, r.tokens, r.end_state, r.worktree_outcome,
                    r.verdict, r.rater, r.rationale, r.language, r.checklist,
                ],
            )
            .map_err(sql_err)?;
        let id = self.conn.last_insert_rowid();
        self.write_sidecar(id);
        Ok(id)
    }

    pub fn get(&self, id: i64) -> Result<Option<Rating>, String> {
        self.conn
            .query_row(&format!("SELECT {COLUMNS} FROM ratings WHERE id = ?1"), [id], row_to_rating)
            .optional()
            .map_err(sql_err)
    }

    /// `12` (row id), `a3` (latest rating of any agent `a3`), or
    /// `<run>/a3` / an archive dir path (that exact agent).
    pub fn resolve(&self, reference: &str) -> Result<Option<Rating>, String> {
        let r = reference.trim();
        if let Ok(id) = r.parse::<i64>() {
            return self.get(id);
        }
        let q = if r.contains('/') {
            let suffix = format!("%/{}", r.trim_end_matches('/'));
            self.conn
                .query_row(
                    &format!("SELECT {COLUMNS} FROM ratings WHERE archive_dir = ?1 OR archive_dir LIKE ?2 ORDER BY id DESC LIMIT 1"),
                    params![r, suffix],
                    row_to_rating,
                )
                .optional()
        } else {
            self.conn
                .query_row(
                    &format!("SELECT {COLUMNS} FROM ratings WHERE agent_id = ?1 ORDER BY id DESC LIMIT 1"),
                    [r],
                    row_to_rating,
                )
                .optional()
        };
        q.map_err(sql_err)
    }

    /// Any rating already stored for this exact archive dir.
    pub fn for_archive(&self, dir: &Path) -> Result<Option<Rating>, String> {
        self.conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM ratings WHERE archive_dir = ?1 ORDER BY id DESC LIMIT 1"),
                [dir.to_string_lossy()],
                row_to_rating,
            )
            .optional()
            .map_err(sql_err)
    }

    /// Replace the verdict (user correction), keeping the old one in
    /// `revisions`. The checklist is left as the orchestrator wrote it.
    pub fn revise(&mut self, reference: &str, verdict: Verdict, rationale: Option<&str>, rater: &str) -> Result<Rating, String> {
        let old = self.resolve(reference)?.ok_or_else(|| format!("no rating matches `{reference}`"))?;
        let update = Update {
            verdict,
            rater: rater.to_string(),
            rationale: rationale.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
            checklist: old.checklist.clone(),
            difficulty_post: old.difficulty_post.clone(),
        };
        self.apply_update(&old, update)
    }

    /// Replace verdict, rater, rationale, checklist and difficulty of an
    /// existing row (a re-review), keeping the old values in `revisions`.
    pub fn apply_update(&mut self, old: &Rating, u: Update) -> Result<Rating, String> {
        let now = crate::util::time::now_iso8601();
        let tx = self.conn.transaction().map_err(sql_err)?;
        tx.execute(
            "INSERT INTO revisions (rating_id, revised_at, old_verdict, old_rater, old_rationale, new_verdict, new_rater,
                new_rationale, old_checklist, new_checklist)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![
                old.id, now, old.verdict, old.rater, old.rationale, u.verdict.as_str(), u.rater, u.rationale,
                old.checklist, u.checklist,
            ],
        )
        .map_err(sql_err)?;
        tx.execute(
            "UPDATE ratings SET verdict = ?1, rater = ?2, rationale = ?3, updated_at = ?4, checklist = ?5,
                difficulty_post = ?6, revised_count = revised_count + 1 WHERE id = ?7",
            params![u.verdict.as_str(), u.rater, u.rationale, now, u.checklist, u.difficulty_post, old.id],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        self.write_sidecar(old.id);
        self.get(old.id)?.ok_or_else(|| "rating vanished".into())
    }

    pub fn revisions(&self, rating_id: i64) -> Result<Vec<Revision>, String> {
        let mut st = self
            .conn
            .prepare(
                "SELECT rating_id, revised_at, old_verdict, old_rater, old_rationale, new_verdict, new_rater, new_rationale,
                    old_checklist, new_checklist
                 FROM revisions WHERE rating_id = ?1 ORDER BY id",
            )
            .map_err(sql_err)?;
        let rows = st
            .query_map([rating_id], |r| {
                Ok(Revision {
                    rating_id: r.get(0)?,
                    revised_at: r.get(1)?,
                    old_verdict: r.get(2)?,
                    old_rater: r.get(3)?,
                    old_rationale: r.get(4)?,
                    new_verdict: r.get(5)?,
                    new_rater: r.get(6)?,
                    new_rationale: r.get(7)?,
                    old_checklist: r.get(8)?,
                    new_checklist: r.get(9)?,
                })
            })
            .map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }

    /// Newest first.
    pub fn recent(&self, n: usize) -> Result<Vec<Rating>, String> {
        let mut st = self
            .conn
            .prepare(&format!("SELECT {COLUMNS} FROM ratings ORDER BY id DESC LIMIT ?1"))
            .map_err(sql_err)?;
        let rows = st.query_map([n as i64], row_to_rating).map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }

    /// Every rating, oldest first (export).
    pub fn all(&self) -> Result<Vec<Rating>, String> {
        let mut st = self.conn.prepare(&format!("SELECT {COLUMNS} FROM ratings ORDER BY id")).map_err(sql_err)?;
        let rows = st.query_map([], row_to_rating).map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }

    pub fn count(&self) -> Result<usize, String> {
        let n: i64 = self.conn.query_row("SELECT COUNT(*) FROM ratings", [], |r| r.get(0)).map_err(sql_err)?;
        Ok(n as usize)
    }

    /// Record a decision. Idempotent: a repeated decision id is ignored.
    pub fn record_decision(&self, d: &DecisionRow) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT OR IGNORE INTO decisions (decision_id, created_at, session_id, agent_id, archive_dir,
                    service_host, chosen_model, explore, needs_review, tier)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    d.decision_id,
                    now_rfc3339(),
                    d.session_id,
                    d.agent_id,
                    d.archive_dir,
                    d.service_host,
                    d.chosen_model,
                    d.explore,
                    d.needs_review,
                    d.tier,
                ],
            )
            .map_err(sql_err)?;
        Ok(())
    }

    /// Record or update one attempt. Upserted on `(decision_id,
    /// attempt_index)`, so a resumed run or `/agents continue` never
    /// duplicates history; `None` fields keep whatever is stored.
    pub fn record_attempt(&self, a: &AttemptRow) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO decision_attempts (decision_id, attempt_index, model_used, escalated_from,
                    failure_kind, latency_ms, end_state, verify_outcome, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(decision_id, attempt_index) DO UPDATE SET
                    model_used = excluded.model_used,
                    escalated_from = COALESCE(excluded.escalated_from, decision_attempts.escalated_from),
                    failure_kind = COALESCE(excluded.failure_kind, decision_attempts.failure_kind),
                    latency_ms = COALESCE(excluded.latency_ms, decision_attempts.latency_ms),
                    end_state = COALESCE(excluded.end_state, decision_attempts.end_state),
                    verify_outcome = COALESCE(excluded.verify_outcome, decision_attempts.verify_outcome)",
                params![
                    a.decision_id,
                    a.attempt_index,
                    a.model_used,
                    a.escalated_from,
                    a.failure_kind,
                    a.latency_ms,
                    a.end_state,
                    a.verify_outcome,
                    now_rfc3339(),
                ],
            )
            .map_err(sql_err)?;
        Ok(())
    }

    /// Set the end state (and, when known, verify/worktree outcome and
    /// latency) of an existing attempt. Returns false if no such attempt.
    pub fn finish_attempt(
        &self, decision_id: &str, attempt_index: i64, end_state: &str, verify_outcome: Option<&str>, latency_ms: Option<i64>,
    ) -> Result<bool, String> {
        let n = self
            .conn
            .execute(
                "UPDATE decision_attempts SET end_state = ?3,
                    verify_outcome = COALESCE(?4, verify_outcome),
                    latency_ms = COALESCE(?5, latency_ms)
                 WHERE decision_id = ?1 AND attempt_index = ?2",
                params![decision_id, attempt_index, end_state, verify_outcome, latency_ms],
            )
            .map_err(sql_err)?;
        Ok(n > 0)
    }

    // ── review queue (v4) ────────────────────────────────────────────

    /// Queue `archive_dir` for a background review. Idempotent: an agent
    /// already queued (in any state) is left alone. Returns whether a row
    /// was added.
    pub fn enqueue_review(&self, archive_dir: &Path, agent_id: &str) -> Result<bool, String> {
        let now = now_rfc3339();
        let n = self
            .conn
            .execute(
                "INSERT OR IGNORE INTO review_queue (archive_dir, agent_id, enqueued_at, state, attempts, updated_at)
                 VALUES (?1, ?2, ?3, 'pending', 0, ?3)",
                params![archive_dir.to_string_lossy(), agent_id, now],
            )
            .map_err(sql_err)?;
        Ok(n > 0)
    }

    /// The oldest pending row (FIFO by `enqueued_at`), without claiming it.
    pub fn next_pending(&self) -> Result<Option<QueueRow>, String> {
        self.conn
            .query_row(
                &format!("SELECT {QUEUE_COLUMNS} FROM review_queue WHERE state = 'pending'
                    ORDER BY enqueued_at, rowid LIMIT 1"),
                [],
                row_to_queue,
            )
            .optional()
            .map_err(sql_err)
    }

    /// Atomically move the oldest pending row to `running`, owned by this
    /// process, counting the attempt. `None` when nothing is pending.
    pub fn claim_next(&self) -> Result<Option<QueueRow>, String> {
        loop {
            let Some(row) = self.next_pending()? else { return Ok(None) };
            let n = self
                .conn
                .execute(
                    "UPDATE review_queue SET state = 'running', attempts = attempts + 1, updated_at = ?2, owner_pid = ?3
                     WHERE archive_dir = ?1 AND state = 'pending'",
                    params![row.archive_dir, now_rfc3339(), std::process::id()],
                )
                .map_err(sql_err)?;
            if n > 0 {
                return self.queue_row(Path::new(&row.archive_dir));
            }
            // Another process took it first; look again.
        }
    }

    pub fn queue_row(&self, archive_dir: &Path) -> Result<Option<QueueRow>, String> {
        self.conn
            .query_row(
                &format!("SELECT {QUEUE_COLUMNS} FROM review_queue WHERE archive_dir = ?1"),
                params![archive_dir.to_string_lossy()],
                row_to_queue,
            )
            .optional()
            .map_err(sql_err)
    }

    /// Set a row's state (and error text; `None` clears it).
    pub fn mark(&self, archive_dir: &Path, state: QueueState, last_error: Option<&str>) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE review_queue SET state = ?2, last_error = ?3, updated_at = ?4,
                    owner_pid = CASE WHEN ?2 = 'running' THEN owner_pid ELSE NULL END
                 WHERE archive_dir = ?1",
                params![archive_dir.to_string_lossy(), state.as_str(), last_error, now_rfc3339()],
            )
            .map_err(sql_err)?;
        Ok(())
    }

    /// A failed attempt: back to `pending` while attempts remain, else
    /// `failed` for good. Returns the new state.
    pub fn fail_attempt(&self, archive_dir: &Path, error: &str) -> Result<QueueState, String> {
        let attempts = self.queue_row(archive_dir)?.map_or(REVIEW_MAX_ATTEMPTS, |r| r.attempts);
        let state = if attempts >= REVIEW_MAX_ATTEMPTS { QueueState::Failed } else { QueueState::Pending };
        self.mark(archive_dir, state, Some(error))?;
        Ok(state)
    }

    /// Rows left `running` by a process that is gone go back to `pending`
    /// (their attempt is not counted). Returns how many were reset.
    pub fn reset_stale_running(&self) -> Result<usize, String> {
        let rows: Vec<(String, Option<i64>)> = {
            let mut st = self
                .conn
                .prepare("SELECT archive_dir, owner_pid FROM review_queue WHERE state = 'running'")
                .map_err(sql_err)?;
            let it = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(sql_err)?;
            it.collect::<Result<_, _>>().map_err(sql_err)?
        };
        let me = i64::from(std::process::id());
        let mut n = 0;
        for (dir, pid) in rows {
            let alive = pid.is_some_and(|p| p != me && u32::try_from(p).is_ok_and(crate::background::pid_alive));
            if alive {
                continue;
            }
            n += self
                .conn
                .execute(
                    "UPDATE review_queue SET state = 'pending', attempts = MAX(attempts - 1, 0), owner_pid = NULL, updated_at = ?2
                     WHERE archive_dir = ?1 AND state = 'running'",
                    params![dir, now_rfc3339()],
                )
                .map_err(sql_err)?;
        }
        Ok(n)
    }

    pub fn queue_counts(&self) -> Result<QueueCounts, String> {
        let mut c = QueueCounts::default();
        let mut st = self.conn.prepare("SELECT state, COUNT(*) FROM review_queue GROUP BY state").map_err(sql_err)?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).map_err(sql_err)?;
        for row in rows {
            let (state, n) = row.map_err(sql_err)?;
            let n = n as usize;
            match QueueState::parse(&state) {
                Some(QueueState::Pending) => c.pending = n,
                Some(QueueState::Running) => c.running = n,
                Some(QueueState::Done) => c.done = n,
                Some(QueueState::Failed) => c.failed = n,
                Some(QueueState::Skipped) => c.skipped = n,
                None => {}
            }
        }
        Ok(c)
    }

    /// Pending, running and failed rows, oldest first (`/feedback queue`).
    pub fn queue_open(&self) -> Result<Vec<QueueRow>, String> {
        let mut st = self
            .conn
            .prepare(&format!(
                "SELECT {QUEUE_COLUMNS} FROM review_queue WHERE state IN ('pending','running','failed')
                 ORDER BY enqueued_at, rowid"
            ))
            .map_err(sql_err)?;
        let rows = st.query_map([], row_to_queue).map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }

    /// `rating.json` next to the agent's brief/report. Best effort.
    /// Skipped while the feedback switch is off.
    fn write_sidecar(&self, id: i64) {
        if !enabled() {
            return;
        }
        let Ok(Some(r)) = self.get(id) else { return };
        let dir = PathBuf::from(&r.archive_dir);
        if !dir.is_dir() {
            return;
        }
        let revisions = self.revisions(id).unwrap_or_default();
        let checklist: serde_json::Value =
            r.checklist.as_deref().and_then(|c| serde_json::from_str(c).ok()).unwrap_or(serde_json::Value::Null);
        let body = serde_json::json!({
            "rating": r, "model_label": r.model_label(), "checklist": checklist, "revisions": revisions
        });
        let path = dir.join("rating.json");
        let text = serde_json::to_string_pretty(&body).unwrap_or_default();
        if let Err(e) = std::fs::write(&path, text) {
            crate::note!("nanopi: debug: cannot write {}: {e}", path.display());
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

/// Widest model label shown in a table.
const MODEL_COL: usize = 28;

/// `/feedback recent` table. The worker's model (not the agent id, which is
/// reused across runs) says whose work was rated; `id` is the rating id.
pub fn format_recent(rows: &[Rating]) -> Vec<String> {
    if rows.is_empty() {
        return vec!["no task ratings recorded yet".into()];
    }
    let mut out = vec![format!(
        "{:>4}  {:<16}  {:<mw$}  {:<34}  {:<6}  {:>6}  {:<23}  {:<5}  {}",
        "id", "time", "model", "task", "diff", "dur", "verdict", "met", "rater",
        mw = MODEL_COL + 1
    )];
    for r in rows {
        let time = r.created_at.get(..16).unwrap_or(&r.created_at).replace('T', " ");
        let dur = r.duration_secs.map(|d| format_duration(d.max(0) as u64)).unwrap_or_else(|| "-".into());
        let rev = if r.revised_count > 0 { format!(" (rev {})", r.revised_count) } else { String::new() };
        let met = checklist_counts(r.checklist.as_deref()).map(|(m, t)| format!("{m}/{t}")).unwrap_or_else(|| "-".into());
        // Legacy `reviewer:<account/model>` raters are shown without the model.
        let rater = if r.rater.starts_with("reviewer:") { "reviewer" } else { r.rater.as_str() };
        let model = r.model_label().map(|m| clip_chars(&m, MODEL_COL)).unwrap_or_else(|| "-".into());
        out.push(format!(
            "{:>4}  {:<16}  {:<mw$}  {:<34}  {:<6}  {:>6}  {:<23}  {:<5}  {}{rev}",
            r.id,
            time,
            model,
            clip_chars(&r.task_description, 33),
            r.difficulty_post.as_deref().or(r.difficulty_prior.as_deref()).unwrap_or("-"),
            dur,
            r.verdict,
            met,
            rater,
            mw = MODEL_COL + 1
        ));
    }
    out
}

// ─────────────────────────────────────────────────────────────────────
// Per-model summary (`/feedback models`)
// ─────────────────────────────────────────────────────────────────────

/// Aggregate of every rating of one model label.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelStat {
    /// Model name (last path segment), or [`UNKNOWN_MODEL`].
    pub label: String,
    pub count: usize,
    pub solved: usize,
    pub with_regressions: usize,
    pub not_solved: usize,
    pub unsure: usize,
    /// Checklist items met / total, over rows that have a checklist.
    pub items_met: usize,
    pub items_total: usize,
    pub rows_with_checklist: usize,
    pub avg_duration_secs: Option<f64>,
    pub avg_tokens: Option<f64>,
    /// `difficulty_post`, else `difficulty_prior`. Rows with neither are not counted.
    pub easy: usize,
    pub medium: usize,
    pub hard: usize,
}

impl ModelStat {
    /// solved ÷ (all except unsure); `None` when that is 0.
    pub fn solved_rate(&self) -> Option<f64> {
        let denom = self.solved + self.with_regressions + self.not_solved;
        (denom > 0).then(|| self.solved as f64 / denom as f64)
    }

    /// Average checklist met-rate: sum met ÷ sum items; `None` without a checklist.
    pub fn met_rate(&self) -> Option<f64> {
        (self.items_total > 0).then(|| self.items_met as f64 / self.items_total as f64)
    }
}

/// Group `rows` by model label. Sorted by count (descending), then label.
pub fn model_summary(rows: &[Rating]) -> Vec<ModelStat> {
    #[derive(Default)]
    struct Acc {
        stat: ModelStat,
        dur: (f64, usize),
        tok: (f64, usize),
    }
    let mut groups: std::collections::BTreeMap<String, Acc> = Default::default();
    for r in rows {
        let label = r.model_label().unwrap_or_else(|| UNKNOWN_MODEL.to_string());
        let a = groups.entry(label.clone()).or_insert_with(|| Acc { stat: ModelStat { label, ..Default::default() }, ..Default::default() });
        let s = &mut a.stat;
        s.count += 1;
        match Verdict::parse(&r.verdict) {
            Some(Verdict::Solved) => s.solved += 1,
            Some(Verdict::SolvedWithRegressions) => s.with_regressions += 1,
            Some(Verdict::NotSolved) => s.not_solved += 1,
            Some(Verdict::Unsure) | None => s.unsure += 1,
        }
        if let Some((m, t)) = checklist_counts(r.checklist.as_deref()) {
            s.items_met += m;
            s.items_total += t;
            s.rows_with_checklist += 1;
        }
        if let Some(d) = r.duration_secs {
            a.dur = (a.dur.0 + d.max(0) as f64, a.dur.1 + 1);
        }
        if let Some(t) = r.tokens {
            a.tok = (a.tok.0 + t.max(0) as f64, a.tok.1 + 1);
        }
        match r.difficulty_post.as_deref().or(r.difficulty_prior.as_deref()).and_then(Difficulty::parse) {
            Some(Difficulty::Easy) => s.easy += 1,
            Some(Difficulty::Medium) => s.medium += 1,
            Some(Difficulty::Hard) => s.hard += 1,
            None => {}
        }
    }
    let mut out: Vec<ModelStat> = groups
        .into_values()
        .map(|a| ModelStat {
            avg_duration_secs: (a.dur.1 > 0).then(|| a.dur.0 / a.dur.1 as f64),
            avg_tokens: (a.tok.1 > 0).then(|| a.tok.0 / a.tok.1 as f64),
            ..a.stat
        })
        .collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
    out
}

fn fmt_pct(v: Option<f64>) -> String {
    v.map(|v| format!("{:.0}%", v * 100.0)).unwrap_or_else(|| "-".into())
}

fn fmt_tokens(v: Option<f64>) -> String {
    match v {
        None => "-".into(),
        Some(t) if t >= 1_000_000.0 => format!("{:.1}M", t / 1_000_000.0),
        Some(t) if t >= 1000.0 => format!("{:.1}k", t / 1000.0),
        Some(t) => format!("{t:.0}"),
    }
}

/// `/feedback models` table: one line per model plus a legend.
pub fn format_model_summary(stats: &[ModelStat]) -> Vec<String> {
    if stats.is_empty() {
        return vec!["no task ratings recorded yet".into()];
    }
    let mut out = vec![format!(
        "{:<mw$}  {:>3}  {:>6}  {:>4}  {:>3}  {:>6}  {:>5}  {:>5}  {:>6}  {:>7}  {}",
        "model", "n", "solved", "regr", "not", "unsure", "rate", "met", "dur", "tokens", "e/m/h",
        mw = MODEL_COL + 1
    )];
    for s in stats {
        out.push(format!(
            "{:<mw$}  {:>3}  {:>6}  {:>4}  {:>3}  {:>6}  {:>5}  {:>5}  {:>6}  {:>7}  {}/{}/{}",
            clip_chars(&s.label, MODEL_COL),
            s.count,
            s.solved,
            s.with_regressions,
            s.not_solved,
            s.unsure,
            fmt_pct(s.solved_rate()),
            fmt_pct(s.met_rate()),
            s.avg_duration_secs.map(|d| format_duration(d.round() as u64)).unwrap_or_else(|| "-".into()),
            fmt_tokens(s.avg_tokens),
            s.easy,
            s.medium,
            s.hard,
            mw = MODEL_COL + 1
        ));
    }
    out.push(
        "n ratings; regr = solved with regressions; rate = solved ÷ (all − unsure); met = checklist items met ÷ items; \
         dur/tokens = averages; e/m/h = easy/medium/hard (actual, else prior difficulty)"
            .into(),
    );
    out
}

/// Most rows `/stats tools` shows.
pub const TOOL_STATS_LIMIT: usize = 50;

/// `/stats` usage text.
pub const STATS_USAGE: &str = "usage: /stats tools [--all] [filter]";

/// A parsed `/stats` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatsCmd {
    /// `/stats tools [--all] [filter]`: the tool duration baseline.
    /// `all` lists every repo; `filter` keeps classes containing it.
    Tools { all: bool, filter: Option<String> },
    /// Anything else: the message to show.
    Usage(String),
}

/// Parse the arguments after `/stats`.
pub fn parse_stats_args(arg: &str) -> StatsCmd {
    let mut words = arg.split_whitespace();
    match words.next() {
        Some("tools") => {
            let mut all = false;
            let mut filter: Option<String> = None;
            for w in words {
                if w == "--all" {
                    all = true;
                } else if w.starts_with("--") {
                    return StatsCmd::Usage(format!("stats: unknown option `{w}`\n{STATS_USAGE}"));
                } else if filter.is_some() {
                    return StatsCmd::Usage(format!("stats: one filter word only\n{STATS_USAGE}"));
                } else {
                    filter = Some(w.to_string());
                }
            }
            StatsCmd::Tools { all, filter }
        }
        None => StatsCmd::Usage(STATS_USAGE.into()),
        Some(other) => StatsCmd::Usage(format!("stats: unknown subcommand `{other}`\n{STATS_USAGE}")),
    }
}

/// `/stats tools` table. `repo` is the current repo (`None` with `--all`,
/// which adds a repo column); `filter` only phrases the empty-data hint.
pub fn format_tool_stats(rows: &[ToolDurationRow], repo: Option<&str>, filter: Option<&str>) -> Vec<String> {
    use crate::mode::agents_strip::display_safe;
    let duration = |ms| if ms < 1000 { format!("{ms}ms") } else { crate::watchdog::format_hms(ms) };
    if rows.is_empty() {
        let scope = match repo {
            Some(r) => format!(" for repo `{}`", display_safe(r)),
            None => String::new(),
        };
        let what = match filter {
            Some(f) => format!("no tool calls matching `{}` recorded yet{scope}", display_safe(f)),
            None => format!("no tool calls recorded yet{scope}"),
        };
        let hint = if repo.is_some() { " (try /stats tools --all)" } else { "" };
        return vec![format!(
            "{what}{hint}; durations of successful agent tool calls are collected while background agents run"
        )];
    }
    const TOOL_COL: usize = 14;
    const CLASS_COL: usize = 28;
    const REPO_COL: usize = 20;
    let repo_w = rows.iter().map(|r| r.repo.chars().count()).max().unwrap_or(4).clamp(4, REPO_COL);
    let tool_w = rows.iter().map(|r| r.tool.chars().count()).max().unwrap_or(4).clamp(4, TOOL_COL);
    let class_w = rows.iter().map(|r| r.class.chars().count()).max().unwrap_or(5).clamp(5, CLASS_COL);
    let line = |repo_cell: Option<String>, cells: [String; 6]| {
        let lead = repo_cell.map(|r| format!("{r:<repo_w$}  ")).unwrap_or_default();
        format!(
            "{lead}{:<tool_w$}  {:<class_w$}  {:>6}  {:>7}  {:>7}  {:>7}",
            cells[0], cells[1], cells[2], cells[3], cells[4], cells[5]
        )
    };
    let all = repo.is_none();
    let header = ["tool", "class", "calls", "avg", "max", "last"].map(String::from);
    let mut out = vec![line(all.then(|| "repo".to_string()), header)];
    for r in rows {
        out.push(line(
            all.then(|| clip_chars(&display_safe(&r.repo), REPO_COL - 1)),
            [
                clip_chars(&display_safe(&r.tool), TOOL_COL - 1),
                clip_chars(&display_safe(&r.class), CLASS_COL - 1),
                r.calls.to_string(),
                duration(r.avg_ms.max(0.0).round() as u64),
                duration(r.max_ms),
                duration(r.last_ms),
            ],
        ));
    }
    let scope = repo.map_or_else(|| "all repos".to_string(), |r| format!("repo `{}`", display_safe(r)));
    out.push(format!(
        "{scope}; successful calls only, by total time; avg = moving average (recent calls weigh more); \
         last = most recent call; at most {TOOL_STATS_LIMIT} rows"
    ));
    out
}

/// Run `/stats tools`: `repo` is the current repo's name (ignored with
/// `--all`). Reads the store only if it exists; never creates it.
pub fn tool_stats_lines(repo: &str, all: bool, filter: Option<&str>) -> Vec<String> {
    let scope = (!all).then_some(repo);
    let rows = match db_path() {
        Some(p) if p.exists() => match Store::open(&p).and_then(|s| s.tool_durations(scope, filter, TOOL_STATS_LIMIT)) {
            Ok(rows) => rows,
            Err(e) => return vec![format!("stats: {e}")],
        },
        Some(_) => Vec::new(),
        None => return vec!["stats: cannot resolve NANOPI_HOME".into()],
    };
    format_tool_stats(&rows, scope, filter)
}

/// Keep ratings created on or after `since` (`YYYY-MM-DD`, compared with the
/// date part of the RFC 3339 `created_at`).
pub fn filter_since(rows: Vec<Rating>, since: &str) -> Vec<Rating> {
    rows.into_iter().filter(|r| r.created_at.get(..10).is_some_and(|d| d >= since)).collect()
}

// ─────────────────────────────────────────────────────────────────────
// Reviews (the background review pipeline, `crate::review_pipeline`)
// ─────────────────────────────────────────────────────────────────────

/// End states that rule out `solved` (the worker did not finish its run).
const UNFINISHED_STATES: &[&str] = &["failed", "interrupted", "limit_reached", "stopped"];

/// A parsed review (the reviewer agent's JSON block).
#[derive(Debug, Clone, PartialEq)]
pub struct Review {
    pub checklist: Vec<ChecklistItem>,
    pub verdict: Verdict,
    pub rationale: String,
    pub difficulty_actual: Option<Difficulty>,
}

impl Review {
    /// Check the review on its own and against how the agent ended.
    /// Messages are written for the model to fix its call and retry.
    pub fn validate(&self, facts: &AgentFacts) -> Result<(), String> {
        if self.checklist.is_empty() {
            return Err("`checklist` is empty: list each requirement of the dispatched task (from its brief) \
                with status met | partial | unmet | unverified and the evidence you checked"
                .into());
        }
        for (i, item) in self.checklist.iter().enumerate() {
            if item.requirement.trim().is_empty() {
                return Err(format!("checklist item {} has no `requirement`", i + 1));
            }
            if item.evidence.trim().is_empty() {
                return Err(format!(
                    "checklist item {} (\"{}\") has no `evidence`: say what you read, inspected or ran to judge it \
                     (for an item you could not check, use status `unverified` and say why)",
                    i + 1,
                    clip_chars(&item.requirement, 60)
                ));
            }
        }
        if self.rationale.trim().is_empty() {
            return Err("`rationale` is empty: give one to three sentences explaining the verdict".into());
        }
        if self.verdict == Verdict::Solved {
            if let Some(item) = self.checklist.iter().find(|i| i.status == ItemStatus::Unmet) {
                return Err(format!(
                    "verdict `solved` contradicts the unmet item \"{}\": use `not_solved` or \
                     `solved_with_regressions`, or correct the item's status",
                    clip_chars(&item.requirement, 60)
                ));
            }
            if let Some(state) = facts.end_state.as_deref().filter(|s| UNFINISHED_STATES.contains(s)) {
                return Err(format!(
                    "agent {} ended `{state}`, so it cannot be rated `solved`: use `not_solved`, \
                     `solved_with_regressions` or `unsure`",
                    facts.agent_id
                ));
            }
        }
        Ok(())
    }
}

impl Review {
    /// Parse the review object (`checklist`, `verdict`, `rationale`,
    /// optional `difficulty_actual`). Messages say what to fix.
    pub fn from_json(v: &serde_json::Value) -> Result<Self, String> {
        use serde_json::Value;
        let items = match v.get("checklist") {
            Some(Value::Array(a)) => a,
            Some(_) => return Err("`checklist` must be an array of {requirement, status, evidence}".into()),
            None => return Err("`checklist` is required: list each requirement of the task with its status and evidence".into()),
        };
        let mut checklist = Vec::with_capacity(items.len());
        for (i, it) in items.iter().enumerate() {
            let field = |k: &str| it.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
            let status_raw = field("status");
            let status = ItemStatus::parse(&status_raw).ok_or_else(|| {
                format!("checklist item {}: `status` must be met | partial | unmet | unverified (got `{status_raw}`)", i + 1)
            })?;
            checklist.push(ChecklistItem { requirement: field("requirement"), status, evidence: field("evidence") });
        }
        let verdict_raw = v.get("verdict").and_then(Value::as_str).unwrap_or("");
        let verdict = Verdict::ALL
            .into_iter()
            .find(|x| x.as_str() == verdict_raw.trim())
            .ok_or_else(|| format!("`verdict` must be solved | solved_with_regressions | not_solved | unsure (got `{verdict_raw}`)"))?;
        let rationale = v.get("rationale").and_then(Value::as_str).unwrap_or("").trim().to_string();
        let difficulty_actual = match v.get("difficulty_actual").and_then(Value::as_str).map(str::trim) {
            None | Some("") => None,
            Some(d) => Some(Difficulty::parse(d).ok_or_else(|| format!("`difficulty_actual` must be easy | medium | hard (got `{d}`)"))?),
        };
        Ok(Review { checklist, verdict, rationale, difficulty_actual })
    }

    /// Parse the reviewer's reply: the LAST fenced ```json block holding
    /// an object (else the last fenced block, else the whole reply).
    pub fn from_reply(text: &str) -> Result<Self, String> {
        let mut blocks: Vec<(bool, &str)> = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find("```") {
            let after = &rest[start + 3..];
            let (lang, body_start) = match after.find('\n') {
                Some(nl) => (after[..nl].trim(), nl + 1),
                None => break,
            };
            let body = &after[body_start..];
            let Some(end) = body.find("```") else { break };
            blocks.push((lang.eq_ignore_ascii_case("json"), &body[..end]));
            rest = &body[end + 3..];
        }
        let candidate = blocks
            .iter()
            .rev()
            .find(|(json, _)| *json)
            .or_else(|| blocks.last())
            .map(|(_, b)| *b)
            .unwrap_or(text);
        let v: serde_json::Value = serde_json::from_str(candidate.trim())
            .map_err(|e| format!("review output is not a JSON object: {e}"))?;
        if !v.is_object() {
            return Err("review output is not a JSON object".into());
        }
        Self::from_json(&v)
    }
}

/// What [`record_review`] did.
#[derive(Debug, Clone, PartialEq)]
pub enum Recorded {
    Inserted(Rating),
    Revised(Rating),
}

/// Store a review of `facts` by `rater` (`reviewer:<model>` for the
/// background pipeline): a new row, or — when the agent was rated before —
/// a revision of that row (history kept).
pub fn record_review(store: &mut Store, facts: &AgentFacts, review: &Review, rater: &str, session_id: Option<String>) -> Result<Recorded, String> {
    review.validate(facts)?;
    let checklist = serde_json::to_string(&review.checklist).map_err(|e| e.to_string())?;
    let difficulty_post = review.difficulty_actual.map(|d| d.as_str().to_string());
    if let Some(old) = store.for_archive(&facts.archive_dir)? {
        let update = Update {
            verdict: review.verdict,
            rater: rater.into(),
            rationale: Some(review.rationale.trim().to_string()),
            checklist: Some(checklist),
            difficulty_post,
        };
        return store.apply_update(&old, update).map(Recorded::Revised);
    }
    let mut row = Rating::new(facts, review.verdict, rater);
    row.session_id = session_id;
    row.rationale = Some(review.rationale.trim().to_string());
    row.checklist = Some(checklist);
    row.difficulty_post = difficulty_post;
    let id = store.insert(&row)?;
    store.get(id)?.map(Recorded::Inserted).ok_or_else(|| "rating vanished".into())
}

/// Queue one decision write. Best effort and off the dispatch path: jobs run
/// in submission order on one background thread, each with a short busy
/// timeout. Failures are silent unless `NANOPI_DEBUG` is set, and never surface
/// to callers.
/// Test builds run the job inline, and only when a temp `$NANOPI_HOME` is set,
/// so unit tests never touch the real ratings database.
/// Nothing is queued while the feedback switch is off ([`enabled`]).
pub fn submit_write(job: impl FnOnce(&Store) -> Result<(), String> + Send + 'static) {
    if !enabled() {
        return;
    }
    fn run(job: impl FnOnce(&Store) -> Result<(), String>) {
        let Some(path) = db_path() else { return };
        let result = Store::open_with_timeout(&path, EVENT_BUSY_TIMEOUT).and_then(|s| job(&s));
        if let Err(e) = result {
            // Opt-in only: a failed record must never print during normal use.
            if std::env::var_os("NANOPI_DEBUG").is_some() {
                crate::note!("nanopi: debug: decision record skipped: {e}");
            }
        }
    }
    if cfg!(test) {
        if crate::paths::base_override().is_some() {
            run(job);
        }
        return;
    }
    type Job = Box<dyn FnOnce() + Send>;
    static WRITER: std::sync::OnceLock<Option<std::sync::Mutex<std::sync::mpsc::Sender<Job>>>> = std::sync::OnceLock::new();
    let writer = WRITER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("decision-writer".into())
            .spawn(move || for j in rx { j() })
            .ok()
            .map(|_| std::sync::Mutex::new(tx))
    });
    let job: Job = Box::new(move || run(job));
    match writer {
        Some(tx) => {
            if let Ok(tx) = tx.lock() {
                let _ = tx.send(job);
            }
        }
        None => job(),
    }
}

/// Queue a finished agent for a background review. No-op (and no DB
/// created) while feedback is off. Errors are returned for tests; callers
/// on the finish path ignore them.
pub fn enqueue_review(archive_dir: &Path, agent_id: &str) -> Result<bool, String> {
    if !enabled() {
        return Ok(false);
    }
    Store::open_with_timeout(&db_path().ok_or("cannot resolve NANOPI_HOME")?, EVENT_BUSY_TIMEOUT)?
        .enqueue_review(archive_dir, agent_id)
}

/// See [`Store::next_pending`]; `None` without a store.
pub fn next_pending() -> Result<Option<QueueRow>, String> {
    match db_path() {
        Some(p) if p.exists() => Store::open(&p)?.next_pending(),
        _ => Ok(None),
    }
}

/// See [`Store::mark`].
pub fn mark(archive_dir: &Path, state: QueueState, last_error: Option<&str>) -> Result<(), String> {
    Store::open_default()?.mark(archive_dir, state, last_error)
}

/// Queue counts, without creating the store when missing.
pub fn queue_counts() -> Result<QueueCounts, String> {
    match db_path() {
        Some(p) if p.exists() => Store::open(&p)?.queue_counts(),
        _ => Ok(QueueCounts::default()),
    }
}

fn now_rfc3339() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

/// Legacy rater of rows written by the retired `review_agent` tool.
pub const RATER_ORCHESTRATOR: &str = "orchestrator";
pub const RATER_USER: &str = "user";
/// Prefix of the background reviewer's rater: `reviewer:<model label>`.
pub const RATER_REVIEWER_PREFIX: &str = "reviewer:";

/// `reviewer:<canonical model label>` (just `reviewer` without a model).
pub fn reviewer_rater(model: Option<&str>) -> String {
    match canonical_model_label(model) {
        Some(m) => format!("{RATER_REVIEWER_PREFIX}{m}"),
        None => "reviewer".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(dir: &Path) -> AgentFacts {
        AgentFacts {
            agent_id: "a3".into(),
            archive_dir: dir.to_path_buf(),
            task_description: "fix the login bug".into(),
            account: Some("acme".into()),
            model: Some("secret-model-9".into()),
            difficulty_prior: Some(Difficulty::Medium),
            duration_secs: Some(600),
            turns: Some(35),
            ..Default::default()
        }
    }

    #[test]
    fn store_crud_revise_recent() {
        let _home = crate::TempNanopiHome::new();
        let archive = tempfile::tempdir().unwrap();
        let mut s = Store::open_default().unwrap();
        let path = db_path().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }
        let mut r = Rating::new(&facts(archive.path()), Verdict::Solved, "user");
        r.language = Some("zh".into());
        let id = s.insert(&r).unwrap();
        let got = s.get(id).unwrap().unwrap();
        assert_eq!(got.verdict, "solved");
        assert_eq!(got.difficulty_prior.as_deref(), Some("medium"));
        assert_eq!(got.model.as_deref(), Some("secret-model-9"));
        assert!(archive.path().join("rating.json").exists());

        let r2 = Rating::new(&AgentFacts { agent_id: "a4".into(), ..facts(archive.path()) }, Verdict::Unsure, "reviewer:x/y");
        let id2 = s.insert(&r2).unwrap();
        let recent = s.recent(10).unwrap();
        assert_eq!(recent.iter().map(|r| r.id).collect::<Vec<_>>(), vec![id2, id]);
        assert_eq!(s.recent(1).unwrap().len(), 1);

        let rev = s.revise("a3", Verdict::NotSolved, Some("tests still fail"), "user").unwrap();
        assert_eq!(rev.id, id);
        assert_eq!(rev.verdict, "not_solved");
        assert_eq!(rev.revised_count, 1);
        assert_eq!(rev.rationale.as_deref(), Some("tests still fail"));
        let rev = s.revise(&id.to_string(), Verdict::SolvedWithRegressions, None, "user").unwrap();
        assert_eq!(rev.revised_count, 2);
        let hist = s.revisions(id).unwrap();
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0].old_verdict, "solved");
        assert_eq!(hist[1].old_verdict, "not_solved");
        let side: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(archive.path().join("rating.json")).unwrap()).unwrap();
        assert_eq!(side["rating"]["verdict"], "solved_with_regressions");
        assert_eq!(side["revisions"].as_array().unwrap().len(), 2);
        assert!(s.revise("a99", Verdict::Solved, None, "user").is_err());
        assert!(s.for_archive(archive.path()).unwrap().is_some());

        // Reopen: migration is idempotent and the data persists.
        drop(s);
        let s = Store::open_default().unwrap();
        assert_eq!(s.all().unwrap().len(), 2);
        let v: i64 = s.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }

    #[test]
    fn invalid_verdict_rejected_by_schema() {
        let _home = crate::TempNanopiHome::new();
        let s = Store::open_default().unwrap();
        let mut r = Rating::new(&facts(Path::new("/nonexistent")), Verdict::Solved, "user");
        r.verdict = "great".into();
        assert!(s.insert(&r).is_err());
    }

    #[test]
    fn facts_from_archive_dir() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("brief.md"),
            "---\nid: a7\nrole: x\nmodel: m1\ntools: (all)\nstate: done\nstarted: 2026-12-05T16:00:00+08:00\nparent: r\nlabel: tidy imports\naccount: acc\nroute_source: default\ndifficulty: hard\nworktree_outcome: merged\n---\n\n# Brief\n\n## Task\n\nDo the thing\nsecond line\n\n## Role\n\nr\n",
        )
        .unwrap();
        std::fs::write(d.path().join("report.md"), "---\nid: a7\nstate: done\nended: 2026-12-05T16:05:00+08:00\nturns: 12\ntokens: 3456\n---\n\n# Report\n").unwrap();
        let f = AgentFacts::from_dir(d.path()).unwrap();
        assert_eq!(f.agent_id, "a7");
        assert_eq!(f.task_description, "tidy imports");
        assert_eq!(f.model.as_deref(), Some("m1"));
        assert_eq!(f.account.as_deref(), Some("acc"));
        assert_eq!(f.difficulty_prior, Some(Difficulty::Hard));
        assert_eq!(f.duration_secs, Some(300));
        assert_eq!((f.turns, f.tokens), (Some(12), Some(3456)));
        assert_eq!(f.end_state.as_deref(), Some("done"));
        assert_eq!(f.worktree_outcome.as_deref(), Some("merged"));
        assert_eq!(f.brief_sha256.as_deref(), Some(sha256_hex("Do the thing\nsecond line").as_str()));
        std::fs::write(d.path().join("worker-timings.json"), "{\"execution_ms\":906634}").unwrap();
        assert_eq!(AgentFacts::from_dir(d.path()).unwrap().duration_secs, Some(906));
    }

    /// A store created by the v1 schema (as shipped in 34f9b49) with a
    /// rating and a revision migrates to v2 in place: old rows still
    /// read, gain a NULL checklist, and new reviews can be recorded.
    #[test]
    fn migrates_v1_store() {
        let _home = crate::TempNanopiHome::new();
        let path = db_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE ratings (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                    session_id TEXT, agent_id TEXT NOT NULL, archive_dir TEXT NOT NULL, task_description TEXT NOT NULL,
                    brief_sha256 TEXT, account TEXT, model TEXT, route_source TEXT, route_reason TEXT,
                    difficulty_prior TEXT CHECK (difficulty_prior IN ('easy','medium','hard')),
                    difficulty_post TEXT CHECK (difficulty_post IN ('easy','medium','hard')),
                    duration_secs INTEGER, turns INTEGER, tokens INTEGER, end_state TEXT, worktree_outcome TEXT,
                    verdict TEXT NOT NULL CHECK (verdict IN ('solved','solved_with_regressions','not_solved','unsure')),
                    rater TEXT NOT NULL, rationale TEXT, language TEXT, revised_count INTEGER NOT NULL DEFAULT 0);
                 CREATE INDEX ratings_agent ON ratings(agent_id);
                 CREATE INDEX ratings_archive ON ratings(archive_dir);
                 CREATE TABLE revisions (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, rating_id INTEGER NOT NULL REFERENCES ratings(id),
                    revised_at TEXT NOT NULL, old_verdict TEXT NOT NULL, old_rater TEXT NOT NULL, old_rationale TEXT,
                    new_verdict TEXT NOT NULL, new_rater TEXT NOT NULL, new_rationale TEXT);
                 INSERT INTO ratings (created_at, updated_at, agent_id, archive_dir, task_description, verdict, rater,
                    revised_count, duration_secs)
                    VALUES ('2026-12-05T10:00:00+08:00','2026-12-05T10:00:00+08:00','a1','/old/a1','old task','solved',
                    'user',1,300);
                 INSERT INTO revisions (rating_id, revised_at, old_verdict, old_rater, new_verdict, new_rater)
                    VALUES (1,'2026-12-05T10:01:00+08:00','unsure','reviewer:x/y','solved','user');
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let mut s = Store::open_default().unwrap();
        let v: i64 = s.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        let old = s.get(1).unwrap().unwrap();
        assert_eq!((old.agent_id.as_str(), old.verdict.as_str(), old.checklist.as_deref()), ("a1", "solved", None));
        let hist = s.revisions(1).unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].old_checklist, None);
        assert!(format_recent(&s.recent(5).unwrap()).iter().any(|l| l.contains("old task")));
        // Old rows can still be revised; new reviews land alongside.
        s.revise("a1", Verdict::NotSolved, Some("regressed later"), RATER_USER).unwrap();
        let archive = tempfile::tempdir().unwrap();
        let review = Review {
            checklist: vec![item("x", ItemStatus::Met)],
            verdict: Verdict::Solved,
            rationale: "ok".into(),
            difficulty_actual: None,
        };
        assert!(matches!(record_review(&mut s, &facts(archive.path()), &review, RATER_ORCHESTRATOR, None).unwrap(), Recorded::Inserted(_)));
        drop(s);
        // Idempotent on reopen.
        let s = Store::open_default().unwrap();
        assert_eq!(s.all().unwrap().len(), 2);
    }

    #[test]
    fn newer_schema_is_refused() {
        let _home = crate::TempNanopiHome::new();
        let path = db_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        Connection::open(&path).unwrap().execute_batch("PRAGMA user_version = 99").unwrap();
        assert!(Store::open_default().err().unwrap().contains("newer"));
    }

    fn item(req: &str, status: ItemStatus) -> ChecklistItem {
        ChecklistItem { requirement: req.into(), status, evidence: format!("checked {req}") }
    }

    fn review(verdict: Verdict, items: Vec<ChecklistItem>) -> Review {
        Review { checklist: items, verdict, rationale: "because".into(), difficulty_actual: Some(Difficulty::Hard) }
    }

    #[test]
    fn review_validation() {
        let f = AgentFacts { end_state: Some("done".into()), ..facts(Path::new("/x")) };
        assert!(review(Verdict::Solved, vec![item("a", ItemStatus::Met), item("b", ItemStatus::Unverified)]).validate(&f).is_ok());
        let e = review(Verdict::Solved, vec![]).validate(&f).unwrap_err();
        assert!(e.contains("`checklist` is empty"), "{e}");
        let e = review(Verdict::Solved, vec![item("a", ItemStatus::Met), item("tests pass", ItemStatus::Unmet)])
            .validate(&f)
            .unwrap_err();
        assert!(e.contains("contradicts the unmet item") && e.contains("tests pass"), "{e}");
        assert!(review(Verdict::NotSolved, vec![item("a", ItemStatus::Unmet)]).validate(&f).is_ok());
        let mut no_ev = review(Verdict::NotSolved, vec![item("a", ItemStatus::Met)]);
        no_ev.checklist[0].evidence = "  ".into();
        assert!(no_ev.validate(&f).unwrap_err().contains("has no `evidence`"));
        let mut no_rat = review(Verdict::NotSolved, vec![item("a", ItemStatus::Met)]);
        no_rat.rationale = String::new();
        assert!(no_rat.validate(&f).unwrap_err().contains("`rationale` is empty"));
        for state in ["failed", "interrupted", "limit_reached", "stopped"] {
            let f = AgentFacts { end_state: Some(state.into()), ..f.clone() };
            let e = review(Verdict::Solved, vec![item("a", ItemStatus::Met)]).validate(&f).unwrap_err();
            assert!(e.contains("cannot be rated `solved`") && e.contains(state), "{e}");
            assert!(review(Verdict::NotSolved, vec![item("a", ItemStatus::Met)]).validate(&f).is_ok());
        }
    }

    #[test]
    fn re_review_revises_with_history() {
        let _home = crate::TempNanopiHome::new();
        let archive = tempfile::tempdir().unwrap();
        let mut s = Store::open_default().unwrap();
        let f = AgentFacts { end_state: Some("done".into()), ..facts(archive.path()) };
        let first = review(Verdict::NotSolved, vec![item("a", ItemStatus::Met), item("b", ItemStatus::Unmet)]);
        let Recorded::Inserted(r) = record_review(&mut s, &f, &first, RATER_ORCHESTRATOR, Some("sess".into())).unwrap() else { panic!() };
        assert_eq!(r.rater, "orchestrator");
        assert_eq!(r.difficulty_post.as_deref(), Some("hard"));
        assert_eq!(checklist_counts(r.checklist.as_deref()), Some((1, 2)));
        let second = review(Verdict::Solved, vec![item("a", ItemStatus::Met), item("b", ItemStatus::Met)]);
        let Recorded::Revised(r2) = record_review(&mut s, &f, &second, RATER_ORCHESTRATOR, None).unwrap() else { panic!() };
        assert_eq!(r2.id, r.id);
        assert_eq!((r2.verdict.as_str(), r2.revised_count), ("solved", 1));
        assert_eq!(s.all().unwrap().len(), 1, "a re-review must not duplicate");
        let hist = s.revisions(r.id).unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].old_verdict, "not_solved");
        assert_eq!(checklist_counts(hist[0].old_checklist.as_deref()), Some((1, 2)));
        assert_eq!(checklist_counts(hist[0].new_checklist.as_deref()), Some((2, 2)));
        // A user correction keeps the checklist and becomes rater `user`.
        let r3 = s.revise(&r.id.to_string(), Verdict::SolvedWithRegressions, Some("broke X later"), RATER_USER).unwrap();
        assert_eq!(r3.rater, "user");
        assert_eq!(checklist_counts(r3.checklist.as_deref()), Some((2, 2)));
        let side: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(archive.path().join("rating.json")).unwrap()).unwrap();
        assert_eq!(side["rating"]["verdict"], "solved_with_regressions");
        assert_eq!(side["checklist"][1]["status"], "met");
        assert_eq!(side["revisions"].as_array().unwrap().len(), 2);
        // Invalid reviews store nothing.
        let bad = review(Verdict::Solved, vec![item("a", ItemStatus::Unmet)]);
        assert!(record_review(&mut s, &f, &bad, RATER_ORCHESTRATOR, None).is_err());
        assert_eq!(s.revisions(r.id).unwrap().len(), 2);
    }

    #[test]
    fn recent_table_shows_the_model_and_never_the_agent_id() {
        let rows = vec![
            Rating { checklist: Some(serde_json::to_string(&[item("a", ItemStatus::Met), item("b", ItemStatus::Partial)]).unwrap()), ..Rating::new(&facts(Path::new("/x")), Verdict::Unsure, RATER_ORCHESTRATOR) },
            Rating::new(&facts(Path::new("/y")), Verdict::Solved, "reviewer:acme/secret-model-9"),
        ];
        let out = format_recent(&rows).join("\n");
        assert!(out.contains("1/2") && out.contains("orchestrator") && out.contains("reviewer"), "{out}");
        assert!(out.contains("secret-model-9"), "{out}");
        assert!(!out.contains("acme"), "account is never displayed: {out}");
        assert!(!out.contains("a3") && !out.contains("agent"), "agent id must not be shown: {out}");
        assert!(!out.contains("reviewer:"), "{out}");
    }

    #[test]
    fn recent_table_model_column_clips_and_falls_back() {
        let long = AgentFacts {
            account: Some("office".into()),
            model: Some("anthropic/claude-haiku-5-5-with-a-very-long-suffix".into()),
            ..facts(Path::new("/x"))
        };
        let unknown = AgentFacts { account: None, model: None, ..facts(Path::new("/y")) };
        let office = AgentFacts { account: Some("office".into()), model: Some("anthropic/claude-haiku-5-5".into()), ..facts(Path::new("/z")) };
        let rows = vec![
            Rating { id: 3, ..Rating::new(&long, Verdict::Solved, RATER_ORCHESTRATOR) },
            Rating { id: 2, ..Rating::new(&unknown, Verdict::Solved, RATER_ORCHESTRATOR) },
            Rating { id: 1, created_at: "2026-12-06T15:02:14+08:00".into(), ..Rating::new(&office, Verdict::NotSolved, RATER_USER) },
        ];
        let out = format_recent(&rows);
        assert!(out[0].contains("model") && !out[0].contains("agent"), "{}", out[0]);
        assert!(out[1].contains("claude-haiku-5-5-with-a-very…"), "{}", out[1]);
        assert!(!out[1].contains("long-suffix") && !out[1].contains("office") && !out[1].contains("anthropic"), "{}", out[1]);
        let cols = |l: &str| l.split("  ").filter(|c| !c.trim().is_empty()).map(|c| c.trim().to_string()).collect::<Vec<_>>();
        assert_eq!(cols(&out[2])[2], "-", "{}", out[2]);
        assert!(out[3].contains("claude-haiku-5-5  ") && !out[3].contains("office") && !out[3].contains("anthropic"), "{}", out[3]);
        // Columns line up: the task column starts at the same offset on every line.
        let col = |l: &str, needle: &str| l.chars().take_while(|_| true).collect::<Vec<_>>().windows(needle.chars().count())
            .position(|w| w.iter().collect::<String>() == needle);
        let at = col(&out[0], "task");
        assert!(at.is_some());
        for line in &out[1..] {
            assert_eq!(col(line, "fix the login bug"), at, "task column is aligned: {line}");
        }
        println!("{}", out.join("\n"));
    }

    #[test]
    fn model_label_rule() {
        let l = |m: Option<&str>| canonical_model_label(m);
        // Last path segment, whatever the prefixes.
        for m in ["anthropic/claude-haiku-5-5", "office/anthropic/claude-haiku-5-5", "claude-haiku-5-5", " claude-haiku-5-5/ ", "a//claude-haiku-5-5/"] {
            assert_eq!(l(Some(m)).as_deref(), Some("claude-haiku-5-5"), "{m}");
        }
        assert_eq!(l(Some("meta-llama/Llama-3.3-70B")).as_deref(), Some("Llama-3.3-70B"));
        // Nothing to group on.
        for m in [None, Some(""), Some("  "), Some("/"), Some("(inherit)")] {
            assert_eq!(l(m), None, "{m:?}");
        }
    }

    fn rated(account: Option<&str>, model: Option<&str>, verdict: Verdict) -> Rating {
        let f = AgentFacts {
            account: account.map(Into::into),
            model: model.map(Into::into),
            difficulty_prior: None,
            duration_secs: None,
            turns: None,
            ..facts(Path::new("/x"))
        };
        Rating::new(&f, verdict, RATER_ORCHESTRATOR)
    }

    fn with_checklist(mut r: Rating, met: usize, total: usize) -> Rating {
        let items: Vec<_> = (0..total).map(|i| item("r", if i < met { ItemStatus::Met } else { ItemStatus::Unmet })).collect();
        r.checklist = Some(serde_json::to_string(&items).unwrap());
        r
    }

    #[test]
    fn model_summary_aggregates_per_model() {
        let (a, b) = (Some("office"), Some("haiku"));
        let mut rows = vec![
            Rating { duration_secs: Some(60), tokens: Some(1000), difficulty_prior: Some("easy".into()), ..with_checklist(rated(a, b, Verdict::Solved), 4, 4) },
            Rating {
                duration_secs: Some(180),
                tokens: Some(3000),
                difficulty_prior: Some("easy".into()),
                difficulty_post: Some("hard".into()),
                ..with_checklist(rated(a, b, Verdict::SolvedWithRegressions), 3, 4)
            },
            Rating { difficulty_prior: Some("medium".into()), ..with_checklist(rated(a, b, Verdict::NotSolved), 0, 2) },
            rated(a, b, Verdict::Unsure),
        ];
        // Old rows stored `provider/model` or the account-prefixed form; they group with the new bare form.
        rows.push(rated(Some("lab"), Some("deep/haiku"), Verdict::Solved));
        rows.push(rated(None, Some("office/anthropic/haiku"), Verdict::NotSolved));
        // Legacy rows: no account, bare model; and rows without a model at all.
        rows.push(Rating { duration_secs: Some(30), ..rated(None, Some("gpt-5"), Verdict::Solved) });
        rows.push(rated(Some(""), Some("gpt-5"), Verdict::Unsure));
        rows.push(rated(None, None, Verdict::Unsure));
        rows.push(Rating { verdict: "bogus".into(), ..rated(None, None, Verdict::Solved) });

        let stats = model_summary(&rows);
        assert_eq!(stats.iter().map(|s| (s.label.as_str(), s.count)).collect::<Vec<_>>(), vec![
            ("haiku", 6),
            ("(unknown)", 2),
            ("gpt-5", 2),
        ], "count desc, then label");
        let h = &stats[0];
        assert_eq!(h.count, 6, "old provider/model rows and new rows land in one group");
        assert_eq!((h.solved, h.with_regressions, h.not_solved, h.unsure), (2, 1, 2, 1));
        assert_eq!(h.solved_rate(), Some(0.4), "unsure is excluded from the denominator");
        assert_eq!((h.items_met, h.items_total, h.rows_with_checklist), (7, 10, 3));
        assert_eq!(h.met_rate(), Some(0.7));
        assert_eq!(h.avg_duration_secs, Some(120.0), "rows without a duration are not averaged");
        assert_eq!(h.avg_tokens, Some(2000.0));
        assert_eq!((h.easy, h.medium, h.hard), (1, 1, 1), "post wins over prior; rows with neither are not bucketed");

        let g = stats.iter().find(|s| s.label == "gpt-5").unwrap();
        assert_eq!((g.solved, g.unsure), (1, 1));
        assert_eq!(g.solved_rate(), Some(1.0));
        assert_eq!(g.met_rate(), None);
        assert_eq!(g.avg_duration_secs, Some(30.0));
        assert_eq!(g.avg_tokens, None);

        let u = stats.iter().find(|s| s.label == UNKNOWN_MODEL).unwrap();
        assert_eq!((u.count, u.solved, u.unsure), (2, 0, 2), "an unparseable verdict counts as unsure");
    }

    #[test]
    fn model_summary_rate_is_dash_without_a_denominator() {
        let rows = vec![rated(Some("a"), Some("m"), Verdict::Unsure), rated(Some("a"), Some("m"), Verdict::Unsure)];
        let stats = model_summary(&rows);
        assert_eq!(stats[0].solved_rate(), None);
        let out = format_model_summary(&stats).join("\n");
        let line = out.lines().nth(1).unwrap();
        assert!(line.starts_with("m "), "{out}");
        let cols: Vec<&str> = line.split_whitespace().collect();
        // model n solved regr not unsure rate met dur tokens e/m/h
        assert_eq!(cols[1..], ["2", "0", "0", "0", "2", "-", "-", "-", "-", "0/0/0"], "{line}");
    }

    #[test]
    fn model_summary_empty_and_format() {
        assert!(model_summary(&[]).is_empty());
        assert_eq!(format_model_summary(&[]), vec!["no task ratings recorded yet".to_string()]);
        let rows = vec![
            Rating { duration_secs: Some(90), tokens: Some(12_500), difficulty_prior: Some("hard".into()), ..with_checklist(rated(Some("office"), Some("anthropic/claude-haiku-5-5"), Verdict::Solved), 7, 8) },
            Rating { duration_secs: Some(3720), tokens: Some(800), ..with_checklist(rated(Some("office"), Some("anthropic/claude-haiku-5-5"), Verdict::NotSolved), 1, 4) },
            Rating { difficulty_post: Some("easy".into()), ..rated(Some("lab"), Some("a-model-name-that-is-far-too-long-to-fit"), Verdict::Solved) },
        ];
        let out = format_model_summary(&model_summary(&rows));
        assert_eq!(out.len(), 4, "header, two models, legend: {out:#?}");
        assert!(out[0].starts_with("model") && out[0].contains("rate") && out[0].contains("e/m/h"));
        assert!(out[1].starts_with("claude-haiku-5-5 "), "{}", out[1]);
        assert!(out[1].contains(" 50% ") && out[1].contains(" 67% "), "{}", out[1]);
        assert!(out[1].contains(" 31m "), "{}", out[1]);
        assert!(out[1].contains("6.7k") && out[1].ends_with("0/0/1"), "{}", out[1]);
        assert!(out[2].starts_with("a-model-name-that-is-far-too…"), "{}", out[2]);
        assert!(out.iter().all(|l| !l.contains("office/") && !l.contains("anthropic/") && !l.contains("lab/")), "{out:#?}");
        assert!(out[2].contains("100%") && out[2].ends_with("1/0/0"), "{}", out[2]);
        assert!(out[3].contains("solved ÷ (all − unsure)") && out[3].contains("easy/medium/hard"), "{}", out[3]);
        println!("{}", out.join("\n"));
    }

    #[test]
    fn since_filter_uses_the_date_part() {
        let mk = |d: &str| Rating { created_at: format!("{d}T10:00:00+08:00"), ..rated(None, Some("m"), Verdict::Solved) };
        let kept = filter_since(vec![mk("2026-11-30"), mk("2026-12-01"), mk("2026-12-05")], "2026-12-01");
        assert_eq!(kept.len(), 2);
        assert!(filter_since(vec![Rating { created_at: "x".into(), ..mk("2026-12-01") }], "2026-12-01").is_empty());
    }

    #[test]
    fn facts_store_the_last_model_segment() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("brief.md"),
            "---\nid: a1\nrole: x\nmodel: anthropic/claude-haiku-5-5\ntools: (all)\nstate: done\nstarted: 2026-12-06T15:02:14+08:00\nparent: r\naccount: office\n---\n\n# Brief\n\n## Task\n\nx\n",
        )
        .unwrap();
        let f = AgentFacts::from_dir(d.path()).unwrap();
        assert_eq!(f.model_label().as_deref(), Some("claude-haiku-5-5"));
        // New ratings store the normalised model; the account stays raw.
        let r = Rating::new(&f, Verdict::Solved, RATER_ORCHESTRATOR);
        assert_eq!((r.model.as_deref(), r.account.as_deref()), (Some("claude-haiku-5-5"), Some("office")));
        assert_eq!(r.model_label(), f.model_label());
        // `(inherit)` is dropped at read time, so such a brief has no model.
        std::fs::write(d.path().join("brief.md"), "---\nid: a2\nmodel: (inherit)\naccount: office\n---\n\n## Task\n\nx\n").unwrap();
        let f = AgentFacts::from_dir(d.path()).unwrap();
        assert_eq!((f.model.as_deref(), f.model_label()), (None, None));
    }

    fn decision_row(id: &str, archive: &str) -> DecisionRow {
        DecisionRow {
            decision_id: id.into(),
            session_id: Some("sess-1".into()),
            agent_id: Some("a9".into()),
            archive_dir: Some(archive.into()),
            service_host: service_host("http://10.0.0.5:8765/v1/systemone").as_deref().map(str::to_owned),
            chosen_model: Some("office/anthropic/claude-haiku-5-5".into()),
            explore: true,
            needs_review: false,
            tier: Some("cheap".into()),
        }
    }

    fn attempt(id: &str, n: i64, model: &str) -> AttemptRow {
        AttemptRow { decision_id: id.into(), attempt_index: n, model_used: model.into(), ..Default::default() }
    }

    #[test]
    fn service_host_keeps_only_host_and_port() {
        assert_eq!(service_host("http://10.0.0.5:8765/v1").as_deref(), Some("10.0.0.5:8765"));
        assert_eq!(service_host("https://user:pw@sys.example.org/x?k=v#f").as_deref(), Some("sys.example.org"));
        assert_eq!(service_host("not a url"), None);
    }

    /// A v2 store (with a rating) is migrated to v3: the old row keeps
    /// every column and the new tables exist and are empty.
    #[test]
    fn migrates_v2_store_to_decisions_without_touching_ratings() {
        let _home = crate::TempNanopiHome::new();
        let path = db_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let mut s = Store::open(&path).unwrap();
            let archive = tempfile::tempdir().unwrap();
            record_review(&mut s, &facts(archive.path()), &Review {
                checklist: vec![item("x", ItemStatus::Met)], verdict: Verdict::Solved,
                rationale: "ok".into(), difficulty_actual: None,
            }, RATER_ORCHESTRATOR, None).unwrap();
        }
        // Simulate a genuine v2 file: drop the v3 tables and rewind the version.
        Connection::open(&path).unwrap()
            .execute_batch("DROP TABLE decision_attempts; DROP TABLE decisions; PRAGMA user_version = 2;").unwrap();
        let s = Store::open_default().unwrap();
        let v: i64 = s.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        let kept = s.all().unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!((kept[0].verdict.as_str(), kept[0].agent_id.as_str()), ("solved", "a3"));
        let n: i64 = s.conn.query_row("SELECT COUNT(*) FROM decision_attempts", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn record_attempt_and_finish_are_idempotent_on_resume() {
        let _home = crate::TempNanopiHome::new();
        let s = Store::open_default().unwrap();
        s.record_decision(&decision_row("dec-1", "/runs/a9")).unwrap();
        // Same decision again (resume / continue): ignored, not duplicated.
        s.record_decision(&decision_row("dec-1", "/runs/a9")).unwrap();
        s.record_attempt(&attempt("dec-1", 1, "office/anthropic/claude-haiku-5-5")).unwrap();
        // Resumed run records attempt 1 again, plus the failover to attempt 2.
        s.record_attempt(&attempt("dec-1", 1, "office/anthropic/claude-haiku-5-5")).unwrap();
        s.record_attempt(&AttemptRow { escalated_from: Some("office/x".into()), ..attempt("dec-1", 2, "office/y") }).unwrap();
        assert!(s.finish_attempt("dec-1", 2, "done", Some("merged"), Some(4200)).unwrap());
        // A later finish without verify info must not erase what is stored.
        assert!(s.finish_attempt("dec-1", 2, "done", None, None).unwrap());
        assert!(!s.finish_attempt("dec-404", 1, "done", None, None).unwrap());

        let count = |sql: &str| -> i64 { s.conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(count("SELECT COUNT(*) FROM decisions"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM decision_attempts"), 2);
        let (esc, verify, lat): (String, String, i64) = s.conn.query_row(
            "SELECT escalated_from, verify_outcome, latency_ms FROM decision_attempts WHERE attempt_index = 2",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        assert_eq!((esc.as_str(), verify.as_str(), lat), ("office/x", "merged", 4200));
        // Ratings link to decisions through archive_dir.
        s.insert(&Rating::new(&facts(Path::new("/runs/a9")), Verdict::Solved, "orchestrator")).unwrap();
        let linked: i64 = count("SELECT COUNT(*) FROM ratings r JOIN decisions d ON d.archive_dir = r.archive_dir");
        assert_eq!(linked, 1);
    }

    /// A locked database must not fail or block the caller beyond the short
    /// busy timeout: the write is skipped and dispatch carries on.
    #[test]
    fn locked_database_is_skipped_quickly_without_error() {
        let _home = crate::TempNanopiHome::new();
        let path = db_path().unwrap();
        drop(Store::open_default().unwrap());
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE;").unwrap();
        let started = std::time::Instant::now();
        let result = Store::open_with_timeout(&path, EVENT_BUSY_TIMEOUT)
            .and_then(|s| s.record_decision(&decision_row("dec-lock", "/runs/x")));
        assert!(result.is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
        blocker.execute_batch("COMMIT;").unwrap();
        // Once the lock is released the same record goes through.
        Store::open_default().unwrap().record_decision(&decision_row("dec-lock", "/runs/x")).unwrap();
    }

    /// Outcomes are recorded locally only: no HTTP client and no outcome
    /// endpoint anywhere in the crate source.
    #[test]
    fn no_outcome_http_code_in_src() {
        fn walk(dir: &Path, hits: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() { walk(&p, hits); continue; }
                if p.extension().is_none_or(|x| x != "rs") { continue; }
                let text = std::fs::read_to_string(&p).unwrap_or_default();
                for (i, line) in text.lines().enumerate() {
                    let l = line.trim_start();
                    if l.starts_with("//") { continue; }
                    // Needles are assembled so this file does not match itself.
                    let endpoint = concat!("/v1/", "outcome");
                    let field = concat!("outcome", "_url");
                    if line.contains(endpoint) || line.contains(field) {
                        hits.push(format!("{}:{}", p.display(), i + 1));
                    }
                }
            }
        }
        let mut hits = Vec::new();
        walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut hits);
        assert!(hits.is_empty(), "outcome HTTP code found: {hits:?}");
    }

    /// Env wins over the file; unknown env values are ignored; absent = on.
    #[test]
    fn switch_env_overrides_settings() {
        assert_eq!(resolve_switch(None, None), (true, SwitchSource::Default));
        assert_eq!(resolve_switch(None, Some(false)), (false, SwitchSource::Settings));
        assert_eq!(resolve_switch(Some("on"), Some(false)), (true, SwitchSource::Env));
        assert_eq!(resolve_switch(Some("0"), Some(true)), (false, SwitchSource::Env));
        assert_eq!(resolve_switch(Some("off"), None), (false, SwitchSource::Env));
        assert_eq!(resolve_switch(Some("bogus"), Some(false)), (false, SwitchSource::Settings));
        for (v, want) in [("1", Some(true)), ("OFF", Some(false)), ("on", Some(true)), ("", None), ("2", None)] {
            assert_eq!(parse_switch(v), want, "{v}");
        }
        // The file value is read live (no restart needed).
        let _home = crate::TempNanopiHome::new();
        test_switch::read_file();
        if std::env::var_os("NANOPI_FEEDBACK").is_none() {
            assert_eq!(switch_state(), (true, SwitchSource::Default));
            set_enabled(false).unwrap();
            assert_eq!(switch_state(), (false, SwitchSource::Settings));
            set_enabled(true).unwrap();
            assert_eq!(switch_state(), (true, SwitchSource::Settings));
        }
    }

    /// Off: decision writes are skipped entirely and no rating.json is written.
    #[test]
    fn switch_off_skips_decision_history_and_sidecar() {
        let _home = crate::TempNanopiHome::new();
        if std::env::var_os("NANOPI_FEEDBACK").is_some() {
            return; // the env override would mask the file switch
        }
        test_switch::read_file();
        drop(Store::open_default().unwrap());
        set_enabled(false).unwrap();
        submit_write(|s| s.record_decision(&decision_row("dec-off", "/runs/off")));
        let archive = tempfile::tempdir().unwrap();
        let s = Store::open_default().unwrap();
        s.insert(&Rating::new(&facts(archive.path()), Verdict::Solved, "user")).unwrap();
        assert!(!archive.path().join("rating.json").exists());
        let n: i64 = s.conn.query_row("SELECT COUNT(*) FROM decisions", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        // Reading still works, and turning it back on resumes recording.
        assert_eq!(ratings_count().unwrap(), 1);
        set_enabled(true).unwrap();
        submit_write(|s| s.record_decision(&decision_row("dec-on", "/runs/on")));
        let n: i64 = s.conn.query_row("SELECT COUNT(*) FROM decisions", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    /// v3 → v4: the queue table is added; ratings and decisions survive.
    #[test]
    fn migrates_v3_store_to_review_queue() {
        let _home = crate::TempNanopiHome::new();
        let path = db_path().unwrap();
        {
            let s = Store::open(&path).unwrap();
            s.insert(&Rating::new(&facts(Path::new("/runs/a1")), Verdict::Solved, RATER_USER)).unwrap();
            s.record_decision(&decision_row("dec-1", "/runs/a1")).unwrap();
        }
        Connection::open(&path).unwrap().execute_batch("DROP TABLE review_queue; PRAGMA user_version = 3;").unwrap();
        let s = Store::open_default().unwrap();
        let v: i64 = s.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        assert_eq!(s.count().unwrap(), 1);
        let n: i64 = s.conn.query_row("SELECT COUNT(*) FROM decisions", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        assert_eq!(s.queue_counts().unwrap(), QueueCounts::default());
        assert!(s.enqueue_review(Path::new("/runs/a1"), "a1").unwrap());
        // The CHECK constraint guards the state column.
        assert!(s.conn.execute("UPDATE review_queue SET state = 'bogus'", []).is_err());
    }

    fn sample(repo: &str, tool: &str, class: &str, ms: u64) -> ToolSample {
        ToolSample { repo: repo.into(), tool: tool.into(), class: class.into(), ms }
    }

    /// v4 → v5: `tool_durations` and its index exist, older data survives,
    /// and the old JSON baseline and its key (only those) are removed.
    #[test]
    fn migrates_v4_store_to_tool_durations_and_removes_the_json_baseline() {
        let _home = crate::TempNanopiHome::new();
        let path = db_path().unwrap();
        {
            let s = Store::open(&path).unwrap();
            s.insert(&Rating::new(&facts(Path::new("/runs/a1")), Verdict::Solved, RATER_USER)).unwrap();
            s.record_decision(&decision_row("dec-1", "/runs/a1")).unwrap();
            assert!(s.enqueue_review(Path::new("/runs/a1"), "a1").unwrap());
        }
        Connection::open(&path)
            .unwrap()
            .execute_batch("DROP INDEX tool_durations_class; DROP TABLE tool_durations; PRAGMA user_version = 4;")
            .unwrap();
        let cache = crate::paths::nanopi_home().unwrap().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("tool-durations.json"), "{\"v\":1}").unwrap();
        std::fs::write(cache.join("baseline.key"), [7u8; 32]).unwrap();
        std::fs::write(cache.join("other.json"), "keep").unwrap();

        let mut s = Store::open(&path).unwrap();
        let v: i64 = s.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 5);
        let has = |kind: &str, name: &str| -> i64 {
            s.conn
                .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = ?1 AND name = ?2", params![kind, name], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(has("table", "tool_durations"), 1);
        assert_eq!(has("index", "tool_durations_class"), 1);
        assert_eq!(s.count().unwrap(), 1, "ratings kept");
        let n: i64 = s.conn.query_row("SELECT COUNT(*) FROM decisions", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "decisions kept");
        assert_eq!(s.queue_counts().unwrap().pending, 1, "queue kept");
        assert!(!cache.join("tool-durations.json").exists());
        assert!(!cache.join("baseline.key").exists());
        assert!(cache.join("other.json").exists(), "only the two baseline files go");
        s.record_tool_durations(&[sample("nanopi", "bash", "cargo test", 1_000)], 1).unwrap();
        drop(s);
        // Reopening a v5 store neither migrates nor deletes again.
        std::fs::write(cache.join("baseline.key"), [1u8; 32]).unwrap();
        let s = Store::open(&path).unwrap();
        assert!(cache.join("baseline.key").exists());
        assert_eq!(s.tool_durations(None, None, 10).unwrap().len(), 1);
    }

    /// A v4 store with no old baseline files migrates without error.
    #[test]
    fn v5_migration_ignores_missing_baseline_files() {
        let _home = crate::TempNanopiHome::new();
        let path = db_path().unwrap();
        drop(Store::open(&path).unwrap());
        Connection::open(&path).unwrap().execute_batch("DROP TABLE tool_durations; PRAGMA user_version = 4;").unwrap();
        assert!(Store::open(&path).is_ok());
    }

    /// One UPSERT per call: calls + 1, total + ms, max, last, and an EMA
    /// average (the first call sets it, then avg × 0.9 + ms × 0.1).
    #[test]
    fn tool_duration_upsert_counts_totals_ema_max_and_last() {
        let _home = crate::TempNanopiHome::new();
        let mut s = Store::open_default().unwrap();
        assert_eq!(s.tool_duration("nanopi", "bash", "cargo test").unwrap(), None);
        s.record_tool_durations(&[sample("nanopi", "bash", "cargo test", 10_000)], 100).unwrap();
        let r = s.tool_duration("nanopi", "bash", "cargo test").unwrap().unwrap();
        assert_eq!((r.calls, r.total_ms, r.max_ms, r.last_ms, r.updated_at), (1, 10_000, 10_000, 10_000, 100));
        assert!((r.avg_ms - 10_000.0).abs() < 1e-9, "first call sets the average");
        s.record_tool_durations(
            &[sample("nanopi", "bash", "cargo test", 20_000), sample("nanopi", "bash", "cargo test", 5_000)],
            200,
        )
        .unwrap();
        let r = s.tool_duration("nanopi", "bash", "cargo test").unwrap().unwrap();
        assert_eq!((r.calls, r.total_ms, r.max_ms, r.last_ms, r.updated_at), (3, 35_000, 20_000, 5_000, 200));
        // 10000 → 10000×0.9 + 20000×0.1 = 11000 → 11000×0.9 + 5000×0.1 = 10400.
        assert!((r.avg_ms - 10_400.0).abs() < 1e-6, "{}", r.avg_ms);
        // Other keys are separate rows.
        s.record_tool_durations(&[sample("other", "bash", "cargo test", 1), sample("nanopi", "read", "read", 2)], 300).unwrap();
        assert_eq!(s.tool_duration("nanopi", "bash", "cargo test").unwrap().unwrap().calls, 3);
        assert_eq!(s.tool_durations(None, None, 50).unwrap().len(), 3);
    }

    /// `/stats tools` parsing.
    #[test]
    fn stats_args_parse_tools_all_and_filter() {
        assert_eq!(parse_stats_args("tools"), StatsCmd::Tools { all: false, filter: None });
        assert_eq!(parse_stats_args(" tools --all "), StatsCmd::Tools { all: true, filter: None });
        assert_eq!(parse_stats_args("tools cargo"), StatsCmd::Tools { all: false, filter: Some("cargo".into()) });
        assert_eq!(parse_stats_args("tools --all test"), StatsCmd::Tools { all: true, filter: Some("test".into()) });
        assert_eq!(parse_stats_args("tools test --all"), StatsCmd::Tools { all: true, filter: Some("test".into()) });
        assert!(matches!(parse_stats_args(""), StatsCmd::Usage(m) if m == STATS_USAGE));
        assert!(matches!(parse_stats_args("model-response"), StatsCmd::Usage(m) if m.contains("unknown subcommand")));
        assert!(matches!(parse_stats_args("tools --bogus"), StatsCmd::Usage(m) if m.contains("unknown option")));
        assert!(matches!(parse_stats_args("tools a b"), StatsCmd::Usage(m) if m.contains("one filter word")));
    }

    /// `/stats tools` output: current repo by default, by total time,
    /// class substring filter, `--all` with a repo column, a friendly line
    /// with no data, and at most 50 rows.
    #[test]
    fn stats_tools_lists_filters_and_spans_repos() {
        let _home = crate::TempNanopiHome::new();
        assert!(tool_stats_lines("nanopi", false, None)[0].starts_with("no tool calls recorded yet for repo `nanopi`"));
        assert!(!db_path().unwrap().exists(), "/stats never creates the store");
        let mut s = Store::open_default().unwrap();
        s.record_tool_durations(
            &[
                sample("nanopi", "bash", "cargo test", 72_000),
                sample("nanopi", "bash", "cargo test", 72_000),
                sample("nanopi", "bash", "cargo build", 30_000),
                sample("nanopi", "read", "read", 120),
                sample("webapp", "bash", "npm test", 500_000),
            ],
            1,
        )
        .unwrap();
        let out = tool_stats_lines("nanopi", false, None);
        assert!(out[0].starts_with("tool ") && out[0].contains("class") && out[0].contains("calls"), "{out:?}");
        assert!(!out[0].contains("repo"), "no repo column for one repo: {out:?}");
        assert_eq!(out.len(), 1 + 3 + 1, "{out:?}");
        assert!(out[1].contains("cargo test") && out[1].contains("2") && out[1].contains("1m12s"), "{out:?}");
        assert!(out[2].contains("cargo build"), "{out:?}");
        assert!(out[3].contains("read"), "{out:?}");
        assert!(out.iter().all(|l| !l.contains("npm test")), "other repos hidden: {out:?}");
        assert!(out.last().unwrap().starts_with("repo `nanopi`"));

        let out = tool_stats_lines("nanopi", false, Some("test"));
        assert_eq!(out.len(), 3, "{out:?}");
        assert!(out[1].contains("cargo test"));
        let out = tool_stats_lines("nanopi", false, Some("zzz"));
        assert_eq!(out.len(), 1);
        assert!(out[0].contains("no tool calls matching `zzz`") && out[0].contains("--all"), "{out:?}");

        let out = tool_stats_lines("nanopi", true, None);
        assert!(out[0].starts_with("repo "), "{out:?}");
        assert!(out[1].starts_with("webapp") && out[1].contains("npm test") && out[1].contains("8m20s"), "{out:?}");
        assert_eq!(out.len(), 1 + 4 + 1);
        assert!(out.last().unwrap().starts_with("all repos"));
        let out = tool_stats_lines("nanopi", true, Some("test"));
        assert_eq!(out.len(), 1 + 2 + 1, "{out:?}");

        let many: Vec<ToolSample> = (0..60).map(|i| sample("nanopi", "bash", &format!("tool{i:02}"), 1_000 + i)).collect();
        s.record_tool_durations(&many, 2).unwrap();
        assert_eq!(s.tool_durations(Some("nanopi"), None, TOOL_STATS_LIMIT).unwrap().len(), TOOL_STATS_LIMIT);
        assert_eq!(tool_stats_lines("nanopi", false, None).len(), TOOL_STATS_LIMIT + 2);
    }

    /// A fresh schema installs the review queue and tool durations.
    #[test]
    fn fresh_store_runs_all_migrations() {
        let _home = crate::TempNanopiHome::new();
        let path = db_path().unwrap();
        drop(Store::open(&path).unwrap());
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "DROP TABLE tool_durations; DROP TABLE review_queue; DROP TABLE decision_attempts; DROP TABLE decisions;
                 DROP TABLE revisions; DROP TABLE ratings; PRAGMA user_version = 0;",
            )
            .unwrap();
        let s = Store::open(&path).unwrap();
        let v: i64 = s.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        assert!(s.enqueue_review(Path::new("/x"), "a1").unwrap());
    }

    #[test]
    fn queue_fifo_claim_mark_retry_and_counts() {
        let _home = crate::TempNanopiHome::new();
        let s = Store::open_default().unwrap();
        assert!(s.next_pending().unwrap().is_none());
        assert!(s.enqueue_review(Path::new("/runs/a1"), "a1").unwrap());
        assert!(s.enqueue_review(Path::new("/runs/a2"), "a2").unwrap());
        // Idempotent.
        assert!(!s.enqueue_review(Path::new("/runs/a1"), "a1").unwrap());
        assert_eq!(s.queue_counts().unwrap().pending, 2);
        let first = s.claim_next().unwrap().unwrap();
        assert_eq!((first.archive_dir.as_str(), first.state, first.attempts), ("/runs/a1", QueueState::Running, 1));
        assert_eq!(s.next_pending().unwrap().unwrap().archive_dir, "/runs/a2");
        // Failure → pending again until the third attempt.
        assert_eq!(s.fail_attempt(Path::new("/runs/a1"), "boom").unwrap(), QueueState::Pending);
        let again = s.claim_next().unwrap().unwrap();
        assert_eq!((again.archive_dir.as_str(), again.attempts), ("/runs/a1", 2), "FIFO by enqueued_at");
        assert_eq!(s.fail_attempt(Path::new("/runs/a1"), "boom").unwrap(), QueueState::Pending);
        assert_eq!(s.claim_next().unwrap().unwrap().attempts, 3);
        assert_eq!(s.fail_attempt(Path::new("/runs/a1"), "boom 3").unwrap(), QueueState::Failed);
        let row = s.queue_row(Path::new("/runs/a1")).unwrap().unwrap();
        assert_eq!((row.state, row.last_error.as_deref()), (QueueState::Failed, Some("boom 3")));
        s.claim_next().unwrap().unwrap();
        s.mark(Path::new("/runs/a2"), QueueState::Done, None).unwrap();
        let c = s.queue_counts().unwrap();
        assert_eq!((c.pending, c.running, c.done, c.failed), (0, 0, 1, 1));
        assert_eq!(c.summary(), "reviews: 0 pending, 0 running, 1 done, 1 failed");
        assert_eq!(s.queue_open().unwrap().len(), 1);
        assert!(s.claim_next().unwrap().is_none());
    }

    /// A row left `running` by a dead process goes back to pending at
    /// startup, without using up an attempt; a live owner keeps it.
    #[test]
    fn stale_running_rows_are_reset() {
        let _home = crate::TempNanopiHome::new();
        let s = Store::open_default().unwrap();
        s.enqueue_review(Path::new("/runs/a1"), "a1").unwrap();
        s.enqueue_review(Path::new("/runs/a2"), "a2").unwrap();
        s.claim_next().unwrap();
        s.claim_next().unwrap();
        // a1: crashed owner (a pid that cannot exist); a2: a live other process.
        s.conn.execute("UPDATE review_queue SET owner_pid = 2147483646 WHERE archive_dir = '/runs/a1'", []).unwrap();
        let live = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        s.conn.execute("UPDATE review_queue SET owner_pid = ?1 WHERE archive_dir = '/runs/a2'", [live.id()]).unwrap();
        assert_eq!(s.reset_stale_running().unwrap(), 1);
        let a1 = s.queue_row(Path::new("/runs/a1")).unwrap().unwrap();
        assert_eq!((a1.state, a1.attempts), (QueueState::Pending, 0));
        assert_eq!(s.queue_row(Path::new("/runs/a2")).unwrap().unwrap().state, QueueState::Running);
        let mut live = live;
        let _ = live.kill();
        let _ = live.wait();
        assert_eq!(s.reset_stale_running().unwrap(), 1);
    }

    /// Feedback off: enqueue is a no-op and creates no store.
    #[test]
    fn enqueue_is_a_no_op_when_feedback_is_off() {
        let _home = crate::TempNanopiHome::new();
        if std::env::var_os("NANOPI_FEEDBACK").is_some() {
            return;
        }
        test_switch::read_file();
        set_enabled(false).unwrap();
        assert!(!enqueue_review(Path::new("/runs/a1"), "a1").unwrap());
        assert!(!db_path().unwrap().exists());
        set_enabled(true).unwrap();
        assert!(enqueue_review(Path::new("/runs/a1"), "a1").unwrap());
        assert!(!enqueue_review(Path::new("/runs/a1"), "a1").unwrap());
        assert_eq!(queue_counts().unwrap().pending, 1);
        assert_eq!(next_pending().unwrap().unwrap().agent_id.as_deref(), Some("a1"));
        mark(Path::new("/runs/a1"), QueueState::Skipped, Some("no brief")).unwrap();
        assert_eq!(queue_counts().unwrap().skipped, 1);
    }

    #[test]
    fn review_reply_parsing() {
        let ok = "Checked.\n```json\n{\"checklist\":[{\"requirement\":\"a\",\"status\":\"met\",\"evidence\":\"diff\"}],\
            \"verdict\":\"solved\",\"rationale\":\"fine\",\"difficulty_actual\":\"easy\"}\n```\n";
        let r = Review::from_reply(ok).unwrap();
        assert_eq!((r.verdict, r.difficulty_actual, r.checklist.len()), (Verdict::Solved, Some(Difficulty::Easy), 1));
        // Bare JSON works; the last json block wins.
        assert!(Review::from_reply(r#"{"checklist":[],"verdict":"unsure","rationale":"x"}"#).is_ok());
        let two = format!("```json\n{{\"verdict\":\"great\"}}\n```\n{ok}");
        assert!(Review::from_reply(&two).is_ok());
        assert!(Review::from_reply("no json here").unwrap_err().contains("not a JSON object"));
        assert!(Review::from_reply("```json\n[1]\n```").is_err());
        assert!(Review::from_reply(r#"{"checklist":[],"verdict":"great","rationale":"x"}"#).unwrap_err().contains("`verdict` must be"));
        assert_eq!(reviewer_rater(Some("office/anthropic/claude-haiku-5-5")), "reviewer:claude-haiku-5-5");
        assert_eq!(reviewer_rater(None), "reviewer");
    }
}
