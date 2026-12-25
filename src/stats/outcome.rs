//! Dispatch outcomes and daily usage (v0.19 smart auto routing, phase 1a;
//! design: `docs/design/smart-auto-routing.md` §5.1, §5.2, §5.4, §12).
//!
//! * `dispatch_outcomes`: one row per finished worker dispatch, keyed by
//!   `(run, agent)` so a backfill can rerun idempotently. `score` is the
//!   §5.1 result r ∈ [0,1]; NULL means "not a sample" (user stop,
//!   interrupted, account-level provider fault, unknown stop source).
//! * `usage_daily`: token and request totals per local day, account and
//!   model, for the balance estimate of providers without a balance API.
//!
//! The dispatcher writes through [`add_usage_in_background`] and
//! [`mark_superseded_in_background`]; both never block or fail the caller.

use rusqlite::params;

use super::tool_durations::Store;

/// Outcomes older than this are dropped on write (§5.2).
pub const OUTCOME_RETENTION_DAYS: i64 = 180;
/// At most this many outcome rows are kept; the oldest go first.
pub const OUTCOME_MAX_ROWS: i64 = 20_000;
/// Default decay half-life of [`Store::outcome_stats`] (§5.4).
pub const OUTCOME_HALF_LIFE_DAYS: f64 = 30.0;
/// Multiplier applied once to a superseded dispatch's score (§5.1, §5.3).
pub const SUPERSEDED_FACTOR: f64 = 0.3;
/// Upper bound of a plausible dispatch duration for the usage averages in
/// [`Store::outcome_stats`]. Six hours is far above any real run yet far
/// below the stuck rows seen in the wild (a record with `tokens = 0` and
/// `duration_ms = 10_800_000` made one model look 3 h slow and poisoned
/// its token average); a row outside `0 < duration_ms <= 6 h` is ignored
/// for averages only — it still counts for `n` and the success weights,
/// because a stuck run is still an outcome.
pub const MAX_PLAUSIBLE_DURATION_MS: f64 = 6.0 * 3_600_000.0;

const DAY_MS: f64 = 86_400_000.0;

/// Schema v3: dispatch outcomes and daily usage.
pub(super) const OUTCOMES_V3: &str = "CREATE TABLE IF NOT EXISTS dispatch_outcomes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run TEXT NOT NULL,
    agent TEXT NOT NULL,
    at INTEGER NOT NULL,
    account TEXT NOT NULL,
    model TEXT NOT NULL,
    difficulty TEXT NOT NULL,
    steps_total INTEGER NOT NULL,
    steps_done INTEGER NOT NULL,
    state TEXT NOT NULL,
    worktree_outcome TEXT,
    checks_failed INTEGER NOT NULL DEFAULT 0,
    stop_by TEXT,
    provider_fault INTEGER NOT NULL DEFAULT 0,
    superseded_by TEXT,
    score REAL,
    turns INTEGER NOT NULL DEFAULT 0,
    tokens INTEGER NOT NULL DEFAULT 0,
    duration_ms INTEGER NOT NULL DEFAULT 0,
    cache_hits INTEGER NOT NULL DEFAULT 0,
    cache_input INTEGER NOT NULL DEFAULT 0,
    UNIQUE (run, agent));
CREATE INDEX IF NOT EXISTS dispatch_outcomes_model ON dispatch_outcomes(account, model, difficulty, at);
CREATE INDEX IF NOT EXISTS dispatch_outcomes_at ON dispatch_outcomes(at);
CREATE TABLE IF NOT EXISTS usage_daily (
    day TEXT NOT NULL,
    account TEXT NOT NULL,
    model TEXT NOT NULL,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    requests INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, account, model));";

use super::{clamp_i64, sql_err};

/// Schema v4: the dispatch's task tag (design §6.1); NULL on older rows.
/// Idempotent: adds the column only when it is missing.
pub(super) fn add_tag_column(conn: &rusqlite::Connection) -> Result<(), String> {
    let has = conn
        .prepare("SELECT 1 FROM pragma_table_info('dispatch_outcomes') WHERE name = 'tag'")
        .and_then(|mut s| s.exists([]))
        .map_err(sql_err)?;
    if !has {
        conn.execute_batch(
            "ALTER TABLE dispatch_outcomes ADD COLUMN tag TEXT;
             CREATE INDEX IF NOT EXISTS dispatch_outcomes_tag ON dispatch_outcomes(tag, at);",
        )
        .map_err(sql_err)?;
    }
    Ok(())
}

/// Every goal tag a dispatcher has ever generated (todo 0.19.1 #3): all
/// goals of a dispatch, not just the first, recorded at dispatch time —
/// independently of whether the worker succeeds. Existing v4 stores gain
/// it on a write-capable open without a `SCHEMA_VERSION` bump.
const GOAL_TAGS: &str = "CREATE TABLE IF NOT EXISTS goal_tags (
    tag TEXT PRIMARY KEY,
    first_seen_ms INTEGER NOT NULL,
    last_seen_ms INTEGER NOT NULL);";

/// Create the `goal_tags` table if the store lacks it (see [`GOAL_TAGS`]).
pub(super) fn ensure_goal_tags(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute_batch(GOAL_TAGS).map_err(sql_err)
}

/// One task tag seen in `dispatch_outcomes` (design §6.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagCount {
    pub tag: String,
    pub count: u64,
    /// Most recent use, ms since the epoch.
    pub last_at: i64,
}

/// Recent outcome of one model on one task tag (design §6.4).
#[derive(Debug, Clone, PartialEq)]
pub struct TagOutcome {
    pub account: String,
    pub model: String,
    pub tag: String,
    pub w_succ: f64,
    pub w_fail: f64,
    pub n: u64,
}

/// One finished dispatch. `score` is stored as given (normally
/// [`outcome_score`] of the other fields; already ×0.3 when the row arrives
/// with `superseded_by` set).
#[derive(Debug, Clone, PartialEq)]
pub struct OutcomeRow {
    pub run: String,
    pub agent: String,
    /// End time, ms since the epoch.
    pub at: i64,
    pub account: String,
    pub model: String,
    pub difficulty: String,
    pub steps_total: u32,
    pub steps_done: u32,
    pub state: String,
    pub worktree_outcome: Option<String>,
    pub checks_failed: u32,
    /// `orchestrator` | `user` | `watchdog` | None (unknown).
    pub stop_by: Option<String>,
    pub provider_fault: bool,
    pub superseded_by: Option<String>,
    pub score: Option<f64>,
    pub turns: u64,
    pub tokens: u64,
    pub duration_ms: u64,
    pub cache_hits: u64,
    pub cache_input: u64,
    /// The task tag (first goal's, normalised); None for untagged or old rows.
    pub tag: Option<String>,
}

/// Decay-weighted outcome totals of one `(account, model, difficulty)`.
#[derive(Debug, Clone, PartialEq)]
pub struct OutcomeAgg {
    pub account: String,
    pub model: String,
    pub difficulty: String,
    /// Σ w·score, w = 0.5^(age / half-life).
    pub w_succ: f64,
    /// Σ w·(1 − score).
    pub w_fail: f64,
    /// Raw sample count (rows with a non-NULL score).
    pub n: u64,
    pub avg_turns: f64,
    pub avg_tokens: f64,
    pub avg_duration_ms: f64,
    /// Mean `cache_input` tokens over the same plausible rows as
    /// `avg_tokens` (a share of it); 0 when none.
    pub avg_cache_input: f64,
}

/// Where an outcome row's `(account, model)` came from, as far as the row
/// itself can tell (todo 0.19.1 #6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeIdentity {
    /// A concrete account and model.
    Known,
    /// A fixture identity the integration tests dispatch to
    /// (`tests/it/agent_spawn.rs`); proven to have leaked into a real store.
    Test,
    /// The account or model is missing (`""` / `(inherit)`). Source not
    /// established: NOT assumed to be test data, only not attributable.
    Unknown,
}

/// The exact `(account, model)` pairs the integration tests use. Matched
/// whole, never by substring, so a real model name is never caught.
const TEST_IDENTITIES: [(&str, &str); 2] = [("fixture", "fake-model"), ("beta", "org/fake-worker")];

/// Classify `(account, model)`; see [`OutcomeIdentity`].
pub fn outcome_identity(account: &str, model: &str) -> OutcomeIdentity {
    let (account, model) = (account.trim(), model.trim());
    if account.is_empty() || model.is_empty() || model == "(inherit)" {
        OutcomeIdentity::Unknown
    } else if TEST_IDENTITIES.contains(&(account, model)) {
        OutcomeIdentity::Test
    } else {
        OutcomeIdentity::Known
    }
}

/// Whether routing may learn from rows of `(account, model)`: only known
/// identities. Test and unknown rows stay in the store and in
/// `/stats outcomes` (labelled), but never score a candidate.
pub fn routable_identity(account: &str, model: &str) -> bool {
    outcome_identity(account, model) == OutcomeIdentity::Known
}

/// Token and request totals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageTotals {
    pub input: u64,
    pub output: u64,
    pub requests: u64,
}

/// The §5.1 result score of one dispatch, before any supersede penalty.
/// `None`: not a sample (user stop, `interrupted`, account-level provider
/// fault, a stop with unknown source, or a non-terminal state).
///
/// Order: exclusions; `failed` / orchestrator or watchdog stop → 0;
/// worktree `verify_failed` / `conflict` / `error` or failed checks → 0.2;
/// `done` with every step submitted → 1.0; `done` / `limit_reached` with
/// k of n steps → 0.5·k/n (0 for k = 0).
pub fn outcome_score(
    state: &str,
    steps_done: u32,
    steps_total: u32,
    worktree_outcome: Option<&str>,
    checks_failed: u32,
    stop_by: Option<&str>,
    provider_fault: bool,
) -> Option<f64> {
    if provider_fault || state == "interrupted" || stop_by == Some("user") {
        return None;
    }
    match state {
        "failed" => return Some(0.0),
        "stopped" => {
            return match stop_by {
                Some("orchestrator") | Some("watchdog") => Some(0.0),
                _ => None,
            }
        }
        "done" | "limit_reached" => {}
        _ => return None,
    }
    if matches!(
        worktree_outcome,
        Some("verify_failed" | "conflict" | "error")
    ) {
        return Some(0.2);
    }
    let all_steps = steps_total == 0 || steps_done >= steps_total;
    if state == "done" && all_steps {
        return Some(if checks_failed > 0 { 0.2 } else { 1.0 });
    }
    if steps_total == 0 || steps_done == 0 {
        return Some(0.0);
    }
    Some(0.5 * f64::from(steps_done.min(steps_total)) / f64::from(steps_total))
}

impl Store {
    /// Insert one outcome, replacing an earlier row of the same
    /// `(run, agent)`. A row already marked superseded stays superseded and
    /// the incoming score (if it has no `superseded_by` itself) gets the
    /// ×0.3 penalty, so a rerun backfill never undoes a supersede. Then
    /// drops rows past retention or over the row cap.
    pub fn record_outcome(&mut self, row: &OutcomeRow) -> Result<(), String> {
        let tx = self.conn.transaction().map_err(sql_err)?;
        tx.execute(
            "INSERT INTO dispatch_outcomes (run, agent, at, account, model, difficulty, steps_total, steps_done,
                state, worktree_outcome, checks_failed, stop_by, provider_fault, superseded_by, score,
                turns, tokens, duration_ms, cache_hits, cache_input, tag)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?22)
             ON CONFLICT(run, agent) DO UPDATE SET
                at = excluded.at, account = excluded.account, model = excluded.model,
                difficulty = excluded.difficulty, steps_total = excluded.steps_total,
                steps_done = excluded.steps_done, state = excluded.state,
                worktree_outcome = excluded.worktree_outcome, checks_failed = excluded.checks_failed,
                stop_by = excluded.stop_by, provider_fault = excluded.provider_fault,
                score = CASE
                    WHEN dispatch_outcomes.superseded_by IS NOT NULL AND excluded.superseded_by IS NULL
                    THEN excluded.score * ?21
                    ELSE excluded.score END,
                superseded_by = COALESCE(excluded.superseded_by, dispatch_outcomes.superseded_by),
                turns = excluded.turns, tokens = excluded.tokens, duration_ms = excluded.duration_ms,
                cache_hits = excluded.cache_hits, cache_input = excluded.cache_input,
                tag = excluded.tag",
            params![
                row.run,
                row.agent,
                row.at,
                row.account,
                row.model,
                row.difficulty,
                row.steps_total,
                row.steps_done,
                row.state,
                row.worktree_outcome,
                row.checks_failed,
                row.stop_by,
                row.provider_fault as i64,
                row.superseded_by,
                row.score,
                clamp_i64(row.turns),
                clamp_i64(row.tokens),
                clamp_i64(row.duration_ms),
                clamp_i64(row.cache_hits),
                clamp_i64(row.cache_input),
                SUPERSEDED_FACTOR,
                row.tag,
            ],
        )
        .map_err(sql_err)?;
        let cutoff = row.at.saturating_sub(OUTCOME_RETENTION_DAYS * 86_400_000);
        tx.execute(
            "DELETE FROM dispatch_outcomes WHERE at < ?1",
            params![cutoff],
        )
        .map_err(sql_err)?;
        tx.execute(
            "DELETE FROM dispatch_outcomes WHERE id <= COALESCE(
                (SELECT id FROM dispatch_outcomes ORDER BY id DESC LIMIT 1 OFFSET ?1), 0)",
            params![OUTCOME_MAX_ROWS],
        )
        .map_err(sql_err)?;
        tx.commit().map_err(sql_err)
    }

    /// Mark `(run, agent)` as redone by `by` and multiply its score by 0.3.
    /// Idempotent: only the first mark changes anything. Returns whether a
    /// row was changed (false: unknown or already superseded).
    pub fn mark_superseded(&mut self, run: &str, agent: &str, by: &str) -> Result<bool, String> {
        let n = self
            .conn
            .execute(
                "UPDATE dispatch_outcomes SET superseded_by = ?3, score = score * ?4
                 WHERE run = ?1 AND agent = ?2 AND superseded_by IS NULL",
                params![run, agent, by, SUPERSEDED_FACTOR],
            )
            .map_err(sql_err)?;
        Ok(n > 0)
    }

    /// The stored row of `(run, agent)`, if any.
    pub fn outcome(&self, run: &str, agent: &str) -> Result<Option<OutcomeRow>, String> {
        use rusqlite::OptionalExtension;
        let u = |r: &rusqlite::Row<'_>, i: usize| r.get::<_, i64>(i).map(|v| v.max(0) as u64);
        self.conn
            .query_row(
                "SELECT run, agent, at, account, model, difficulty, steps_total, steps_done, state,
                    worktree_outcome, checks_failed, stop_by, provider_fault, superseded_by, score,
                    turns, tokens, duration_ms, cache_hits, cache_input, tag
                 FROM dispatch_outcomes WHERE run = ?1 AND agent = ?2",
                params![run, agent],
                |r| {
                    Ok(OutcomeRow {
                        run: r.get(0)?,
                        agent: r.get(1)?,
                        at: r.get(2)?,
                        account: r.get(3)?,
                        model: r.get(4)?,
                        difficulty: r.get(5)?,
                        steps_total: r.get(6)?,
                        steps_done: r.get(7)?,
                        state: r.get(8)?,
                        worktree_outcome: r.get(9)?,
                        checks_failed: r.get(10)?,
                        stop_by: r.get(11)?,
                        provider_fault: r.get::<_, i64>(12)? != 0,
                        superseded_by: r.get(13)?,
                        score: r.get(14)?,
                        turns: u(r, 15)?,
                        tokens: u(r, 16)?,
                        duration_ms: u(r, 17)?,
                        cache_hits: u(r, 18)?,
                        cache_input: u(r, 19)?,
                        tag: r.get(20)?,
                    })
                },
            )
            .optional()
            .map_err(sql_err)
    }

    /// Decay-weighted totals per `(account, model, difficulty)` over the
    /// rows with a score: w = 0.5^(age / `half_life_days`), age clamped at
    /// 0 for future rows. Sorted by account, model, difficulty.
    pub fn outcome_stats(
        &self,
        now_ms: i64,
        half_life_days: f64,
    ) -> Result<Vec<OutcomeAgg>, String> {
        self.query_outcome_stats(now_ms, half_life_days)
            .map_err(sql_err)
    }

    /// Latest worker completion with recorded token usage, across difficulties.
    /// Zero-token rows include pre-dispatch synthetic failures, so are omitted.
    pub(crate) fn query_worker_last_used(
        &self,
    ) -> rusqlite::Result<std::collections::BTreeMap<(String, String), i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT account, model, MAX(at) FROM dispatch_outcomes WHERE tokens > 0 GROUP BY account, model",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        let mut out = std::collections::BTreeMap::new();
        for row in rows {
            let (account, model, at) = row?;
            if routable_identity(&account, &model) {
                out.insert((account, model), at);
            }
        }
        Ok(out)
    }

    pub(crate) fn query_outcome_stats(
        &self,
        now_ms: i64,
        half_life_days: f64,
    ) -> rusqlite::Result<Vec<OutcomeAgg>> {
        let mut stmt = self.conn.prepare(
            "SELECT account, model, difficulty, at, score, turns, tokens, duration_ms, cache_input
                 FROM dispatch_outcomes WHERE score IS NOT NULL
                 ORDER BY account, model, difficulty",
        )?;
        let mut rows = stmt.query([])?;
        let half_life = if half_life_days > 0.0 {
            half_life_days
        } else {
            OUTCOME_HALF_LIFE_DAYS
        };
        let mut out: Vec<OutcomeAgg> = Vec::new();
        // (turns, tokens, duration_ms) sums and how many rows are plausible
        // for them: `n` counts every scored row, these only the ones with
        // `tokens > 0` and `0 < duration_ms <= MAX_PLAUSIBLE_DURATION_MS`.
        // Broken rows keep their success weight but never skew the averages
        // routing reads (`measured` treats a 0 average as "no data").
        let mut sums = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        let mut plausible = 0.0f64;
        let finish = |agg: &mut OutcomeAgg, s: (f64, f64, f64, f64), k: f64| {
            // With no plausible row k is 0: leave the averages at 0 so
            // routing falls back instead of using a poisoned mean.
            let d = if k > 0.0 { k } else { 1.0 };
            agg.avg_turns = s.0 / d;
            agg.avg_tokens = s.1 / d;
            agg.avg_duration_ms = s.2 / d;
            agg.avg_cache_input = s.3 / d;
        };
        while let Some(r) = rows.next()? {
            let (account, model, difficulty): (String, String, String) =
                (r.get(0)?, r.get(1)?, r.get(2)?);
            let at: i64 = r.get(3)?;
            let score = r.get::<_, f64>(4)?.clamp(0.0, 1.0);
            let num = |i: usize| r.get::<_, i64>(i).map(|v| v.max(0) as f64);
            let (turns, tokens, dur, cache) = (num(5)?, num(6)?, num(7)?, num(8)?);
            let same = out.last().is_some_and(|a| {
                a.account == account && a.model == model && a.difficulty == difficulty
            });
            if !same {
                if let Some(prev) = out.last_mut() {
                    finish(prev, sums, plausible);
                }
                sums = (0.0, 0.0, 0.0, 0.0);
                plausible = 0.0;
                out.push(OutcomeAgg {
                    account,
                    model,
                    difficulty,
                    w_succ: 0.0,
                    w_fail: 0.0,
                    n: 0,
                    avg_turns: 0.0,
                    avg_tokens: 0.0,
                    avg_duration_ms: 0.0,
                    avg_cache_input: 0.0,
                });
            }
            let age_days = (now_ms.saturating_sub(at)).max(0) as f64 / DAY_MS;
            let w = 0.5f64.powf(age_days / half_life);
            let agg = out.last_mut().expect("pushed above");
            agg.w_succ += w * score;
            agg.w_fail += w * (1.0 - score);
            agg.n += 1;
            // Averages ignore rows that cannot be true: no tokens (a
            // stuck or broken record) or a non-positive or absurdly long
            // duration. Success weights above count them all.
            if tokens > 0.0 && dur > 0.0 && dur <= MAX_PLAUSIBLE_DURATION_MS {
                plausible += 1.0;
                sums.0 += turns;
                sums.1 += tokens;
                sums.2 += dur;
                sums.3 += cache;
            }
        }
        if let Some(last) = out.last_mut() {
            finish(last, sums, plausible);
        }
        Ok(out)
    }

    /// Task tags seen in `dispatch_outcomes`, most used first (ties: most
    /// recent, then name); at most `limit` (design §6.2).
    pub fn tag_counts(&self, limit: usize) -> Result<Vec<TagCount>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT tag, COUNT(*), MAX(at) FROM dispatch_outcomes
                 WHERE tag IS NOT NULL AND tag != ''
                 GROUP BY tag ORDER BY COUNT(*) DESC, MAX(at) DESC, tag LIMIT ?1",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![limit.min(i64::MAX as usize) as i64], |r| {
                Ok(TagCount {
                    tag: r.get(0)?,
                    count: r.get::<_, i64>(1)?.max(0) as u64,
                    last_at: r.get(2)?,
                })
            })
            .map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }

    /// Decay-weighted totals per `(account, model)` on task `tag` (rows with
    /// a score), the same weighting as [`Self::outcome_stats`].
    pub fn tag_outcomes(
        &self,
        tag: &str,
        now_ms: i64,
        half_life_days: f64,
    ) -> rusqlite::Result<Vec<TagOutcome>> {
        let half_life = if half_life_days > 0.0 {
            half_life_days
        } else {
            OUTCOME_HALF_LIFE_DAYS
        };
        let mut stmt = self.conn.prepare(
            "SELECT account, model, at, score FROM dispatch_outcomes
                 WHERE tag = ?1 AND score IS NOT NULL ORDER BY account, model",
        )?;
        let mut rows = stmt.query(params![tag])?;
        let mut out: Vec<TagOutcome> = Vec::new();
        while let Some(r) = rows.next()? {
            let (account, model): (String, String) = (r.get(0)?, r.get(1)?);
            let at: i64 = r.get(2)?;
            let score = r.get::<_, f64>(3)?.clamp(0.0, 1.0);
            if !out
                .last()
                .is_some_and(|o| o.account == account && o.model == model)
            {
                out.push(TagOutcome {
                    account,
                    model,
                    tag: tag.to_string(),
                    w_succ: 0.0,
                    w_fail: 0.0,
                    n: 0,
                });
            }
            let w = 0.5f64.powf((now_ms.saturating_sub(at)).max(0) as f64 / DAY_MS / half_life);
            let o = out.last_mut().expect("pushed above");
            o.w_succ += w * score;
            o.w_fail += w * (1.0 - score);
            o.n += 1;
        }
        Ok(out)
    }

    /// Record the goal tags of one dispatch (todo 0.19.1 #3). Empty or
    /// blank entries are skipped, the rest deduplicated: the first insert
    /// wins (`INSERT OR IGNORE`), a repeat only refreshes `last_seen_ms`.
    /// All tags share one transaction.
    pub fn record_goal_tags(&mut self, tags: &[String], now_ms: i64) -> Result<(), String> {
        let mut seen: Vec<String> = Vec::new();
        let tx = self.conn.transaction().map_err(sql_err)?;
        for tag in tags {
            let Some(tag) = crate::agent::brief::normalize_tag(tag) else {
                continue;
            };
            if seen.contains(&tag) {
                continue;
            }
            seen.push(tag.clone());
            tx.execute(
                "INSERT INTO goal_tags (tag, first_seen_ms, last_seen_ms) VALUES (?1, ?2, ?2)
                 ON CONFLICT(tag) DO UPDATE SET last_seen_ms = excluded.last_seen_ms",
                params![tag, now_ms],
            )
            .map_err(sql_err)?;
        }
        tx.commit().map_err(sql_err)
    }

    /// One-time-safe history backfill of `goal_tags` (todo 0.19.1 #3).
    /// Sources, both explicit tags only (never inferred from text):
    /// * `dispatch_outcomes.tag` of rows whose `(account, model)` is a
    ///   known identity ([`routable_identity`]); test and unknown-identity
    ///   rows are skipped. That column only ever held the first goal's tag.
    /// * `archived`: `(tag, seen_ms)` pairs the caller read from archived
    ///   `plan.json` `goals[].tag` (see
    ///   [`super::outcome_archive::archived_goal_tags`]).
    ///
    /// Tags are normalised and deduplicated (earliest/latest time kept per
    /// tag). Existing rows are never touched (`ON CONFLICT DO NOTHING`), so
    /// a tag a new dispatch already recorded keeps its timestamps and a
    /// rerun changes nothing. Returns the number of rows inserted.
    pub fn backfill_goal_tags(&mut self, archived: &[(String, i64)]) -> Result<usize, String> {
        let mut seen: std::collections::BTreeMap<String, (i64, i64)> =
            std::collections::BTreeMap::new();
        let mut add = |tag: &str, first: i64, last: i64| {
            if let Some(tag) = crate::agent::brief::normalize_tag(tag) {
                let e = seen.entry(tag).or_insert((first, last));
                e.0 = e.0.min(first);
                e.1 = e.1.max(last);
            }
        };
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT tag, account, model, MIN(at), MAX(at) FROM dispatch_outcomes
                     WHERE tag IS NOT NULL AND TRIM(tag) <> ''
                     GROUP BY tag, account, model",
                )
                .map_err(sql_err)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })
                .map_err(sql_err)?;
            for row in rows {
                let (tag, account, model, first, last) = row.map_err(sql_err)?;
                if routable_identity(&account, &model) {
                    add(&tag, first, last);
                }
            }
        }
        for (tag, at) in archived {
            add(tag, *at, *at);
        }
        let tx = self.conn.transaction().map_err(sql_err)?;
        let mut inserted = 0usize;
        for (tag, (first, last)) in &seen {
            inserted += tx
                .execute(
                    "INSERT INTO goal_tags (tag, first_seen_ms, last_seen_ms) VALUES (?1, ?2, ?3)
                     ON CONFLICT(tag) DO NOTHING",
                    params![tag, first, last],
                )
                .map_err(sql_err)?;
        }
        tx.commit().map_err(sql_err)?;
        Ok(inserted)
    }

    /// Known goal tags, most recently used first, at most `limit`
    /// (todo 0.19.1 #3).
    pub fn known_goal_tags(&self, limit: usize) -> Result<Vec<String>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT tag FROM goal_tags ORDER BY last_seen_ms DESC, tag LIMIT ?1")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![limit.min(i64::MAX as usize) as i64], |r| r.get(0))
            .map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }

    /// Add to the `(day, account, model)` usage totals (UPSERT).
    /// `day` is the local date `YYYY-MM-DD` (see [`local_day`]).
    pub fn add_usage(
        &mut self,
        day: &str,
        account: &str,
        model: &str,
        input: u64,
        output: u64,
        requests: u64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO usage_daily (day, account, model, input_tokens, output_tokens, requests)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(day, account, model) DO UPDATE SET
                    input_tokens = input_tokens + excluded.input_tokens,
                    output_tokens = output_tokens + excluded.output_tokens,
                    requests = requests + excluded.requests",
                params![day, account, model, clamp_i64(input), clamp_i64(output), clamp_i64(requests)],
            )
            .map_err(sql_err)?;
        Ok(())
    }

    /// One account's totals over all models for days `>= since_day`.
    pub fn usage_since(&self, account: &str, since_day: &str) -> Result<UsageTotals, String> {
        self.conn
            .query_row(
                "SELECT COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), COALESCE(SUM(requests), 0)
                 FROM usage_daily WHERE account = ?1 AND day >= ?2",
                params![account, since_day],
                usage_totals,
            )
            .map_err(sql_err)
    }

    /// One model's totals of `account` for days `>= since_day`.
    pub fn usage_since_model(
        &self,
        account: &str,
        model: &str,
        since_day: &str,
    ) -> Result<UsageTotals, String> {
        self.conn
            .query_row(
                "SELECT COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), COALESCE(SUM(requests), 0)
                 FROM usage_daily WHERE account = ?1 AND model = ?2 AND day >= ?3",
                params![account, model, since_day],
                usage_totals,
            )
            .map_err(sql_err)
    }

    /// One account's totals per model for days `>= since_day`, sorted by
    /// model.
    pub fn usage_by_model(
        &self,
        account: &str,
        since_day: &str,
    ) -> Result<Vec<(String, UsageTotals)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT SUM(input_tokens), SUM(output_tokens), SUM(requests), model
                 FROM usage_daily WHERE account = ?1 AND day >= ?2 GROUP BY model ORDER BY model",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![account, since_day], |r| {
                Ok((r.get::<_, String>(3)?, usage_totals(r)?))
            })
            .map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }

    /// Every account's totals over all models for days `>= since_day`,
    /// sorted by account.
    pub fn usage_since_by_account(
        &self,
        since_day: &str,
    ) -> Result<Vec<(String, UsageTotals)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT SUM(input_tokens), SUM(output_tokens), SUM(requests), account
                 FROM usage_daily WHERE day >= ?1 GROUP BY account ORDER BY account",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![since_day], |r| {
                Ok((r.get::<_, String>(3)?, usage_totals(r)?))
            })
            .map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }
}

fn usage_totals(r: &rusqlite::Row<'_>) -> rusqlite::Result<UsageTotals> {
    let u = |i: usize| r.get::<_, i64>(i).map(|v| v.max(0) as u64);
    Ok(UsageTotals {
        input: u(0)?,
        output: u(1)?,
        requests: u(2)?,
    })
}

/// The local date `YYYY-MM-DD` of `ms` since the epoch, the `usage_daily` key.
pub fn local_day(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// Run `f` on the default store on a background thread. Failures are debug
/// notes only; never blocks or panics. Under `cfg(test)` nothing runs
/// unless `NANOPI_HOME`/`NANOPI_BASE` is set, so tests never touch the real
/// `~/.nanopi`.
pub(super) fn in_background(
    what: &'static str,
    f: impl FnOnce(&mut Store) -> Result<(), String> + Send + 'static,
) {
    if cfg!(test) && crate::paths::base_override().is_none() {
        return;
    }
    // Tests: only the thread owning the scratch home may write into it.
    #[cfg(test)]
    if !crate::owns_test_home() {
        return;
    }
    // Resolve the store path NOW, on the caller's thread, not inside the
    // spawned one: `$NANOPI_HOME` can change before the thread runs (each
    // test points it at its own scratch home), and a late lookup wrote this
    // row into whatever store the *next* test had open, which then failed
    // with `database is locked` or an unexpected store.
    let Some(path) = super::db_path() else {
        crate::note!("nanopi: debug: stats {what} store: cannot resolve NANOPI_HOME");
        return;
    };
    let spawned = std::thread::Builder::new()
        .name(format!("stats-{what}"))
        .spawn(move || {
            if cfg!(test) && !path.parent().is_some_and(|d| d.exists()) {
                return; // the scratch home it belonged to is already gone
            }
            match Store::open(&path) {
                Ok(mut store) => {
                    if let Err(e) = f(&mut store) {
                        crate::note!("nanopi: debug: stats {what}: {e}");
                    }
                }
                Err(e) => crate::note!("nanopi: debug: stats {what} store: {e}"),
            }
        });
    if let Err(e) = spawned {
        crate::note!("nanopi: debug: stats {what} thread: {e}");
    }
}

/// Add one request batch to today's `usage_daily` row in the background.
pub fn add_usage_in_background(account: &str, model: &str, input: u64, output: u64, requests: u64) {
    if input == 0 && output == 0 && requests == 0 {
        return;
    }
    let (account, model) = (account.to_string(), model.to_string());
    let day = local_day(chrono::Utc::now().timestamp_millis());
    in_background("usage", move |s| {
        s.add_usage(&day, &account, &model, input, output, requests)
    });
}

/// Mark `(run, old)` as redone by `new` in the background. An unknown or
/// already-superseded id is only a debug note.
pub fn mark_superseded_in_background(run: &str, old: &str, new: &str) {
    let (run, old, new) = (run.to_string(), old.to_string(), new.to_string());
    in_background("supersedes", move |s| {
        if !s.mark_superseded(&run, &old, &new)? {
            crate::note!(
                "nanopi: debug: supersedes: no unmarked outcome for {run}/{old} (redone by {new})"
            );
        }
        Ok(())
    });
}

/// Prior strength of [`smoothed_success`]: the prior counts as 4 samples.
pub const PRIOR_STRENGTH: f64 = 4.0;

/// Success rate shrunk towards `prior`:
/// `(w_succ + 4·prior) / (w_succ + w_fail + 4)`. With no samples it is the
/// prior; it moves towards the observed rate as weight accumulates.
pub fn smoothed_success(w_succ: f64, w_fail: f64, prior: f64) -> f64 {
    let (s, f) = (w_succ.max(0.0), w_fail.max(0.0));
    (s + PRIOR_STRENGTH * prior) / (s + f + PRIOR_STRENGTH)
}

/// Prior success rate by model tier: frontier 0.85, mid 0.7, small 0.55,
/// unknown 0.65. Frontier is the curated [`crate::models::is_frontier`]
/// list; other tiers come from the catalogue's `tier` tag.
pub fn tier_prior(model: &str) -> f64 {
    use crate::models::Tier;
    if crate::models::is_frontier(model) {
        return 0.85;
    }
    match crate::models::lookup(model).and_then(|m| m.metadata.tier) {
        Some(Tier::Frontier) => 0.85,
        Some(Tier::Mid) => 0.7,
        Some(Tier::Small) => 0.55,
        None => 0.65,
    }
}

use crate::util::text::fmt_tokens;

pub(super) fn fmt_duration(ms: f64) -> String {
    let s = ms / 1000.0;
    if s < 60.0 {
        format!("{s:.0}s")
    } else if s < 3600.0 {
        format!("{:.0}m", s / 60.0)
    } else {
        format!("{:.1}h", s / 3600.0)
    }
}

/// Widest `account/model` cell of `/stats outcomes`; longer names are cut.
const OUTCOME_NAME_MAX_COLS: usize = 40;

/// `s` padded with spaces to `w` terminal columns (CJK counts double).
fn pad_cols(s: &str, w: usize) -> String {
    let n = unicode_width::UnicodeWidthStr::width(s);
    format!("{s}{}", " ".repeat(w.saturating_sub(n)))
}

/// Lines of `/stats outcomes`: one row per known `(account/model, difficulty)`,
/// grouped by account/model (groups by total n, then rows by n, descending).
/// `filter` matches the full raw `account/model`.
pub fn format_outcome_stats(aggs: &[OutcomeAgg], filter: Option<&str>) -> Vec<String> {
    use crate::mode::agents_strip::display_safe;
    let key = |a: &OutcomeAgg| format!("{}/{}", a.account, a.model);
    let mut rows: Vec<&OutcomeAgg> = aggs
        .iter()
        // Test fixtures and rows missing account/model are not shown.
        .filter(|a| outcome_identity(&a.account, &a.model) == OutcomeIdentity::Known)
        .filter(|a| filter.is_none_or(|f| key(a).contains(f)))
        .collect();
    if rows.is_empty() {
        let what = match filter {
            Some(f) => format!(
                "no dispatch outcomes matching `{}` recorded yet",
                display_safe(f)
            ),
            None => "no dispatch outcomes recorded yet".into(),
        };
        return vec![format!(
            "{what}; run `nanopi stats backfill-outcomes` to import past agent archives"
        )];
    }
    let mut group_n: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for a in &rows {
        *group_n.entry(key(a)).or_default() += a.n;
    }
    rows.sort_by(|a, b| {
        let (ka, kb) = (key(a), key(b));
        group_n[&kb]
            .cmp(&group_n[&ka])
            .then_with(|| ka.cmp(&kb))
            .then_with(|| b.n.cmp(&a.n))
            .then_with(|| a.difficulty.cmp(&b.difficulty))
    });
    use crate::mode::agents_strip::{display_width, truncate_to_width};
    let full_names: Vec<String> = rows
        .iter()
        .map(|a| format!("{}/{}", display_safe(&a.account), display_safe(&a.model)))
        .collect();
    // Long names are cut with `…` so the numeric columns stay aligned;
    // the full name is listed under the table.
    let names: Vec<String> = full_names
        .iter()
        .map(|n| {
            if display_width(n) > OUTCOME_NAME_MAX_COLS {
                format!("{}…", truncate_to_width(n, OUTCOME_NAME_MAX_COLS - 1))
            } else {
                n.clone()
            }
        })
        .collect();
    // Missing difficulty is shown as such, never as `easy`.
    let diffs: Vec<String> = rows
        .iter()
        .map(|a| {
            if a.difficulty.trim().is_empty() {
                "unrated".to_string()
            } else {
                display_safe(&a.difficulty)
            }
        })
        .collect();
    let name_w = names
        .iter()
        .map(|n| display_width(n))
        .max()
        .unwrap_or(0)
        .max(display_width("Account/Model"));
    let diff_w = diffs
        .iter()
        .map(|d| display_width(d))
        .max()
        .unwrap_or(0)
        .max(display_width("Difficulty"));
    let row = |name: &str, diff: &str, cells: [&str; 5]| {
        format!(
            "{}  {}  {:>7}  {:>7}  {:>9}  {:>10}  {:>8}",
            pad_cols(name, name_w),
            pad_cols(diff, diff_w),
            cells[0],
            cells[1],
            cells[2],
            cells[3],
            cells[4],
        )
    };
    let mut out = vec![
        "Dispatch outcomes by account/model and difficulty".to_string(),
        row(
            "Account/Model",
            "Difficulty",
            ["Success", "Samples", "Avg turns", "Avg tokens", "Avg time"],
        ),
    ];
    for ((a, name), diff) in rows.iter().zip(&names).zip(&diffs) {
        let success = format!(
            "{:.2}",
            smoothed_success(a.w_succ, a.w_fail, tier_prior(&a.model))
        );
        let n = a.n.to_string();
        let turns = format!("{:.1}", a.avg_turns);
        let tokens = fmt_tokens(a.avg_tokens);
        let time = fmt_duration(a.avg_duration_ms);
        out.push(row(name, diff, [&success, &n, &turns, &tokens, &time]));
    }
    out.push(format!(
        "Success is an estimate, not a measured rate: outcomes are weighted with a \
         {OUTCOME_HALF_LIFE_DAYS:.0}-day half-life and shrunk towards a model-tier prior \
         worth {PRIOR_STRENGTH:.0} samples."
    ));
    out.push(
        "Samples = scored dispatches recorded; averages are per dispatch. \
         Difficulty: as rated at dispatch from its assessment and step count; unrated = not recorded."
            .into(),
    );
    let mut cut: Vec<&str> = names
        .iter()
        .zip(&full_names)
        .filter(|(s, f)| s != f)
        .map(|(_, f)| f.as_str())
        .collect();
    cut.dedup();
    if !cut.is_empty() {
        out.push("Full names:".into());
        out.extend(cut.iter().map(|f| format!("  {f}")));
    }
    out
}

/// Built-in task-type suggestions, shared by the orchestrator prompt and the
/// `/account` tag picker. Suggestions only: custom tags stay valid, and these
/// carry no usage counts and are never saved by themselves.
pub const BUILTIN_TASK_TAGS: [&str; 19] = [
    "browser",
    "file-management",
    "research",
    "ui-design",
    "web-frontend",
    "mobile-app",
    "hardware",
    "algorithm-research",
    "performance",
    "bugfix",
    "backend",
    "refactor",
    "testing",
    "code-inspection",
    "devops",
    "data-analysis",
    "docs",
    "release",
    "coding",
];

/// Known task tags for the orchestrator prompt and the `/account` panel,
/// read from `home`'s store (never created); empty when unavailable.
pub fn known_tags_in(home: &std::path::Path, limit: usize) -> Vec<TagCount> {
    let path = super::db_path_in(home);
    if !path.exists() {
        return Vec::new();
    }
    super::tool_durations::Store::open_with_timeout(&path, std::time::Duration::from_millis(200))
        .and_then(|s| s.tag_counts(limit))
        .unwrap_or_default()
}

/// Every goal tag the dispatchers of `home` have generated, most recently
/// used first, at most `limit` (todo 0.19.1 #3). Read from `home`'s store
/// (never created); empty when unavailable.
pub fn known_goal_tags_in(home: &std::path::Path, limit: usize) -> Vec<String> {
    let path = super::db_path_in(home);
    if !path.exists() {
        return Vec::new();
    }
    super::tool_durations::Store::open_with_timeout(&path, std::time::Duration::from_millis(200))
        .and_then(|s| s.known_goal_tags(limit))
        .unwrap_or_default()
}

/// Record a dispatch's goal tags in the background, best-effort
/// (todo 0.19.1 #3): never blocks or fails the dispatch; failures are debug
/// notes only. Under `cfg(test)` nothing runs unless the caller owns the
/// scratch `$NANOPI_HOME` (same guard as [`add_usage_in_background`]).
pub fn record_goal_tags_in_background(home: &std::path::Path, tags: Vec<String>) {
    if tags.is_empty() {
        return;
    }
    if home.as_os_str().is_empty() {
        return; // cannot resolve NANOPI_HOME; nothing to write
    }
    // Tests: only the thread owning the scratch home may write into it.
    #[cfg(test)]
    if !crate::owns_test_home() {
        return;
    }
    let path = super::db_path_in(home);
    let spawned = std::thread::Builder::new()
        .name("stats-goal-tags".into())
        .spawn(move || {
            if cfg!(test) && !path.parent().is_some_and(|d| d.exists()) {
                return; // the scratch home it belonged to is already gone
            }
            match super::tool_durations::Store::open(&path) {
                Ok(mut s) => {
                    if let Err(e) = s.record_goal_tags(&tags, chrono::Utc::now().timestamp_millis())
                    {
                        crate::note!("nanopi: debug: goal tags: {e}");
                    }
                }
                Err(e) => crate::note!("nanopi: debug: goal tags store: {e}"),
            }
        });
    if let Err(e) = spawned {
        crate::note!("nanopi: debug: goal tags thread: {e}");
    }
}

/// Why an unknown-identity row is unknown, from the stored values alone
/// (nothing is inferred about which account or model really ran). `None`
/// for a known or test identity.
pub fn unknown_identity_kind(account: &str, model: &str) -> Option<&'static str> {
    if outcome_identity(account, model) != OutcomeIdentity::Unknown {
        return None;
    }
    let (account, model) = (account.trim(), model.trim());
    Some(
        match (account.is_empty(), model.is_empty(), model == "(inherit)") {
            (true, true, _) => "account and model missing",
            (true, false, true) => "account missing, model (inherit)",
            (false, _, true) => "model (inherit)",
            (true, false, false) => "account missing",
            (false, true, _) => "model missing",
            (false, false, false) => unreachable!("known identity"),
        },
    )
}

/// Lines of `/stats outcomes --unknown`: the rows [`format_outcome_stats`]
/// hides because their identity is missing, one per `(kind, difficulty)`,
/// largest first. Read-only; says they stay out of routing. `filter`
/// matches the raw `account/model`, as in the default view.
pub fn format_unknown_outcome_stats(aggs: &[OutcomeAgg], filter: Option<&str>) -> Vec<String> {
    use crate::mode::agents_strip::display_safe;
    let mut groups: std::collections::BTreeMap<(&'static str, String), u64> =
        std::collections::BTreeMap::new();
    for a in aggs {
        let Some(kind) = unknown_identity_kind(&a.account, &a.model) else {
            continue;
        };
        if filter.is_some_and(|f| !format!("{}/{}", a.account, a.model).contains(f)) {
            continue;
        }
        let diff = if a.difficulty.trim().is_empty() {
            "unrated".to_string()
        } else {
            display_safe(&a.difficulty)
        };
        *groups.entry((kind, diff)).or_default() += a.n;
    }
    if groups.is_empty() {
        return vec!["no unknown-identity dispatch outcomes recorded".into()];
    }
    let mut rows: Vec<_> = groups.into_iter().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let kind_w = rows
        .iter()
        .map(|((k, _), _)| k.len())
        .max()
        .unwrap_or(0)
        .max("Identity".len());
    let diff_w = rows
        .iter()
        .map(|((_, d), _)| d.chars().count())
        .max()
        .unwrap_or(0)
        .max("Difficulty".len());
    let mut out = vec![
        "Dispatch outcomes with an unknown identity".to_string(),
        format!(
            "{:<kind_w$}  {:<diff_w$}  {:>7}",
            "Identity", "Difficulty", "Samples"
        ),
    ];
    for ((kind, diff), n) in &rows {
        out.push(format!("{kind:<kind_w$}  {diff:<diff_w$}  {n:>7}"));
    }
    out.push(
        "Recorded before the resolved account/model was stored, or with only the (inherit) \
         placeholder; the real model is not known. Kept in the store, excluded from routing and \
         from the default table."
            .into(),
    );
    out
}

fn load_outcome_aggs() -> Result<Vec<OutcomeAgg>, String> {
    match super::db_path() {
        Some(p) if p.exists() => Store::open(&p).and_then(|s| {
            s.outcome_stats(
                chrono::Utc::now().timestamp_millis(),
                OUTCOME_HALF_LIFE_DAYS,
            )
        }),
        Some(_) => Ok(Vec::new()),
        None => Err("cannot resolve NANOPI_HOME".into()),
    }
}

/// Run `/stats outcomes`. Reads the store only if it exists; never creates it.
pub fn stats_lines(filter: Option<&str>) -> Vec<String> {
    match load_outcome_aggs() {
        Ok(aggs) => format_outcome_stats(&aggs, filter),
        Err(e) => vec![format!("stats: {e}")],
    }
}

/// Run `/stats outcomes --unknown`; same read-only rules as [`stats_lines`].
pub fn unknown_stats_lines(filter: Option<&str>) -> Vec<String> {
    match load_outcome_aggs() {
        Ok(aggs) => format_unknown_outcome_stats(&aggs, filter),
        Err(e) => vec![format!("stats: {e}")],
    }
}

#[cfg(test)]
mod tests;
