//! Per-agent task ratings: did a delegated task get solved?
//!
//! Collected as training data for model selection. The orchestrator rates
//! each finished worker with the `review_agent` tool
//! (`crate::tool::review_agent`) once it has verified the work: an
//! item-by-item checklist against the dispatched brief, a verdict and a
//! rationale. That is the orchestrator's assessment of the worker, not the
//! user's opinion; the user can correct any rating with `/feedback revise`.
//!
//! Storage is SQLite at `<nanopi_home>/feedback/ratings.db` (dir 0700,
//! file 0600), with a `revisions` table so a re-review or `/feedback
//! revise` keeps history. Every insert/revise also writes `rating.json`
//! into the agent's archive dir next to `brief.md` / `report.md`.
//!
//! Nothing user-facing here names the worker's model or account; they are
//! stored for analysis only.

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

/// v1: ratings + revisions. v2: `checklist` (JSON) on ratings, and
/// `old_checklist` / `new_checklist` on revisions.
pub const SCHEMA_VERSION: i64 = 3;
/// Agents that ran shorter than this need no review (the orchestrator
/// prompt says so; `review_agent` still accepts them).
pub const REVIEW_MIN_DURATION_SECS: u64 = 120;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Difficulty {
    Easy,
    Medium,
    Hard,
}

impl Difficulty {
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

impl AgentFacts {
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
    /// The rater's estimate after the fact (`review_agent`'s `difficulty_actual`).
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
            model: facts.model.clone(),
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
        s.migrate()?;
        Ok(s)
    }

    fn migrate(&mut self) -> Result<(), String> {
        let version: i64 = self.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).map_err(sql_err)?;
        if version > SCHEMA_VERSION {
            return Err(format!("feedback store schema v{version} is newer than this nanopi (v{SCHEMA_VERSION})"));
        }
        let tx = self.conn.transaction().map_err(sql_err)?;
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
        tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}")).map_err(sql_err)?;
        tx.commit().map_err(sql_err)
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

    /// `rating.json` next to the agent's brief/report. Best effort.
    fn write_sidecar(&self, id: i64) {
        let Ok(Some(r)) = self.get(id) else { return };
        let dir = PathBuf::from(&r.archive_dir);
        if !dir.is_dir() {
            return;
        }
        let revisions = self.revisions(id).unwrap_or_default();
        let checklist: serde_json::Value =
            r.checklist.as_deref().and_then(|c| serde_json::from_str(c).ok()).unwrap_or(serde_json::Value::Null);
        let body = serde_json::json!({ "rating": r, "checklist": checklist, "revisions": revisions });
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

/// `/feedback recent` table. Never shows the worker's model or account.
pub fn format_recent(rows: &[Rating]) -> Vec<String> {
    if rows.is_empty() {
        return vec!["no task ratings recorded yet".into()];
    }
    let mut out = vec![format!(
        "{:>4}  {:<16}  {:<6}  {:<34}  {:<6}  {:>6}  {:<23}  {:<5}  {}",
        "id", "time", "agent", "task", "diff", "dur", "verdict", "met", "rater"
    )];
    for r in rows {
        let time = r.created_at.get(..16).unwrap_or(&r.created_at).replace('T', " ");
        let dur = r.duration_secs.map(|d| format_duration(d.max(0) as u64)).unwrap_or_else(|| "-".into());
        let rev = if r.revised_count > 0 { format!(" (rev {})", r.revised_count) } else { String::new() };
        let met = checklist_counts(r.checklist.as_deref()).map(|(m, t)| format!("{m}/{t}")).unwrap_or_else(|| "-".into());
        // Legacy `reviewer:<account/model>` raters are shown without the model.
        let rater = if r.rater.starts_with("reviewer:") { "reviewer" } else { r.rater.as_str() };
        out.push(format!(
            "{:>4}  {:<16}  {:<6}  {:<34}  {:<6}  {:>6}  {:<23}  {:<5}  {}{rev}",
            r.id,
            time,
            r.agent_id,
            clip_chars(&r.task_description, 33),
            r.difficulty_post.as_deref().or(r.difficulty_prior.as_deref()).unwrap_or("-"),
            dur,
            r.verdict,
            met,
            rater,
        ));
    }
    out
}

// ─────────────────────────────────────────────────────────────────────
// Orchestrator review (`review_agent`)
// ─────────────────────────────────────────────────────────────────────

/// End states that rule out `solved` (the worker did not finish its run).
const UNFINISHED_STATES: &[&str] = &["failed", "interrupted", "limit_reached", "stopped"];

/// A validated `review_agent` call.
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

/// What [`record_review`] did.
#[derive(Debug, Clone, PartialEq)]
pub enum Recorded {
    Inserted(Rating),
    Revised(Rating),
}

/// Store an orchestrator review for `facts`: a new row, or — when the
/// agent was rated before — a revision of that row (history kept).
pub fn record_review(store: &mut Store, facts: &AgentFacts, review: &Review, session_id: Option<String>) -> Result<Recorded, String> {
    review.validate(facts)?;
    let checklist = serde_json::to_string(&review.checklist).map_err(|e| e.to_string())?;
    let difficulty_post = review.difficulty_actual.map(|d| d.as_str().to_string());
    if let Some(old) = store.for_archive(&facts.archive_dir)? {
        let update = Update {
            verdict: review.verdict,
            rater: RATER_ORCHESTRATOR.into(),
            rationale: Some(review.rationale.trim().to_string()),
            checklist: Some(checklist),
            difficulty_post,
        };
        return store.apply_update(&old, update).map(Recorded::Revised);
    }
    let mut row = Rating::new(facts, review.verdict, RATER_ORCHESTRATOR);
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
pub fn submit_write(job: impl FnOnce(&Store) -> Result<(), String> + Send + 'static) {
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

fn now_rfc3339() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

pub const RATER_ORCHESTRATOR: &str = "orchestrator";
pub const RATER_USER: &str = "user";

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
        assert_eq!(v, 3);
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
        assert!(matches!(record_review(&mut s, &facts(archive.path()), &review, None).unwrap(), Recorded::Inserted(_)));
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
        let Recorded::Inserted(r) = record_review(&mut s, &f, &first, Some("sess".into())).unwrap() else { panic!() };
        assert_eq!(r.rater, "orchestrator");
        assert_eq!(r.difficulty_post.as_deref(), Some("hard"));
        assert_eq!(checklist_counts(r.checklist.as_deref()), Some((1, 2)));
        let second = review(Verdict::Solved, vec![item("a", ItemStatus::Met), item("b", ItemStatus::Met)]);
        let Recorded::Revised(r2) = record_review(&mut s, &f, &second, None).unwrap() else { panic!() };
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
        assert!(record_review(&mut s, &f, &bad, None).is_err());
        assert_eq!(s.revisions(r.id).unwrap().len(), 2);
    }

    #[test]
    fn recent_table_shows_counts_and_never_the_model() {
        let rows = vec![
            Rating { checklist: Some(serde_json::to_string(&[item("a", ItemStatus::Met), item("b", ItemStatus::Partial)]).unwrap()), ..Rating::new(&facts(Path::new("/x")), Verdict::Unsure, RATER_ORCHESTRATOR) },
            Rating::new(&facts(Path::new("/y")), Verdict::Solved, "reviewer:acme/secret-model-9"),
        ];
        let out = format_recent(&rows).join("\n");
        assert!(out.contains("1/2") && out.contains("orchestrator") && out.contains("reviewer"), "{out}");
        assert!(!out.contains("secret-model-9") && !out.contains("acme"), "{out}");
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
            }, None).unwrap();
        }
        // Simulate a genuine v2 file: drop the v3 tables and rewind the version.
        Connection::open(&path).unwrap()
            .execute_batch("DROP TABLE decision_attempts; DROP TABLE decisions; PRAGMA user_version = 2;").unwrap();
        let s = Store::open_default().unwrap();
        let v: i64 = s.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 3);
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
}
