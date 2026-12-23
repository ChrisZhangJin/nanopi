//! Deterministic idle-model rotation, kept in `stats.db` so that counters
//! survive restarts and are shared by concurrent agents.
//!
//! Every N-th committed eligible dispatch of a preference is an opportunity to
//! give a new or long idle model the task instead of the best ranked one.
//! An opportunity nobody qualifies for is spent, never saved up.
//!
//! [`commit_dispatch`] is the entry point. It decides and records in one
//! write transaction, so call it once, for a real dispatch, after every
//! eligibility gate: there is no preview.

use std::path::Path;
use std::time::Duration;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

use super::sql_err;
use super::tool_durations::Store;
use crate::agent::difficulty::Difficulty;
use crate::config::{RoutingPolicy, WorkPreference};
use crate::worker_routing::Scored;

/// Additive tables; like `goal_tags` they need no `SCHEMA_VERSION` bump.
const ROTATION_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS rotation_policies (
    policy TEXT PRIMARY KEY,
    since_opportunity INTEGER NOT NULL,
    prefer_new INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS rotation_models (
    account TEXT NOT NULL,
    model TEXT NOT NULL,
    last_dispatch_ms INTEGER NOT NULL,
    PRIMARY KEY (account, model));
CREATE TABLE IF NOT EXISTS rotation_dispatches (
    dispatch_id TEXT PRIMARY KEY,
    account TEXT NOT NULL,
    model TEXT NOT NULL,
    at INTEGER NOT NULL);";

/// How long a dispatch id is remembered, so that a retry is not counted.
const DISPATCH_ID_RETENTION_MS: i64 = 30 * 86_400_000;
const HOUR_MS: u64 = 3_600_000;
/// Dispatches commit on an async thread, so a locked store may hold them up
/// only briefly; the ordinary pick stands after that.
const BUSY_TIMEOUT: Duration = Duration::from_secs(1);

/// Create the rotation tables if the store lacks them.
pub(super) fn ensure_tables(conn: &rusqlite::Connection) -> Result<(), String> {
    let present: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table'
             AND name IN ('rotation_policies', 'rotation_models', 'rotation_dispatches')",
            [],
            |r| r.get(0),
        )
        .map_err(sql_err)?;
    if present < 3 {
        conn.execute_batch(ROTATION_SCHEMA).map_err(sql_err)?;
    }
    Ok(())
}

/// One model the dispatcher could really use now.
#[derive(Debug, Clone, PartialEq)]
pub struct RotationCandidate {
    pub account: String,
    pub model: String,
    pub score: f64,
    /// Any positive load bars the model from rotation.
    pub load: f64,
    /// `false` bars the model from rotation: it is unhealthy, or the caller
    /// keeps it only as the ordinary pick.
    pub healthy: bool,
}

impl RotationCandidate {
    pub fn from_scored(account: &str, model: &str, scored: &Scored) -> Self {
        Self {
            account: account.into(),
            model: model.into(),
            score: scored.total,
            load: scored.load,
            healthy: scored.severe.is_none() && scored.components.health > 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RotationRequest<'a> {
    /// Unique per real dispatch; retries of it reuse the same id.
    pub dispatch_id: &'a str,
    pub preference: WorkPreference,
    pub difficulty: Difficulty,
    /// The eligible (and, for Economy, economy-filtered) pool, best ranked
    /// first: index 0 is the ordinary pick.
    pub candidates: &'a [RotationCandidate],
    pub now_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickKind {
    /// The best ranked candidate.
    Ordinary,
    /// Rotated to a model that was never used.
    New,
    /// Rotated to the longest idle model.
    Overdue,
    /// This dispatch id was committed before; nothing was counted. The index
    /// is the committed model's, or 0 if it has left the pool.
    Replayed,
    /// The history could not be used: ordinary pick, nothing recorded.
    Unavailable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationPick {
    /// Index into [`RotationRequest::candidates`].
    pub index: usize,
    pub kind: PickKind,
    /// Set when this dispatch was counted.
    pub counter: Option<RotationCounter>,
}

/// Where a counted dispatch stood against its preference's interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RotationCounter {
    /// Counted dispatches since the last opportunity, this one included.
    pub count: u32,
    /// An opportunity arises when `count` reaches this.
    pub interval: u32,
    /// Idle age of an overdue pick.
    pub idle_ms: Option<u64>,
}

fn ordinary(kind: PickKind) -> RotationPick {
    RotationPick {
        index: 0,
        kind,
        counter: None,
    }
}

fn policy_key(preference: WorkPreference) -> &'static str {
    match preference {
        WorkPreference::Auto => "auto",
        WorkPreference::Economy => "economy",
        WorkPreference::HighQuality => "high_quality",
    }
}

/// Whether this dispatch counts towards a rotation: never Hard, and High
/// Quality only Easy.
fn counts(preference: WorkPreference, difficulty: Difficulty) -> bool {
    match preference {
        WorkPreference::HighQuality => difficulty == Difficulty::Easy,
        WorkPreference::Auto | WorkPreference::Economy => difficulty < Difficulty::Hard,
    }
}

/// Pick the model for a real dispatch and record it. `None` only for an empty
/// pool. With rotation disabled the store is not touched; a missing or failing
/// store yields the ordinary pick and [`PickKind::Unavailable`]. `path` comes
/// from the caller (`None`: no stats store).
pub fn commit_dispatch(
    path: Option<&Path>,
    policy: &RoutingPolicy,
    request: &RotationRequest<'_>,
) -> Option<RotationPick> {
    commit_within(path, policy, request, BUSY_TIMEOUT)
}

/// [`commit_dispatch`], waiting at most `busy` on a locked store.
fn commit_within(
    path: Option<&Path>,
    policy: &RoutingPolicy,
    request: &RotationRequest<'_>,
    busy: Duration,
) -> Option<RotationPick> {
    if request.candidates.is_empty() {
        return None;
    }
    if !policy.idle_rotation {
        return Some(ordinary(PickKind::Ordinary));
    }
    // A store nobody has written yet has no history: do not create it here,
    // or every model would look new.
    let Some(path) = path.filter(|p| p.is_file()) else {
        return Some(ordinary(PickKind::Unavailable("no stats store".into())));
    };
    let result = Store::open_with_timeout(path, busy)
        .and_then(|store| store.commit_rotation(policy, request));
    Some(result.unwrap_or_else(|e| ordinary(PickKind::Unavailable(e))))
}

impl Store {
    fn commit_rotation(
        &self,
        policy: &RoutingPolicy,
        request: &RotationRequest<'_>,
    ) -> Result<RotationPick, String> {
        // IMMEDIATE takes the write lock before the first read, so no two
        // dispatches decide from the same state. Dropping it rolls back.
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        let replayed: Option<(String, String)> = tx
            .query_row(
                "SELECT account, model FROM rotation_dispatches WHERE dispatch_id = ?1",
                [request.dispatch_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(sql_err)?;
        if let Some((account, model)) = replayed {
            let index = request
                .candidates
                .iter()
                .position(|c| c.account == account && c.model == model)
                .unwrap_or(0);
            return Ok(RotationPick {
                index,
                kind: PickKind::Replayed,
                counter: None,
            });
        }
        let pick = if counts(request.preference, request.difficulty) {
            self.count_and_pick(&tx, policy, request)?
        } else {
            ordinary(PickKind::Ordinary)
        };
        // Stamp every dispatch: a model with a run in flight is neither new
        // nor idle, whatever its completed history says.
        let chosen = &request.candidates[pick.index];
        tx.execute(
            "INSERT INTO rotation_models (account, model, last_dispatch_ms) VALUES (?1, ?2, ?3)
             ON CONFLICT(account, model) DO UPDATE SET
                last_dispatch_ms = MAX(last_dispatch_ms, excluded.last_dispatch_ms)",
            params![chosen.account, chosen.model, request.now_ms],
        )
        .map_err(sql_err)?;
        tx.execute(
            "DELETE FROM rotation_dispatches WHERE at < ?1",
            [request.now_ms.saturating_sub(DISPATCH_ID_RETENTION_MS)],
        )
        .map_err(sql_err)?;
        tx.execute(
            "INSERT INTO rotation_dispatches (dispatch_id, account, model, at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                request.dispatch_id,
                chosen.account,
                chosen.model,
                request.now_ms
            ],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(pick)
    }

    fn count_and_pick(
        &self,
        tx: &Transaction<'_>,
        policy: &RoutingPolicy,
        request: &RotationRequest<'_>,
    ) -> Result<RotationPick, String> {
        let key = policy_key(request.preference);
        let mode = policy.mode(request.preference);
        let (since, mut prefer_new): (i64, bool) = tx
            .query_row(
                "SELECT since_opportunity, prefer_new FROM rotation_policies WHERE policy = ?1",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(sql_err)?
            .unwrap_or((0, true));
        let mut since = since.saturating_add(1);
        let mut pick = ordinary(PickKind::Ordinary);
        let count = u32::try_from(since).unwrap_or(u32::MAX);
        let mut idle = None;
        if since >= i64::from(mode.rotation_interval) {
            since = 0;
            let idle_ms = mode.idle_hours.saturating_mul(HOUR_MS);
            if let Some((rotated, age)) = self.rotation_choice(tx, request, idle_ms, prefer_new)? {
                idle = age;
                prefer_new = rotated.kind != PickKind::New;
                pick = rotated;
            }
        }
        tx.execute(
            "INSERT INTO rotation_policies (policy, since_opportunity, prefer_new)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(policy) DO UPDATE SET
                since_opportunity = excluded.since_opportunity,
                prefer_new = excluded.prefer_new",
            params![key, since, prefer_new],
        )
        .map_err(sql_err)?;
        pick.counter = Some(RotationCounter {
            count,
            interval: mode.rotation_interval,
            idle_ms: idle,
        });
        Ok(pick)
    }

    /// The new or overdue candidate to rotate to, from the preferred class
    /// when it has one.
    fn rotation_choice(
        &self,
        tx: &Transaction<'_>,
        request: &RotationRequest<'_>,
        idle_ms: u64,
        prefer_new: bool,
    ) -> Result<Option<(RotationPick, Option<u64>)>, String> {
        let completed = self.query_worker_last_used().map_err(sql_err)?;
        let mut stamp = tx
            .prepare(
                "SELECT last_dispatch_ms FROM rotation_models WHERE account = ?1 AND model = ?2",
            )
            .map_err(sql_err)?;
        // (index, idle age; `None` = never used)
        let mut pool: Vec<(usize, Option<u64>)> = Vec::new();
        for (index, c) in request.candidates.iter().enumerate() {
            if !c.healthy || c.load > 0.0 || !c.load.is_finite() || !c.score.is_finite() {
                continue;
            }
            let dispatched: Option<i64> = stamp
                .query_row([&c.account, &c.model], |r| r.get(0))
                .optional()
                .map_err(sql_err)?;
            let last = completed
                .get(&(c.account.clone(), c.model.clone()))
                .copied()
                .max(dispatched);
            let age = last.map(|at| request.now_ms.saturating_sub(at).max(0) as u64);
            if age.is_none_or(|age| age >= idle_ms) {
                pool.push((index, age));
            }
        }
        // Longest idle, then score, then account and model. New models all
        // have no age, so score and id order them.
        pool.sort_by(|&(a, age_a), &(b, age_b)| {
            let (a, b) = (&request.candidates[a], &request.candidates[b]);
            age_b
                .cmp(&age_a)
                .then_with(|| b.score.total_cmp(&a.score))
                .then_with(|| (&a.account, &a.model).cmp(&(&b.account, &b.model)))
        });
        let new = pool.iter().find(|(_, age)| age.is_none());
        let overdue = pool.iter().find(|(_, age)| age.is_some());
        let chosen = if prefer_new {
            new.or(overdue)
        } else {
            overdue.or(new)
        };
        Ok(chosen.map(|&(index, age)| {
            let kind = if age.is_none() {
                PickKind::New
            } else {
                PickKind::Overdue
            };
            let pick = RotationPick {
                index,
                kind,
                counter: None,
            };
            (pick, age)
        }))
    }
}

#[cfg(test)]
mod tests;
