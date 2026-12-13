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

fn sql_err(e: rusqlite::Error) -> String {
    format!("stats store: {e}")
}

fn clamp_i64(v: u64) -> i64 {
    v.min(i64::MAX as u64) as i64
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
    if matches!(worktree_outcome, Some("verify_failed" | "conflict" | "error")) {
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
                turns, tokens, duration_ms, cache_hits, cache_input)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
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
                cache_hits = excluded.cache_hits, cache_input = excluded.cache_input",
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
            ],
        )
        .map_err(sql_err)?;
        let cutoff = row.at.saturating_sub(OUTCOME_RETENTION_DAYS * 86_400_000);
        tx.execute("DELETE FROM dispatch_outcomes WHERE at < ?1", params![cutoff]).map_err(sql_err)?;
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
                    turns, tokens, duration_ms, cache_hits, cache_input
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
                    })
                },
            )
            .optional()
            .map_err(sql_err)
    }

    /// Decay-weighted totals per `(account, model, difficulty)` over the
    /// rows with a score: w = 0.5^(age / `half_life_days`), age clamped at
    /// 0 for future rows. Sorted by account, model, difficulty.
    pub fn outcome_stats(&self, now_ms: i64, half_life_days: f64) -> Result<Vec<OutcomeAgg>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT account, model, difficulty, at, score, turns, tokens, duration_ms
                 FROM dispatch_outcomes WHERE score IS NOT NULL
                 ORDER BY account, model, difficulty",
            )
            .map_err(sql_err)?;
        let mut rows = stmt.query([]).map_err(sql_err)?;
        let half_life = if half_life_days > 0.0 { half_life_days } else { OUTCOME_HALF_LIFE_DAYS };
        let mut out: Vec<OutcomeAgg> = Vec::new();
        let mut sums = (0.0f64, 0.0f64, 0.0f64);
        let finish = |agg: &mut OutcomeAgg, s: (f64, f64, f64)| {
            let n = agg.n.max(1) as f64;
            agg.avg_turns = s.0 / n;
            agg.avg_tokens = s.1 / n;
            agg.avg_duration_ms = s.2 / n;
        };
        while let Some(r) = rows.next().map_err(sql_err)? {
            let (account, model, difficulty): (String, String, String) =
                (r.get(0).map_err(sql_err)?, r.get(1).map_err(sql_err)?, r.get(2).map_err(sql_err)?);
            let at: i64 = r.get(3).map_err(sql_err)?;
            let score = r.get::<_, f64>(4).map_err(sql_err)?.clamp(0.0, 1.0);
            let num = |i: usize| r.get::<_, i64>(i).map(|v| v.max(0) as f64).map_err(sql_err);
            let (turns, tokens, dur) = (num(5)?, num(6)?, num(7)?);
            let same = out
                .last()
                .is_some_and(|a| a.account == account && a.model == model && a.difficulty == difficulty);
            if !same {
                if let Some(prev) = out.last_mut() {
                    finish(prev, sums);
                }
                sums = (0.0, 0.0, 0.0);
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
                });
            }
            let age_days = (now_ms.saturating_sub(at)).max(0) as f64 / DAY_MS;
            let w = 0.5f64.powf(age_days / half_life);
            let agg = out.last_mut().expect("pushed above");
            agg.w_succ += w * score;
            agg.w_fail += w * (1.0 - score);
            agg.n += 1;
            sums.0 += turns;
            sums.1 += tokens;
            sums.2 += dur;
        }
        if let Some(last) = out.last_mut() {
            finish(last, sums);
        }
        Ok(out)
    }

    /// Add to the `(day, account, model)` usage totals (UPSERT).
    /// `day` is the local date `YYYY-MM-DD` (see [`local_day`]).
    pub fn add_usage(&mut self, day: &str, account: &str, model: &str, input: u64, output: u64, requests: u64) -> Result<(), String> {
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
    pub fn usage_since_model(&self, account: &str, model: &str, since_day: &str) -> Result<UsageTotals, String> {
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
    pub fn usage_by_model(&self, account: &str, since_day: &str) -> Result<Vec<(String, UsageTotals)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT SUM(input_tokens), SUM(output_tokens), SUM(requests), model
                 FROM usage_daily WHERE account = ?1 AND day >= ?2 GROUP BY model ORDER BY model",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![account, since_day], |r| Ok((r.get::<_, String>(3)?, usage_totals(r)?)))
            .map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }

    /// Every account's totals over all models for days `>= since_day`,
    /// sorted by account.
    pub fn usage_since_by_account(&self, since_day: &str) -> Result<Vec<(String, UsageTotals)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT SUM(input_tokens), SUM(output_tokens), SUM(requests), account
                 FROM usage_daily WHERE day >= ?1 GROUP BY account ORDER BY account",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![since_day], |r| Ok((r.get::<_, String>(3)?, usage_totals(r)?)))
            .map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }
}

fn usage_totals(r: &rusqlite::Row<'_>) -> rusqlite::Result<UsageTotals> {
    let u = |i: usize| r.get::<_, i64>(i).map(|v| v.max(0) as u64);
    Ok(UsageTotals { input: u(0)?, output: u(1)?, requests: u(2)? })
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
fn in_background(what: &'static str, f: impl FnOnce(&mut Store) -> Result<(), String> + Send + 'static) {
    if cfg!(test) && crate::paths::base_override().is_none() {
        return;
    }
    let spawned = std::thread::Builder::new().name(format!("stats-{what}")).spawn(move || {
        match Store::open_default() {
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
    in_background("usage", move |s| s.add_usage(&day, &account, &model, input, output, requests));
}

/// Mark `(run, old)` as redone by `new` in the background. An unknown or
/// already-superseded id is only a debug note.
pub fn mark_superseded_in_background(run: &str, old: &str, new: &str) {
    let (run, old, new) = (run.to_string(), old.to_string(), new.to_string());
    in_background("supersedes", move |s| {
        if !s.mark_superseded(&run, &old, &new)? {
            crate::note!("nanopi: debug: supersedes: no unmarked outcome for {run}/{old} (redone by {new})");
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

fn fmt_tokens(v: f64) -> String {
    if v >= 1e6 {
        format!("{:.1}M", v / 1e6)
    } else if v >= 1e3 {
        format!("{:.1}k", v / 1e3)
    } else {
        format!("{v:.0}")
    }
}

fn fmt_duration(ms: f64) -> String {
    let s = ms / 1000.0;
    if s < 60.0 {
        format!("{s:.0}s")
    } else if s < 3600.0 {
        format!("{:.0}m", s / 60.0)
    } else {
        format!("{:.1}h", s / 3600.0)
    }
}

/// Lines of `/stats outcomes`: one per `(account/model, difficulty)`,
/// grouped by account/model (groups by total n, descending), rows by n
/// descending. `filter` keeps `account/model` containing it.
pub fn format_outcome_stats(aggs: &[OutcomeAgg], filter: Option<&str>) -> Vec<String> {
    use crate::mode::agents_strip::display_safe;
    let key = |a: &OutcomeAgg| format!("{}/{}", a.account, a.model);
    let mut rows: Vec<&OutcomeAgg> = aggs.iter().filter(|a| filter.is_none_or(|f| key(a).contains(f))).collect();
    if rows.is_empty() {
        let what = match filter {
            Some(f) => format!("no dispatch outcomes matching `{}` recorded yet", display_safe(f)),
            None => "no dispatch outcomes recorded yet".into(),
        };
        return vec![format!("{what}; run `nanopi stats backfill-outcomes` to import past agent archives")];
    }
    let mut group_n: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for a in &rows {
        *group_n.entry(key(a)).or_default() += a.n;
    }
    rows.sort_by(|a, b| {
        let (ka, kb) = (key(a), key(b));
        group_n[&kb].cmp(&group_n[&ka]).then_with(|| ka.cmp(&kb)).then_with(|| b.n.cmp(&a.n)).then_with(|| a.difficulty.cmp(&b.difficulty))
    });
    let name_w = rows.iter().map(|a| display_safe(&key(a)).chars().count()).max().unwrap_or(5).clamp(5, 50);
    let diff_w = rows.iter().map(|a| a.difficulty.chars().count().max(1)).max().unwrap_or(1).max(4);
    let mut out: Vec<String> = rows
        .iter()
        .map(|a| {
            let name = display_safe(&key(a));
            let diff = if a.difficulty.is_empty() { "-".to_string() } else { display_safe(&a.difficulty) };
            format!(
                "{name:<name_w$}  {diff:<diff_w$}  success {:.2}  n {}  turns {:.1}  tokens {}  time {}",
                smoothed_success(a.w_succ, a.w_fail, tier_prior(&a.model)),
                a.n,
                a.avg_turns,
                fmt_tokens(a.avg_tokens),
                fmt_duration(a.avg_duration_ms),
            )
        })
        .collect();
    out.push(format!(
        "success = decay-weighted ({OUTCOME_HALF_LIFE_DAYS:.0}-day half-life), smoothed towards the model tier prior \
         (strength {PRIOR_STRENGTH:.0}); turns/tokens/time are per-dispatch averages"
    ));
    out
}

/// Run `/stats outcomes`. Reads the store only if it exists; never creates it.
pub fn stats_lines(filter: Option<&str>) -> Vec<String> {
    let aggs = match super::db_path() {
        Some(p) if p.exists() => {
            match Store::open(&p).and_then(|s| s.outcome_stats(chrono::Utc::now().timestamp_millis(), OUTCOME_HALF_LIFE_DAYS)) {
                Ok(a) => a,
                Err(e) => return vec![format!("stats: {e}")],
            }
        }
        Some(_) => Vec::new(),
        None => return vec!["stats: cannot resolve NANOPI_HOME".into()],
    };
    format_outcome_stats(&aggs, filter)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    fn row(run: &str, agent: &str, model: &str, diff: &str, at: i64, score: Option<f64>) -> OutcomeRow {
        OutcomeRow {
            run: run.into(),
            agent: agent.into(),
            at,
            account: "office".into(),
            model: model.into(),
            difficulty: diff.into(),
            steps_total: 4,
            steps_done: 4,
            state: "done".into(),
            worktree_outcome: None,
            checks_failed: 0,
            stop_by: None,
            provider_fault: false,
            superseded_by: None,
            score,
            turns: 10,
            tokens: 1000,
            duration_ms: 60_000,
            cache_hits: 1,
            cache_input: 2,
        }
    }

    #[test]
    fn score_follows_the_design_table() {
        let s = |state, k, n, wt, cf, by, pf| outcome_score(state, k, n, wt, cf, by, pf);
        assert_eq!(s("done", 4, 4, None, 0, None, false), Some(1.0));
        assert_eq!(s("done", 4, 4, Some("merged"), 0, None, false), Some(1.0));
        assert_eq!(s("done", 0, 0, None, 0, None, false), Some(1.0), "no plan: done is complete");
        assert_eq!(s("done", 2, 4, None, 0, None, false), Some(0.25));
        assert_eq!(s("limit_reached", 3, 4, None, 0, None, false), Some(0.375));
        assert_eq!(s("limit_reached", 0, 4, None, 0, None, false), Some(0.0));
        assert_eq!(s("done", 4, 4, Some("verify_failed"), 0, None, false), Some(0.2));
        assert_eq!(s("done", 4, 4, Some("conflict"), 0, None, false), Some(0.2));
        assert_eq!(s("done", 4, 4, Some("error"), 0, None, false), Some(0.2));
        assert_eq!(s("done", 4, 4, None, 1, None, false), Some(0.2), "failed checks are not success");
        assert_eq!(s("failed", 2, 4, None, 0, None, false), Some(0.0));
        assert_eq!(s("failed", 2, 4, Some("conflict"), 0, None, false), Some(0.0));
        assert_eq!(s("stopped", 1, 4, None, 0, Some("orchestrator"), false), Some(0.0));
        assert_eq!(s("stopped", 1, 4, None, 0, Some("watchdog"), false), Some(0.0));
        // Not samples.
        assert_eq!(s("stopped", 1, 4, None, 0, Some("user"), false), None);
        assert_eq!(s("stopped", 1, 4, None, 0, None, false), None, "unknown stop source");
        assert_eq!(s("interrupted", 1, 4, None, 0, None, false), None);
        assert_eq!(s("failed", 0, 4, None, 0, None, true), None, "provider fault");
        assert_eq!(s("done", 4, 4, None, 0, Some("user"), false), None);
        assert_eq!(s("running", 1, 4, None, 0, None, false), None);
    }

    #[test]
    fn record_overwrites_and_supersede_applies_once() {
        let _home = crate::TempNanopiHome::new();
        let mut s = Store::open_default().unwrap();
        s.record_outcome(&row("r1", "a1", "m", "easy", NOW, Some(0.5))).unwrap();
        s.record_outcome(&row("r1", "a1", "m", "easy", NOW, Some(1.0))).unwrap();
        let n: i64 = s.conn_for_test().query_row("SELECT COUNT(*) FROM dispatch_outcomes", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "same (run, agent) is replaced");
        assert_eq!(s.outcome("r1", "a1").unwrap().unwrap().score, Some(1.0));

        assert!(s.mark_superseded("r1", "a1", "a2").unwrap());
        assert!(!s.mark_superseded("r1", "a1", "a3").unwrap(), "only the first mark counts");
        assert!(!s.mark_superseded("r1", "zz", "a3").unwrap());
        let got = s.outcome("r1", "a1").unwrap().unwrap();
        assert_eq!(got.superseded_by.as_deref(), Some("a2"));
        assert!((got.score.unwrap() - 0.3).abs() < 1e-9);

        // A rerun backfill keeps the supersede and its penalty.
        s.record_outcome(&row("r1", "a1", "m", "easy", NOW, Some(1.0))).unwrap();
        let got = s.outcome("r1", "a1").unwrap().unwrap();
        assert_eq!(got.superseded_by.as_deref(), Some("a2"));
        assert!((got.score.unwrap() - 0.3).abs() < 1e-9);

        // A NULL score stays NULL when superseded.
        s.record_outcome(&row("r1", "a9", "m", "easy", NOW, None)).unwrap();
        assert!(s.mark_superseded("r1", "a9", "a10").unwrap());
        assert_eq!(s.outcome("r1", "a9").unwrap().unwrap().score, None);
    }

    #[test]
    fn stats_decay_group_and_skip_unscored() {
        let _home = crate::TempNanopiHome::new();
        let mut s = Store::open_default().unwrap();
        let day = 86_400_000;
        s.record_outcome(&row("r", "a1", "m1", "easy", NOW, Some(1.0))).unwrap();
        let mut old = row("r", "a2", "m1", "easy", NOW - 30 * day, Some(0.0));
        old.turns = 30;
        old.tokens = 3000;
        old.duration_ms = 0;
        s.record_outcome(&old).unwrap();
        s.record_outcome(&row("r", "a3", "m1", "easy", NOW, None)).unwrap();
        s.record_outcome(&row("r", "a4", "m1", "hard", NOW - 60 * day, Some(0.5))).unwrap();
        let mut other = row("r", "a5", "m1", "easy", NOW, Some(1.0));
        other.account = "home".into();
        s.record_outcome(&other).unwrap();

        let stats = s.outcome_stats(NOW, OUTCOME_HALF_LIFE_DAYS).unwrap();
        let keys: Vec<_> = stats.iter().map(|a| (a.account.as_str(), a.difficulty.as_str())).collect();
        assert_eq!(keys, [("home", "easy"), ("office", "easy"), ("office", "hard")]);
        let easy = &stats[1];
        assert_eq!(easy.n, 2, "the NULL score is not a sample");
        assert!((easy.w_succ - 1.0).abs() < 1e-9);
        assert!((easy.w_fail - 0.5).abs() < 1e-9, "30 days = one half-life");
        assert!((easy.avg_turns - 20.0).abs() < 1e-9);
        assert!((easy.avg_tokens - 2000.0).abs() < 1e-9);
        assert!((easy.avg_duration_ms - 30_000.0).abs() < 1e-9);
        let hard = &stats[2];
        assert!((hard.w_succ - 0.125).abs() < 1e-9 && (hard.w_fail - 0.125).abs() < 1e-9);
    }

    #[test]
    fn usage_accumulates_per_day_and_account() {
        let _home = crate::TempNanopiHome::new();
        let mut s = Store::open_default().unwrap();
        s.add_usage("2026-12-01", "office", "m1", 100, 10, 1).unwrap();
        s.add_usage("2026-12-01", "office", "m1", 50, 5, 2).unwrap();
        s.add_usage("2026-12-02", "office", "m2", 7, 3, 1).unwrap();
        s.add_usage("2026-11-30", "office", "m1", 1000, 1000, 9).unwrap();
        s.add_usage("2026-12-05", "home", "m1", 1, 2, 3).unwrap();
        let n: i64 = s.conn_for_test().query_row("SELECT COUNT(*) FROM usage_daily", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 4);
        assert_eq!(
            s.usage_since("office", "2026-12-01").unwrap(),
            UsageTotals { input: 157, output: 18, requests: 4 }
        );
        assert_eq!(s.usage_since("nobody", "2026-12-01").unwrap(), UsageTotals::default());
        assert_eq!(
            s.usage_since_by_account("2026-12-01").unwrap(),
            vec![
                ("home".to_string(), UsageTotals { input: 1, output: 2, requests: 3 }),
                ("office".to_string(), UsageTotals { input: 157, output: 18, requests: 4 }),
            ]
        );
        assert_eq!(local_day(NOW).len(), 10);
    }

    #[test]
    fn usage_since_model_filters_account_model_and_day() {
        let _home = crate::TempNanopiHome::new();
        let mut s = Store::open_default().unwrap();
        s.add_usage("2026-12-01", "office", "m1", 100, 10, 1).unwrap();
        s.add_usage("2026-12-03", "office", "m1", 50, 5, 2).unwrap();
        s.add_usage("2026-12-02", "office", "m2", 7, 3, 1).unwrap();
        s.add_usage("2026-11-30", "office", "m1", 1000, 1000, 9).unwrap();
        s.add_usage("2026-12-05", "home", "m1", 1, 2, 3).unwrap();
        assert_eq!(
            s.usage_since_model("office", "m1", "2026-12-01").unwrap(),
            UsageTotals { input: 150, output: 15, requests: 3 }
        );
        assert_eq!(
            s.usage_since_model("office", "m1", "0000-01-01").unwrap(),
            UsageTotals { input: 1150, output: 1015, requests: 12 }
        );
        assert_eq!(s.usage_since_model("office", "m3", "2026-12-01").unwrap(), UsageTotals::default());
        assert_eq!(s.usage_since_model("home", "m1", "2026-12-06").unwrap(), UsageTotals::default());
    }

    /// A v2 store upgrades to v3 in place, keeping its data.
    #[test]
    fn v2_store_upgrades_to_v3() {
        let _home = crate::TempNanopiHome::new();
        let path = crate::stats::db_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let c = rusqlite::Connection::open(&path).unwrap();
            c.execute_batch(super::super::model_response::MODEL_RESPONSES_V2).unwrap();
            c.execute_batch(
                "INSERT INTO model_responses (at, model, ok, total_ms, retries, retry_wait_ms)
                    VALUES (1, 'a/m', 1, 5, 0, 0);
                 PRAGMA user_version = 2;",
            )
            .unwrap();
        }
        let mut s = Store::open_default().unwrap();
        assert_eq!(s.model_responses(None).unwrap().len(), 1);
        s.record_outcome(&row("r", "a1", "m", "easy", NOW, Some(1.0))).unwrap();
        s.add_usage("2026-12-01", "office", "m", 1, 1, 1).unwrap();
        let v: i64 = s.conn_for_test().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 3);
    }

    #[test]
    fn smoothed_success_shrinks_towards_prior() {
        assert!((smoothed_success(0.0, 0.0, 0.7) - 0.7).abs() < 1e-12);
        assert!((smoothed_success(4.0, 0.0, 0.5) - 0.75).abs() < 1e-12);
        assert!((smoothed_success(0.0, 4.0, 0.5) - 0.25).abs() < 1e-12);
        assert!((smoothed_success(96.0, 0.0, 0.0) - 0.96).abs() < 1e-12);
        assert_eq!(tier_prior("claude-opus-5-5"), 0.85);
        assert_eq!(tier_prior("totally-unknown-model-xyz"), 0.65);
    }

    #[test]
    fn outcome_stats_render_groups_by_model_and_n() {
        let _home = crate::TempNanopiHome::new();
        let mut s = Store::open_default().unwrap();
        for (i, (m, d, sc)) in [("m1", "easy", 1.0), ("m1", "hard", 0.0), ("m1", "hard", 1.0), ("m2", "easy", 1.0)].iter().enumerate() {
            let mut r = row("r", &format!("a{i}"), m, d, NOW, Some(*sc));
            r.turns = 4;
            r.tokens = 1_200_000;
            r.duration_ms = 360_000;
            s.record_outcome(&r).unwrap();
        }
        let out = format_outcome_stats(&s.outcome_stats(NOW, OUTCOME_HALF_LIFE_DAYS).unwrap(), None);
        assert_eq!(out.len(), 4, "{out:?}");
        assert!(out[0].starts_with("office/m1") && out[0].contains("hard"), "{out:?}");
        assert!(out[0].contains("success 0.60  n 2  turns 4.0  tokens 1.2M  time 6m"), "{out:?}");
        assert!(out[1].starts_with("office/m1") && out[1].contains("easy  ") && out[1].contains("success 0.72"), "{out:?}");
        assert!(out[2].starts_with("office/m2"), "{out:?}");
        let only = format_outcome_stats(&s.outcome_stats(NOW, OUTCOME_HALF_LIFE_DAYS).unwrap(), Some("m2"));
        assert_eq!(only.len(), 2);
        let none = format_outcome_stats(&[], None);
        assert!(none[0].contains("backfill-outcomes"), "{none:?}");
    }
}
