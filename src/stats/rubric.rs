//! Scored dispatches and rubric versions in `stats.db`.
//!
//! * `difficulty_records`: the answers and score of each dispatch, keyed like
//!   `dispatch_outcomes` by `(run, agent)`. Written once, never rescored.
//! * `difficulty_rubrics`: every version ever active, never deleted. `parent`
//!   is the version it replaced, which is where a rollback goes.
//! * `difficulty_state`: one row with the active version, the last analysis
//!   and the pending proposal (see [`super::calibration`]).
//!
//! Only [`change_lines`] changes the active version, and only the TUI's
//! `/stats` command calls it.

use std::path::Path;
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};

use super::calibration::Proposal;
use super::sql_err;
use super::tool_durations::Store;
use crate::agent::brief::DispatchPlan;
use crate::agent::difficulty::{
    built_in_rubric, score, set_active_rubric, Answers, Difficulty, Rubric, MAX_VALUE,
};

/// Additive tables; like `goal_tags` they need no `SCHEMA_VERSION` bump.
const TABLES: &str = "CREATE TABLE IF NOT EXISTS difficulty_records (
    run TEXT NOT NULL,
    agent TEXT NOT NULL,
    at INTEGER NOT NULL,
    rubric INTEGER NOT NULL,
    answers TEXT NOT NULL,
    files_changed INTEGER NOT NULL,
    steps INTEGER NOT NULL,
    score INTEGER NOT NULL,
    declared TEXT,
    difficulty TEXT NOT NULL,
    reason TEXT NOT NULL,
    analyzed INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (run, agent));
CREATE INDEX IF NOT EXISTS difficulty_records_at ON difficulty_records(at);
CREATE TABLE IF NOT EXISTS difficulty_rubrics (
    version INTEGER PRIMARY KEY,
    parent INTEGER,
    at INTEGER NOT NULL,
    source TEXT NOT NULL,
    change TEXT NOT NULL,
    rubric TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS difficulty_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    active INTEGER,
    analysis TEXT,
    pending TEXT);";

/// How long reading the active rubric may hold up a dispatch.
const READ_WAIT: Duration = Duration::from_millis(50);
/// How long a user's command waits for a locked store.
const COMMAND_WAIT: Duration = Duration::from_secs(1);
/// The recorded tasks a change is tried on.
const RECENT_TASKS: i64 = 100;

fn has_tables(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) = 3 FROM sqlite_schema WHERE type = 'table'
         AND name IN ('difficulty_records', 'difficulty_rubrics', 'difficulty_state')",
        [],
        |r| r.get(0),
    )
}

/// Create the tables if the store lacks them.
pub(super) fn ensure_tables(conn: &Connection) -> Result<(), String> {
    if !has_tables(conn).map_err(sql_err)? {
        conn.execute_batch(TABLES).map_err(sql_err)?;
    }
    Ok(())
}

pub(super) fn to_json(v: &impl serde::Serialize) -> Result<String, String> {
    serde_json::to_string(v).map_err(|e| format!("stats store: {e}"))
}

/// Store the assessment of a dispatch. A retry or continuation keeps the
/// first record; a plan without an assessment has nothing to store.
pub(super) fn record(
    store: &Store,
    run: &str,
    agent: &str,
    plan: &DispatchPlan,
    now_ms: i64,
) -> Result<(), String> {
    let Some(a) = &plan.assessment else {
        return Ok(());
    };
    let tx = store.conn.unchecked_transaction().map_err(sql_err)?;
    tx.execute(
        "INSERT OR IGNORE INTO difficulty_records (run, agent, at, rubric, answers, files_changed,
            steps, score, declared, difficulty, reason)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            run,
            agent,
            now_ms,
            a.rubric,
            to_json(&a.given.answers)?,
            super::clamp_i64(a.given.files_changed),
            plan.steps.len() as i64,
            a.result.score,
            plan.declared_difficulty.map(Difficulty::as_str),
            plan.rating().effective().as_str(),
            a.reason,
        ],
    )
    .map_err(sql_err)?;
    // Kept as long as the outcomes they belong to.
    tx.execute(
        "DELETE FROM difficulty_records WHERE at < ?1",
        [now_ms.saturating_sub(super::outcome::OUTCOME_RETENTION_DAYS * 86_400_000)],
    )
    .map_err(sql_err)?;
    tx.execute(
        "DELETE FROM difficulty_records WHERE rowid IN
            (SELECT rowid FROM difficulty_records ORDER BY at DESC, rowid DESC LIMIT -1 OFFSET ?1)",
        [super::outcome::OUTCOME_MAX_ROWS],
    )
    .map_err(sql_err)?;
    tx.commit().map_err(sql_err)
}

/// [`record`] in the background: never blocks or fails the dispatch.
pub fn record_dispatch_in_background(run: &str, agent: &str, plan: &DispatchPlan) {
    if plan.assessment.is_none() {
        return;
    }
    let (run, agent, plan) = (run.to_string(), agent.to_string(), plan.clone());
    let now = chrono::Utc::now().timestamp_millis();
    super::outcome::in_background("difficulty", move |s| record(s, &run, &agent, &plan, now));
}

/// The stored active rubric, read-only and with a short wait. `None`: no
/// store, or no version was ever activated.
pub fn load(path: &Path) -> Result<Option<Rubric>, String> {
    if !path.is_file() {
        return Ok(None);
    }
    let store = Store::open_read_only(path, READ_WAIT).map_err(sql_err)?;
    if !has_tables(&store.conn).map_err(sql_err)? {
        return Ok(None);
    }
    stored_active(&store.conn)
}

fn stored_active(conn: &Connection) -> Result<Option<Rubric>, String> {
    let version: Option<u32> = conn
        .query_row("SELECT active FROM difficulty_state", [], |r| r.get(0))
        .optional()
        .map_err(sql_err)?
        .flatten();
    version.map(|v| stored_version(conn, v)).transpose()
}

fn stored_version(conn: &Connection, version: u32) -> Result<Rubric, String> {
    let json: String = conn
        .query_row(
            "SELECT rubric FROM difficulty_rubrics WHERE version = ?1",
            [version],
            |r| r.get(0),
        )
        .map_err(sql_err)?;
    let bad = |e: String| format!("stats store: rubric v{version}: {e}");
    let rubric: Rubric = serde_json::from_str(&json).map_err(|e| bad(e.to_string()))?;
    rubric.validate().map_err(bad)?;
    Ok(rubric)
}

/// The rubric in force according to the store.
pub(super) fn active_in(conn: &Connection) -> Result<Rubric, String> {
    Ok(stored_active(conn)?.unwrap_or_else(|| (*built_in_rubric()).clone()))
}

/// A JSON column of the state row.
pub(super) fn state_json<T: serde::de::DeserializeOwned>(
    conn: &Connection,
    column: &'static str,
) -> Result<Option<T>, String> {
    let json: Option<String> = conn
        .query_row(&format!("SELECT {column} FROM difficulty_state"), [], |r| {
            r.get(0)
        })
        .optional()
        .map_err(sql_err)?
        .flatten();
    Ok(json.and_then(|j| serde_json::from_str(&j).ok()))
}

/// Set a JSON column of the state row, creating the row if needed.
pub(super) fn set_state_json(
    conn: &Connection,
    column: &'static str,
    json: Option<String>,
) -> Result<(), String> {
    conn.execute(
        &format!(
            "INSERT INTO difficulty_state (id, {column}) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET {column} = excluded.{column}"
        ),
        [json],
    )
    .map_err(sql_err)?;
    Ok(())
}

/// How many of the most recent recorded tasks `new` rates at another level
/// than `old`, and how many were tried.
pub(super) fn level_changes(
    conn: &Connection,
    old: &Rubric,
    new: &Rubric,
) -> Result<(usize, usize), String> {
    let mut stmt = conn
        .prepare(
            "SELECT answers, files_changed, steps, declared FROM difficulty_records
             ORDER BY at DESC, run, agent LIMIT ?1",
        )
        .map_err(sql_err)?;
    let rows = stmt
        .query_map([RECENT_TASKS], |r| {
            let declared: Option<String> = r.get(3)?;
            Ok((
                answers(&r.get::<_, String>(0)?, r.get(1)?),
                r.get::<_, i64>(2)?.max(0) as usize,
                declared.as_deref().and_then(Difficulty::parse),
            ))
        })
        .map_err(sql_err)?;
    let (mut changed, mut total) = (0, 0);
    for row in rows {
        let (given, steps, declared) = row.map_err(sql_err)?;
        let level = |rubric: &Rubric| Some(score(rubric, &given, steps).difficulty).max(declared);
        total += 1;
        changed += usize::from(level(old) != level(new));
    }
    Ok((changed, total))
}

/// The answers of a stored row.
pub(super) fn answers(json: &str, files_changed: i64) -> Answers {
    Answers {
        answers: serde_json::from_str(json).unwrap_or_default(),
        files_changed: files_changed.max(0) as u64,
    }
}

/// `open_design 4 → 3, hard_from 8 → 9`: every number that differs.
fn difference(old: &Rubric, new: &Rubric) -> String {
    let before: std::collections::BTreeMap<_, _> = old.values().into_iter().collect();
    let parts: Vec<_> = new
        .values()
        .into_iter()
        .filter_map(|(key, to)| {
            let from = before.get(&key)?;
            (*from != to).then(|| format!("{key} {from} → {to}"))
        })
        .collect();
    parts.join(", ")
}

/// What the user should know about `new` before relying on it.
fn warnings(old: &Rubric, new: &Rubric) -> Vec<String> {
    let mut out = Vec::new();
    let points = |r: &Rubric, id: &str| r.questions.iter().find(|q| q.id == id).map(|q| q.points);
    let alone_easy =
        |r: &Rubric, id: &str| points(r, id).is_some_and(|p| r.level(p) == Difficulty::Easy);
    let built_in = built_in_rubric();
    let easy: Vec<_> = built_in
        .questions
        .iter()
        .filter(|q| built_in.level(q.points) > Difficulty::Easy)
        .map(|q| q.id.as_str())
        .filter(|id| {
            alone_easy(new, id) && !(alone_easy(old, id) && points(old, id) == points(new, id))
        })
        .collect();
    if !easy.is_empty() {
        out.push(format!(
            "Warning: work that only answers yes to {} can now rate easy.",
            easy.join(" or ")
        ));
    }
    let steps_level = |n| score(new, &Answers::default(), n).steps_difficulty;
    if (5..=8).any(|n| steps_level(n) != Difficulty::Medium)
        || (9..=12).any(|n| steps_level(n) != Difficulty::Hard)
    {
        out.push(
            "Warning: step points alone no longer rate 5-8 steps medium and 9-12 steps hard; \
             step limits follow the rubric."
                .into(),
        );
    }
    out
}

/// A `/stats difficulty` subcommand that changes something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Apply,
    Dismiss,
    Rollback,
    Set { key: String, value: String },
}

/// Run `change` on the store at `path` for the user. An error changed nothing.
pub(crate) fn change_lines(path: &Path, change: &Change) -> Result<Vec<String>, String> {
    let store = Store::open_with_timeout(path, COMMAND_WAIT)?;
    let tx =
        Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).map_err(sql_err)?;
    let old = active_in(&tx)?;
    let pending: Option<Proposal> = state_json(&tx, "pending")?;
    let new = match change {
        Change::Dismiss => {
            if pending.is_none() {
                return Err("no pending proposal to dismiss".into());
            }
            set_state_json(&tx, "pending", None)?;
            tx.commit().map_err(sql_err)?;
            return Ok(vec![format!(
                "Proposal dismissed; rubric v{} stays active.",
                old.version
            )]);
        }
        Change::Set { key, value } => {
            let value = value
                .parse()
                .ok()
                .filter(|v| *v <= MAX_VALUE)
                .ok_or_else(|| format!("`{value}` is not a whole number from 0 to {MAX_VALUE}"))?;
            let new = old.with_value(key, value)?;
            if new == old {
                return Err(format!("{key} is already {value}"));
            }
            add_version(&tx, &old, new, "manual")?
        }
        Change::Apply => {
            let p = pending.as_ref().ok_or("no pending proposal to apply")?;
            if p.rubric != old.version {
                return Err(format!(
                    "the pending proposal was made against v{}, but v{} is active; dismiss it",
                    p.rubric, old.version
                ));
            }
            let mut new = old.clone();
            for c in &p.changes {
                new = new.with_value(&c.id, c.to)?;
            }
            add_version(&tx, &old, new, "calibration")?
        }
        Change::Rollback => {
            let parent: Option<u32> = tx
                .query_row(
                    "SELECT parent FROM difficulty_rubrics WHERE version = ?1",
                    [old.version],
                    |r| r.get(0),
                )
                .optional()
                .map_err(sql_err)?
                .flatten();
            let parent = parent
                .ok_or_else(|| format!("v{} has no previous version to return to", old.version))?;
            stored_version(&tx, parent)?
        }
    };
    tx.execute(
        "INSERT INTO difficulty_state (id, active) VALUES (1, ?1)
         ON CONFLICT(id) DO UPDATE SET active = excluded.active, pending = NULL",
        [new.version],
    )
    .map_err(sql_err)?;
    let (changed, total) = level_changes(&tx, &old, &new)?;
    tx.commit().map_err(sql_err)?;

    let mut out = vec![
        format!(
            "Rubric v{} is now active (was v{}): {}.",
            new.version,
            old.version,
            difference(&old, &new)
        ),
        format!(
            "{changed} of the {total} most recent recorded tasks would change level. \
             Stored tasks keep their rating."
        ),
    ];
    out.extend(warnings(&old, &new));
    if let (Some(p), false) = (&pending, *change == Change::Apply) {
        out.push(format!(
            "The pending proposal was made against v{} and was dropped.",
            p.rubric
        ));
    }
    out.push(
        "The orchestrator's prompt is rebuilt before its next turn, so its prompt cache \
         restarts once."
            .into(),
    );
    set_active_rubric(new);
    Ok(out)
}

/// Store `new` as the next version after `old`, which it replaces.
fn add_version(
    tx: &Transaction<'_>,
    old: &Rubric,
    mut new: Rubric,
    source: &str,
) -> Result<Rubric, String> {
    let now = chrono::Utc::now().timestamp_millis();
    let insert =
        |rubric: &Rubric, parent: Option<u32>, source: &str, change: &str| {
            tx.execute(
            "INSERT OR IGNORE INTO difficulty_rubrics (version, parent, at, source, change, rubric)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![rubric.version, parent, now, source, change, to_json(rubric)?],
        )
        .map_err(sql_err)
        };
    insert(&built_in_rubric(), None, "built-in", "")?;
    let last: u32 = tx
        .query_row("SELECT MAX(version) FROM difficulty_rubrics", [], |r| {
            r.get(0)
        })
        .map_err(sql_err)?;
    new.version = last + 1;
    insert(&new, Some(old.version), source, &difference(old, &new))?;
    Ok(new)
}

/// Lines of `/stats difficulty history`, newest first.
pub(super) fn history_lines(conn: &Connection) -> Result<Vec<String>, String> {
    let active = active_in(conn)?.version;
    let mut stmt = conn
        .prepare(
            "SELECT version, parent, at, source, change FROM difficulty_rubrics
             ORDER BY version DESC",
        )
        .map_err(sql_err)?;
    let rows = stmt
        .query_map([], |r| {
            let (version, parent): (u32, Option<u32>) = (r.get(0)?, r.get(1)?);
            let (at, source, change): (i64, String, String) = (r.get(2)?, r.get(3)?, r.get(4)?);
            let mark = if version == active { " (active)" } else { "" };
            Ok(match parent {
                Some(p) => format!(
                    "v{version}{mark} · {} · {source} · from v{p}: {change}",
                    super::outcome::local_day(at)
                ),
                None => built_in_line(mark),
            })
        })
        .map_err(sql_err)?;
    let mut out = vec!["Difficulty rubric versions".to_string()];
    for row in rows {
        out.push(row.map_err(sql_err)?);
    }
    if out.len() == 1 {
        out.push(built_in_line(" (active)"));
    }
    Ok(out)
}

fn built_in_line(mark: &str) -> String {
    format!(
        "v{}{mark} · with nanopi · built-in · the default points",
        built_in_rubric().version
    )
}

#[cfg(test)]
pub(super) mod tests;
