//! Per-agent task feedback ratings: was a delegated task solved?
//!
//! Collected as training data for model selection. Each finished worker
//! agent (at least `min_duration_secs` long) gets at most one verdict from
//! the user — asked in the TUI after the orchestrator has summarized the
//! report — or, failing that, from an automatic reviewer: one tool-less
//! request to a frontier model that reads the brief, the report and the
//! agent's diff.
//!
//! Storage is SQLite at `<nanopi_home>/feedback/ratings.db` (dir 0700,
//! file 0600), with a `revisions` table so `/feedback revise` keeps
//! history. Every insert/revise also writes `rating.json` into the
//! agent's archive dir next to `brief.md` / `report.md`.
//!
//! The question shown to the user names the TASK — never the model or the
//! account — so the verdict is not biased by who did the work.

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: i64 = 1;
pub const DEFAULT_MIN_DURATION_SECS: u64 = 120;
/// Cap on the diff a reviewer sees.
pub const DIFF_CAP: usize = 60 * 1024;
const BRIEF_CAP: usize = 24 * 1024;
const REPORT_CAP: usize = 24 * 1024;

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

    /// The picker label shown to the user.
    pub fn label(self, lang: Lang) -> &'static str {
        match (lang, self) {
            (Lang::Zh, Verdict::Solved) => "很好地解决了问题",
            (Lang::Zh, Verdict::SolvedWithRegressions) => "解决了问题，但引入了新问题",
            (Lang::Zh, Verdict::NotSolved) => "没有解决问题",
            (Lang::Zh, Verdict::Unsure) => "不好评价",
            (Lang::En, Verdict::Solved) => "Solved it well",
            (Lang::En, Verdict::SolvedWithRegressions) => "Solved it, but introduced new problems",
            (Lang::En, Verdict::NotSolved) => "Did not solve it",
            (Lang::En, Verdict::Unsure) => "Hard to say",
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

    fn label(self, lang: Lang) -> &'static str {
        match (lang, self) {
            (Lang::Zh, Difficulty::Easy) => "易",
            (Lang::Zh, Difficulty::Medium) => "中",
            (Lang::Zh, Difficulty::Hard) => "难",
            (Lang::En, d) => d.as_str(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Ask,
    Auto,
    Off,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Ask => "ask",
            Mode::Auto => "auto",
            Mode::Off => "off",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(Mode::Ask),
            "auto" => Some(Mode::Auto),
            "off" => Some(Mode::Off),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Zh,
    En,
}

/// CJK in the user's latest prompt → Chinese, else English.
pub fn detect_lang(text: &str) -> Lang {
    let cjk = text.chars().any(|c| {
        matches!(c as u32,
            0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x20000..=0x2A6DF | 0xF900..=0xFAFF
            | 0x3000..=0x303F | 0xFF00..=0xFFEF)
    });
    if cjk { Lang::Zh } else { Lang::En }
}

// ─────────────────────────────────────────────────────────────────────
// Config (`[feedback]` in settings.toml)
// ─────────────────────────────────────────────────────────────────────

/// `[feedback]` as stored; every key optional so an absent key keeps the default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeedbackSettings {
    pub mode: Option<Mode>,
    pub min_duration_secs: Option<u64>,
    /// `account/model` of the automatic reviewer.
    pub reviewer: Option<String>,
}

impl FeedbackSettings {
    pub fn mode(&self) -> Mode {
        self.mode.unwrap_or_default()
    }
    pub fn min_duration_secs(&self) -> u64 {
        self.min_duration_secs.unwrap_or(DEFAULT_MIN_DURATION_SECS)
    }
    /// Shorter agents are skipped entirely: no prompt, no review.
    pub fn eligible(&self, facts: &AgentFacts) -> bool {
        self.mode() != Mode::Off && facts.duration_secs.is_some_and(|d| d >= self.min_duration_secs())
    }
}

pub fn load_settings() -> FeedbackSettings {
    crate::settings_toml::load().feedback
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

    /// `account/model` for the record (never shown in the question).
    pub fn model_label(&self) -> Option<String> {
        match (&self.account, &self.model) {
            (Some(a), Some(m)) => Some(crate::worker_routing::model_label(a, m)),
            (None, Some(m)) => Some(m.clone()),
            _ => None,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// The question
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

/// `「<任务>」已完成 · 难度：中 · 用时 10m (35 轮) · 你对这个任务的完成情况满意吗？`
/// Built only from task, difficulty, duration and turns — by
/// construction it cannot mention the model or account.
pub fn question_text(facts: &AgentFacts, lang: Lang) -> String {
    let task = clip_chars(&facts.task_description, 60);
    let mut parts = Vec::new();
    match lang {
        Lang::Zh => {
            parts.push(format!("「{task}」已完成"));
            if let Some(d) = facts.difficulty_prior {
                parts.push(format!("难度：{}", d.label(lang)));
            }
            if let Some(s) = facts.duration_secs {
                let turns = facts.turns.map(|t| format!(" ({t} 轮)")).unwrap_or_default();
                parts.push(format!("用时 {}{turns}", format_duration(s)));
            }
            parts.push("你对这个任务的完成情况满意吗？".into());
        }
        Lang::En => {
            parts.push(format!("\"{task}\" finished"));
            if let Some(d) = facts.difficulty_prior {
                parts.push(format!("difficulty: {}", d.label(lang)));
            }
            if let Some(s) = facts.duration_secs {
                let turns = facts.turns.map(|t| format!(" ({t} turns)")).unwrap_or_default();
                parts.push(format!("took {}{turns}", format_duration(s)));
            }
            parts.push("Are you satisfied with how this task was done?".into());
        }
    }
    parts.join(" · ")
}

/// The picker title.
pub fn question_title(lang: Lang) -> &'static str {
    match lang {
        Lang::Zh => "任务反馈",
        Lang::En => "Task feedback",
    }
}

/// Option ids are the verdict strings, in [`Verdict::ALL`] order.
pub fn question_options(lang: Lang) -> Vec<(String, String)> {
    Verdict::ALL.iter().map(|v| (v.as_str().to_string(), v.label(lang).to_string())).collect()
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
    /// The reviewer's own estimate (reviewer ratings only).
    pub difficulty_post: Option<String>,
    pub duration_secs: Option<i64>,
    pub turns: Option<i64>,
    pub tokens: Option<i64>,
    pub end_state: Option<String>,
    pub worktree_outcome: Option<String>,
    pub verdict: String,
    /// `user` | `reviewer:<account/model>`.
    pub rater: String,
    pub rationale: Option<String>,
    pub language: Option<String>,
    pub revised_count: i64,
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
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Store
// ─────────────────────────────────────────────────────────────────────

pub fn db_path() -> Option<PathBuf> {
    Some(crate::paths::nanopi_home()?.join("feedback").join("ratings.db"))
}

pub struct Store {
    conn: Connection,
}

const COLUMNS: &str = "id, created_at, updated_at, session_id, agent_id, archive_dir, task_description, \
    brief_sha256, account, model, route_source, route_reason, difficulty_prior, difficulty_post, \
    duration_secs, turns, tokens, end_state, worktree_outcome, verdict, rater, rationale, language, revised_count";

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
    })
}

fn sql_err(e: rusqlite::Error) -> String {
    format!("feedback store: {e}")
}

impl Store {
    /// Open (creating) the store under `nanopi_home`.
    pub fn open_default() -> Result<Self, String> {
        Self::open(&db_path().ok_or("cannot resolve NANOPI_HOME")?)
    }

    pub fn open(path: &Path) -> Result<Self, String> {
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
        conn.busy_timeout(std::time::Duration::from_secs(5)).map_err(sql_err)?;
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
        tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}")).map_err(sql_err)?;
        tx.commit().map_err(sql_err)
    }

    pub fn insert(&self, r: &Rating) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO ratings (created_at, updated_at, session_id, agent_id, archive_dir, task_description,
                    brief_sha256, account, model, route_source, route_reason, difficulty_prior, difficulty_post,
                    duration_secs, turns, tokens, end_state, worktree_outcome, verdict, rater, rationale, language,
                    revised_count)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,0)",
                params![
                    r.created_at, r.updated_at, r.session_id, r.agent_id, r.archive_dir, r.task_description,
                    r.brief_sha256, r.account, r.model, r.route_source, r.route_reason, r.difficulty_prior,
                    r.difficulty_post, r.duration_secs, r.turns, r.tokens, r.end_state, r.worktree_outcome,
                    r.verdict, r.rater, r.rationale, r.language,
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

    /// Replace the verdict, keeping the old one in `revisions`.
    pub fn revise(&mut self, reference: &str, verdict: Verdict, rationale: Option<&str>, rater: &str) -> Result<Rating, String> {
        let old = self.resolve(reference)?.ok_or_else(|| format!("no rating matches `{reference}`"))?;
        let now = crate::util::time::now_iso8601();
        let rationale = rationale.map(str::trim).filter(|s| !s.is_empty());
        let tx = self.conn.transaction().map_err(sql_err)?;
        tx.execute(
            "INSERT INTO revisions (rating_id, revised_at, old_verdict, old_rater, old_rationale, new_verdict, new_rater, new_rationale)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![old.id, now, old.verdict, old.rater, old.rationale, verdict.as_str(), rater, rationale],
        )
        .map_err(sql_err)?;
        tx.execute(
            "UPDATE ratings SET verdict = ?1, rater = ?2, rationale = ?3, updated_at = ?4, revised_count = revised_count + 1 WHERE id = ?5",
            params![verdict.as_str(), rater, rationale, now, old.id],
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
                "SELECT rating_id, revised_at, old_verdict, old_rater, old_rationale, new_verdict, new_rater, new_rationale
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

    /// `rating.json` next to the agent's brief/report. Best effort.
    fn write_sidecar(&self, id: i64) {
        let Ok(Some(r)) = self.get(id) else { return };
        let dir = PathBuf::from(&r.archive_dir);
        if !dir.is_dir() {
            return;
        }
        let revisions = self.revisions(id).unwrap_or_default();
        let body = serde_json::json!({ "rating": r, "revisions": revisions });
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

/// Store a rating in the default store. Errors are logged quietly.
pub fn record(rating: Rating) -> Option<i64> {
    match Store::open_default().and_then(|s| s.insert(&rating)) {
        Ok(id) => Some(id),
        Err(e) => {
            crate::note!("nanopi: debug: feedback not stored: {e}");
            None
        }
    }
}

/// `/feedback recent` / `nanopi feedback recent` table.
pub fn format_recent(rows: &[Rating]) -> Vec<String> {
    if rows.is_empty() {
        return vec!["no task feedback recorded yet".into()];
    }
    let mut out = vec![format!(
        "{:>4}  {:<16}  {:<6}  {:<34}  {:<6}  {:>6}  {:<23}  {}",
        "id", "time", "agent", "task", "diff", "dur", "verdict", "rater"
    )];
    for r in rows {
        let time = r.created_at.get(..16).unwrap_or(&r.created_at).replace('T', " ");
        let dur = r.duration_secs.map(|d| format_duration(d.max(0) as u64)).unwrap_or_else(|| "-".into());
        let rev = if r.revised_count > 0 { format!(" (rev {})", r.revised_count) } else { String::new() };
        out.push(format!(
            "{:>4}  {:<16}  {:<6}  {:<34}  {:<6}  {:>6}  {:<23}  {}{rev}",
            r.id,
            time,
            r.agent_id,
            clip_chars(&r.task_description, 33),
            r.difficulty_prior.as_deref().unwrap_or("-"),
            dur,
            r.verdict,
            r.rater,
        ));
    }
    out
}

// ─────────────────────────────────────────────────────────────────────
// Automatic review
// ─────────────────────────────────────────────────────────────────────

pub const REVIEWER_SYSTEM: &str = "You review the work of a coding agent that was given a delegated task. \
You get the task brief, the agent's final report, the git diff of its changes (possibly truncated) and how \
it ended. You cannot run commands or read files: judge only from this evidence. Claims in the report that the \
diff does not support count for little. Reply with ONE JSON object and nothing else:\n\
{\"verdict\": \"solved\" | \"solved_with_regressions\" | \"not_solved\" | \"unsure\", \
\"difficulty\": \"easy\" | \"medium\" | \"hard\", \"rationale\": \"<one to three sentences>\"}\n\
\"solved_with_regressions\": the task was done but the change visibly breaks or removes something else. \
\"unsure\": the evidence is not enough to tell. \"difficulty\" is how hard the task itself was.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    pub verdict: Verdict,
    pub difficulty: Option<Difficulty>,
    pub rationale: String,
}

/// Tolerates prose or a code fence around the JSON.
pub fn parse_review(text: &str) -> Result<Review, String> {
    let (Some(s), Some(e)) = (text.find('{'), text.rfind('}')) else {
        return Err("reviewer reply has no JSON".into());
    };
    if e < s {
        return Err("reviewer reply has no JSON".into());
    }
    let v: serde_json::Value =
        serde_json::from_str(&text[s..=e]).map_err(|err| format!("reviewer reply is not valid JSON: {err}"))?;
    let verdict = v["verdict"]
        .as_str()
        .and_then(Verdict::parse)
        .ok_or_else(|| format!("reviewer reply has no valid verdict: {}", v["verdict"]))?;
    Ok(Review {
        verdict,
        difficulty: v["difficulty"].as_str().and_then(Difficulty::parse),
        rationale: v["rationale"].as_str().or(v["reason"].as_str()).unwrap_or("").trim().to_string(),
    })
}

fn clip_bytes(s: &str, cap: usize) -> String {
    if s.len() <= cap {
        return s.to_string();
    }
    let mut end = cap;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[… truncated, {} bytes total …]", &s[..end], s.len())
}

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Paths listed under `## Files changed` in a report.
fn report_files(report: &str) -> Vec<String> {
    let Some((_, rest)) = report.split_once("## Files changed") else { return Vec::new() };
    let section = rest.split("\n## ").next().unwrap_or("");
    section
        .lines()
        .filter_map(|l| l.trim().strip_prefix("- "))
        .filter_map(|l| {
            let p = l.split([' ', '—', ':']).next()?.trim_matches(['`', '*']);
            (!p.is_empty() && p != "(none)").then(|| p.to_string())
        })
        .collect()
}

/// The agent's changes, capped at [`DIFF_CAP`]:
/// - a kept worktree branch: `git diff <merge-base>..<branch>`;
/// - a merged worktree: the agent's commit (`nanopi agent <id>`) since it started;
/// - unisolated: `git diff HEAD` limited to the files its report lists.
pub fn agent_diff(facts: &AgentFacts, repo: &Path) -> String {
    let id = facts.agent_id.as_str();
    let diff = (|| {
        if let Some(branch) = facts.branch.as_deref() {
            let root = facts
                .worktree
                .as_deref()
                .and_then(|w| crate::worktree::from_front_matter(w, branch).ok())
                .map(|w| w.repo_root)
                .unwrap_or_else(|| repo.to_path_buf());
            if git(&root, &["rev-parse", "--verify", "--quiet", branch]).is_some() {
                let base = git(&root, &["merge-base", "HEAD", branch])?;
                return git(&root, &["diff", &format!("{}..{branch}", base.trim())]);
            }
            let since = facts.started.clone().unwrap_or_else(|| "1 day ago".into());
            let grep = format!("^nanopi agent {id}$");
            let sha = git(&root, &["log", "--all", &format!("--since={since}"), "--grep", &grep, "-n1", "--format=%H"])?;
            let sha = sha.trim();
            if sha.is_empty() {
                return None;
            }
            return git(&root, &["show", "--format=%H %s", sha]);
        }
        let report = read_capped(&facts.archive_dir.join("report.md"), REPORT_CAP * 4).unwrap_or_default();
        let files = report_files(&report);
        if files.is_empty() {
            return None;
        }
        let mut args = vec!["diff", "HEAD", "--"];
        args.extend(files.iter().map(String::as_str));
        git(repo, &args)
    })();
    match diff {
        Some(d) if !d.trim().is_empty() => clip_bytes(&d, DIFF_CAP),
        _ => "(no diff available)".into(),
    }
}

pub fn review_request(facts: &AgentFacts, repo: &Path) -> String {
    let brief = read_capped(&facts.archive_dir.join("brief.md"), BRIEF_CAP * 4).unwrap_or_default();
    let report = read_capped(&facts.archive_dir.join("report.md"), REPORT_CAP * 4).unwrap_or_default();
    let task = brief_task(&brief);
    format!(
        "<brief>\n{}\n</brief>\n\n<report>\n{}\n</report>\n\n<diff>\n{}\n</diff>\n\n<outcome>\nend_state: {}\nworktree_outcome: {}\nturns: {}\n</outcome>",
        clip_bytes(&task, BRIEF_CAP),
        clip_bytes(&report, REPORT_CAP),
        agent_diff(facts, repo),
        facts.end_state.as_deref().unwrap_or("unknown"),
        facts.worktree_outcome.as_deref().unwrap_or("not isolated"),
        facts.turns.map(|t| t.to_string()).unwrap_or_else(|| "unknown".into()),
    )
}

/// One tool-less request; the error string is for logs only.
pub async fn review(
    provider: &dyn crate::agent::loop_::Provider,
    facts: &AgentFacts,
    repo: &Path,
) -> Result<Review, String> {
    use crate::agent::context::{ContentBlock, Context, ContextMessage};
    use crate::event::AgentEvent;
    let ctx = Context {
        system: Some(REVIEWER_SYSTEM.into()),
        messages: vec![ContextMessage::User { content: vec![ContentBlock::Text { text: review_request(facts, repo) }] }],
        tools: vec![],
        thinking: None,
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(64);
    let collect = tokio::spawn(async move {
        let mut text = String::new();
        while let Some(ev) = rx.recv().await {
            if let AgentEvent::TextDelta { text: t, .. } = ev {
                text.push_str(&t);
            }
        }
        text
    });
    let streamed = provider.stream_turn(&ctx, tx).await;
    let text = collect.await.map_err(|e| format!("reviewer task failed: {e}"))?;
    streamed.map_err(|e| format!("review failed: {e}"))?;
    parse_review(&text)
}

/// Pick the reviewer: `reviewer` from config if set; else a Frontier model
/// from the routing roster, preferring one other than the worker's; else
/// the orchestrator's own endpoint. Returns the endpoint and whether it is
/// a frontier model (for `budget.max_frontier_parallel`).
pub fn pick_reviewer(
    cfg: &FeedbackSettings,
    worker: &AgentFacts,
) -> Result<(crate::account::ResolvedEndpoint, bool), String> {
    let parent = crate::tool::agent::parent_endpoint();
    if let Some(spec) = cfg.reviewer.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let home = crate::paths::nanopi_home().ok_or("cannot resolve NANOPI_HOME")?;
        let store = crate::account::AccountStore::load_in(&home)?;
        let (account, model) = spec.split_once('/').ok_or_else(|| format!("reviewer `{spec}` is not account/model"))?;
        let r = crate::discovery::model_ref(account, model).ok_or_else(|| format!("invalid reviewer `{spec}`"))?;
        let default = parent.as_ref().map(|p| p.account_id.clone()).unwrap_or_default();
        let ep = store.resolve_model(&r, &default, |k| std::env::var(k).ok())?;
        let frontier = crate::models::is_frontier(&ep.model);
        return Ok((ep, frontier));
    }
    let parent = parent.ok_or("no endpoint to review with")?;
    if let Some(routing) = crate::tool::agent::worker_routing() {
        let is_frontier = |m: &crate::worker_routing::WorkerModel| {
            m.tags.tier == Some(crate::models::Tier::Frontier) || crate::models::is_frontier(&m.model)
        };
        let worker_id = worker.model_label();
        let mut candidates: Vec<_> = routing.models.iter().filter(|m| is_frontier(m)).collect();
        // Different model than the worker first.
        candidates.sort_by_key(|m| Some(&m.id) == worker_id.as_ref() || Some(&m.model) == worker.model.as_ref());
        for m in candidates {
            if let Ok(ep) = routing.endpoint(&parent, m, |k| std::env::var(k).ok()) {
                return Ok((ep, true));
            }
        }
    }
    let frontier = crate::models::is_frontier(&parent.model);
    Ok((parent, frontier))
}

pub fn build_provider(ep: &crate::account::ResolvedEndpoint) -> Box<dyn crate::agent::loop_::Provider> {
    let vendor = crate::vendor::pick_vendor(ep.provider.as_deref(), Some(&ep.base_url), &ep.model);
    crate::provider::build(
        crate::provider::ApiKind::from_config_opt(ep.api_kind.as_deref()),
        &ep.base_url,
        &ep.api_key,
        &ep.model,
        Some(vendor),
        ep.inline_think_tags,
    )
}

/// Review one agent and store the result. Never panics; failures are
/// logged quietly and store nothing. Returns the stored row id.
pub async fn review_and_record(
    facts: AgentFacts,
    cfg: FeedbackSettings,
    session_id: Option<String>,
    repo: PathBuf,
) -> Option<i64> {
    // Someone (the user, an earlier review) already rated it.
    if let Ok(Some(_)) = Store::open_default().and_then(|s| s.for_archive(&facts.archive_dir)) {
        return None;
    }
    let (ep, frontier) = match pick_reviewer(&cfg, &facts) {
        Ok(x) => x,
        Err(e) => {
            crate::note!("nanopi: debug: feedback review skipped for {}: {e}", facts.agent_id);
            return None;
        }
    };
    let limit = crate::tool::agent::frontier_parallel_limit().filter(|_| frontier);
    let _permits = match (limit, crate::agent_registry::global()) {
        (Some(n), Some(reg)) => Some(reg.acquire_frontier(n).await),
        _ => None,
    };
    let provider = build_provider(&ep);
    let rater = format!("reviewer:{}", crate::worker_routing::model_label(&ep.account_id, &ep.model));
    match review(provider.as_ref(), &facts, &repo).await {
        Ok(rv) => {
            let mut row = Rating::new(&facts, rv.verdict, &rater);
            row.session_id = session_id;
            row.difficulty_post = rv.difficulty.map(|d| d.as_str().to_string());
            row.rationale = (!rv.rationale.is_empty()).then_some(rv.rationale);
            // A user verdict may have landed while the review ran.
            if let Ok(Some(_)) = Store::open_default().and_then(|s| s.for_archive(&facts.archive_dir)) {
                return None;
            }
            record(row)
        }
        Err(e) => {
            crate::note!("nanopi: debug: feedback review of {} failed: {e}", facts.agent_id);
            None
        }
    }
}

/// Every terminal agent of this run that qualifies for a review and has
/// no rating yet (print mode / non-TUI).
pub fn unrated_finished(reg: &crate::agent_registry::AgentRegistry, cfg: &FeedbackSettings) -> Vec<AgentFacts> {
    let store = Store::open_default().ok();
    reg.snapshot()
        .into_iter()
        .filter(|e| e.state.is_terminal())
        .filter_map(|e| AgentFacts::from_dir(&e.dir))
        .filter(|f| cfg.eligible(f))
        .filter(|f| store.as_ref().is_none_or(|s| matches!(s.for_archive(&f.archive_dir), Ok(None))))
        .collect()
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
    fn language_detection() {
        assert_eq!(detect_lang("修一下这个 bug"), Lang::Zh);
        assert_eq!(detect_lang("fix the bug please"), Lang::En);
        assert_eq!(detect_lang(""), Lang::En);
        assert_eq!(detect_lang("好"), Lang::Zh);
    }

    #[test]
    fn question_text_exact_and_never_names_model() {
        let f = facts(Path::new("/x"));
        let zh = question_text(&f, Lang::Zh);
        assert_eq!(zh, "「fix the login bug」已完成 · 难度：中 · 用时 10m (35 轮) · 你对这个任务的完成情况满意吗？");
        let en = question_text(&f, Lang::En);
        assert_eq!(en, "\"fix the login bug\" finished · difficulty: medium · took 10m (35 turns) · Are you satisfied with how this task was done?");
        for q in [zh, en] {
            assert!(!q.contains("secret-model-9") && !q.contains("acme"));
        }
        let labels: Vec<_> = question_options(Lang::Zh).into_iter().map(|(_, l)| l).collect();
        assert_eq!(labels, ["很好地解决了问题", "解决了问题，但引入了新问题", "没有解决问题", "不好评价"]);
        let labels: Vec<_> = question_options(Lang::En).into_iter().map(|(_, l)| l).collect();
        assert_eq!(labels, ["Solved it well", "Solved it, but introduced new problems", "Did not solve it", "Hard to say"]);
        let bare = AgentFacts { difficulty_prior: None, turns: None, ..f };
        assert_eq!(question_text(&bare, Lang::En), "\"fix the login bug\" finished · took 10m · Are you satisfied with how this task was done?");
    }

    #[test]
    fn min_duration_and_mode_gate() {
        let f = facts(Path::new("/x"));
        let mut cfg = FeedbackSettings::default();
        assert_eq!(cfg.mode(), Mode::Ask);
        assert_eq!(cfg.min_duration_secs(), 120);
        assert!(cfg.eligible(&f));
        assert!(!cfg.eligible(&AgentFacts { duration_secs: Some(119), ..f.clone() }));
        assert!(!cfg.eligible(&AgentFacts { duration_secs: None, ..f.clone() }));
        cfg.min_duration_secs = Some(900);
        assert!(!cfg.eligible(&f));
        cfg.min_duration_secs = Some(0);
        cfg.mode = Some(Mode::Off);
        assert!(!cfg.eligible(&f));
    }

    #[test]
    fn review_parsing() {
        let r = parse_review("```json\n{\"verdict\":\"solved_with_regressions\",\"difficulty\":\"hard\",\"rationale\":\"broke X\"}\n```").unwrap();
        assert_eq!(r.verdict, Verdict::SolvedWithRegressions);
        assert_eq!(r.difficulty, Some(Difficulty::Hard));
        assert_eq!(r.rationale, "broke X");
        assert_eq!(parse_review("{\"verdict\":\"not solved\"}").unwrap().verdict, Verdict::NotSolved);
        assert!(parse_review("{\"verdict\":\"meh\"}").is_err());
        assert!(parse_review("no json").is_err());
        assert_eq!(Verdict::parse("Unsure"), Some(Verdict::Unsure));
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

    #[test]
    fn report_files_section() {
        let r = "# Report\n\n## Files changed\n\n- src/a.rs — added x\n- `src/b.rs`: y\n\n## Open issues\n\n- z\n";
        assert_eq!(report_files(r), vec!["src/a.rs", "src/b.rs"]);
        assert!(report_files("## Files changed\n\n(none)\n").is_empty());
    }
}
