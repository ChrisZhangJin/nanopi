//! Compares the difficulty score with how tasks really went, and proposes
//! small changes of the question points. Local arithmetic only: no model
//! call, and nothing here changes the active rubric (see [`super::rubric`]).
//!
//! Only weak models' results are used to change points, and only compared
//! within one account and model, because models receive different tasks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};

use super::outcome::{
    fmt_duration, local_day, routable_identity, smoothed_success, MAX_PLAUSIBLE_DURATION_MS,
};
use super::rubric::{active_in, answers, level_changes, set_state_json, state_json, to_json};
use super::sql_err;
use super::tool_durations::Store;
use crate::account::AccountStore;
use crate::agent::difficulty::{built_in_rubric, score, Answers, Difficulty, Rubric};
use crate::mode::agents_strip::display_safe;
use crate::util::text::fmt_tokens;

/// New weak-model results that trigger an analysis.
const NEW_RESULTS: usize = 30;
/// A question needs this many yes and as many no results.
const MIN_ANSWERS: usize = 15;
/// The check part needs this many clean and as many not clean results.
const MIN_CHECK: usize = 5;
/// Smallest gain in concordance on the check part worth a proposal.
const MIN_GAIN: f64 = 0.02;
/// ...and it must be this many standard deviations above chance. The gain
/// alone also comes up by luck in small check parts.
const MIN_SIGMA: f64 = 2.33;
/// Highest points a proposal gives a question.
const MAX_POINTS: u32 = 6;
/// Questions built in with this many points are never proposed below it.
const KEEP_FROM: u32 = 4;
/// A model whose smoothed clean rate is below this is weak.
const WEAK_BELOW: f64 = 0.85;
/// Easy tasks "still fail often" from this share on, over enough results.
const EASY_FAILS: (f64, usize) = (1.0 / 3.0, 10);
/// Most tasks listed as rated easy but not clean.
const LISTED: usize = 10;

/// One assessed task and how it went.
#[derive(Debug, Clone)]
struct Sample {
    run: String,
    agent: String,
    /// `account/model`: the only group results are compared in.
    model: String,
    weak: bool,
    clean: bool,
    analyzed: bool,
    given: Answers,
    steps: usize,
    /// Score and level as rated at dispatch.
    score: u32,
    difficulty: String,
    reason: String,
    tokens: f64,
    duration_ms: f64,
}

/// Every finished task with an assessment, oldest first, each once. A task
/// moved for lack of capability counts for the model it was first taken from.
/// Rows without a score (provider faults, user stops, interruptions, stops of
/// unknown origin) say nothing about the task and are left out.
fn samples(conn: &Connection, home: &Path) -> Result<Vec<Sample>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT d.run, d.agent, d.answers, d.files_changed, d.steps, d.score, d.difficulty,
                d.reason, d.analyzed, o.account, o.model, o.tokens, o.duration_ms,
                o.state = 'done' AND o.steps_done >= o.steps_total AND o.superseded_by IS NULL
                    AND o.checks_failed = 0 AND COALESCE(o.worktree_outcome, '') != 'verify_failed'
             FROM difficulty_records d JOIN dispatch_outcomes o ON o.id = COALESCE(
                (SELECT MIN(t.id) FROM dispatch_outcomes t
                 WHERE t.run = d.run AND t.agent LIKE d.agent || '#t%'),
                (SELECT f.id FROM dispatch_outcomes f WHERE f.run = d.run AND f.agent = d.agent))
             WHERE o.score IS NOT NULL
             ORDER BY d.at, d.run, d.agent",
        )
        .map_err(sql_err)?;
    let rows = stmt
        .query_map([], |r| {
            let (account, model): (String, String) = (r.get(9)?, r.get(10)?);
            let sample = Sample {
                run: r.get(0)?,
                agent: r.get(1)?,
                model: format!("{account}/{model}"),
                weak: false,
                clean: r.get(13)?,
                analyzed: r.get(8)?,
                given: answers(&r.get::<_, String>(2)?, r.get(3)?),
                steps: r.get::<_, i64>(4)?.max(0) as usize,
                score: r.get(5)?,
                difficulty: r.get(6)?,
                reason: r.get(7)?,
                tokens: r.get::<_, i64>(11)? as f64,
                duration_ms: r.get::<_, i64>(12)? as f64,
            };
            Ok((account, model, sample))
        })
        .map_err(sql_err)?;
    let mut out = Vec::new();
    // (account, model) → (clean, not clean)
    let mut totals: BTreeMap<(String, String), (f64, f64)> = BTreeMap::new();
    for row in rows {
        let (account, model, sample) = row.map_err(sql_err)?;
        if !routable_identity(&account, &model) {
            continue;
        }
        let t = totals.entry((account, model)).or_default();
        *(if sample.clean { &mut t.0 } else { &mut t.1 }) += 1.0;
        out.push(sample);
    }
    // Shrink towards the rate of all models together, never towards
    // anything derived from a model's name.
    let prior = out.iter().filter(|s| s.clean).count() as f64 / out.len().max(1) as f64;
    let accounts = AccountStore::load_in(home).ok();
    let weak: BTreeSet<String> = totals
        .iter()
        .filter(|((account, model), (clean, not_clean))| {
            accounts.as_ref().is_some_and(|s| {
                crate::worker_routing::account_ceiling(s, account, model) < Difficulty::Hard
            }) || smoothed_success(*clean, *not_clean, prior) < WEAK_BELOW
        })
        .map(|((account, model), _)| format!("{account}/{model}"))
        .collect();
    for s in &mut out {
        s.weak = weak.contains(&s.model);
    }
    Ok(out)
}

/// How well the score puts not-clean tasks above clean ones: the share of
/// (not clean, clean) pairs of the same model in the right order, ties
/// counting half, over all models' pairs. `None` without a pair.
fn concordance(rubric: &Rubric, samples: &[&Sample]) -> Option<f64> {
    // model → score → (clean, not clean)
    let mut models: BTreeMap<&str, BTreeMap<u32, (f64, f64)>> = BTreeMap::new();
    for s in samples {
        let at = models
            .entry(&s.model)
            .or_default()
            .entry(score(rubric, &s.given, s.steps).score)
            .or_default();
        *(if s.clean { &mut at.0 } else { &mut at.1 }) += 1.0;
    }
    let (mut good, mut pairs) = (0.0, 0.0);
    for scores in models.values() {
        let mut clean_below = 0.0;
        for (clean, not_clean) in scores.values() {
            good += not_clean * (clean_below + clean / 2.0);
            clean_below += clean;
        }
        pairs += clean_below * scores.values().map(|(_, n)| n).sum::<f64>();
    }
    (pairs > 0.0).then(|| good / pairs)
}

/// How far `new` orders `samples` better than `old`, in standard deviations
/// of what chance gives: outcomes shuffled among each model's results. The
/// gain in ordered pairs is the not-clean results' sum of rank changes, whose
/// variance under shuffling is known exactly, so nothing is drawn at random.
fn gain_over_chance(old: &Rubric, new: &Rubric, samples: &[&Sample]) -> f64 {
    let mut models: BTreeMap<&str, Vec<(&Sample, u32, u32)>> = BTreeMap::new();
    for s in samples {
        let points = |r: &Rubric| score(r, &s.given, s.steps).score;
        models
            .entry(&s.model)
            .or_default()
            .push((s, points(old), points(new)));
    }
    let (mut gain, mut variance) = (0.0, 0.0);
    for rows in models.values() {
        let old_ranks = mid_ranks(rows.iter().map(|r| r.1).collect());
        let new_ranks = mid_ranks(rows.iter().map(|r| r.2).collect());
        let (mut not_clean, mut squares) = (0.0, 0.0);
        for (s, old, new) in rows {
            let moved = new_ranks[new] - old_ranks[old];
            squares += moved * moved;
            if !s.clean {
                gain += moved;
                not_clean += 1.0;
            }
        }
        let n = rows.len() as f64;
        if n > 1.0 {
            variance += not_clean * (n - not_clean) / n * squares / (n - 1.0);
        }
    }
    if variance > 0.0 {
        gain / variance.sqrt()
    } else {
        0.0
    }
}

/// Rank of each distinct score, ties sharing the middle one.
fn mid_ranks(scores: Vec<u32>) -> BTreeMap<u32, f64> {
    let mut counts: BTreeMap<u32, f64> = BTreeMap::new();
    for s in scores {
        *counts.entry(s).or_default() += 1.0;
    }
    let mut below = 0.0;
    for rank in counts.values_mut() {
        let n = *rank;
        *rank = below + n / 2.0;
        below += n;
    }
    counts
}

/// Yes and no results of question `id`, only from models that have both.
fn answer_counts(id: &str, samples: &[&Sample]) -> (usize, usize) {
    let mut models: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for s in samples {
        let n = models.entry(&s.model).or_default();
        *(if s.given.answers.get(id) == Some(&true) {
            &mut n.0
        } else {
            &mut n.1
        }) += 1;
    }
    models
        .values()
        .filter(|(yes, no)| *yes > 0 && *no > 0)
        .fold((0, 0), |sum, n| (sum.0 + n.0, sum.1 + n.1))
}

/// One proposed change of a question's points.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct PointChange {
    pub id: String,
    pub from: u32,
    pub to: u32,
    pub yes: usize,
    pub no: usize,
}

/// Concordance on one part of the data, before and after the change.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(super) struct Part {
    pub results: usize,
    pub before: f64,
    pub after: f64,
}

/// A tested change that waits for the user.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Proposal {
    pub at: i64,
    /// The version it was tested against, and applies to.
    pub rubric: u32,
    pub changes: Vec<PointChange>,
    pub fit: Part,
    pub check: Part,
    /// How many of the `recent` recorded tasks would change level.
    pub level_changes: usize,
    pub recent: usize,
}

/// What the last analysis found.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Analysis {
    at: i64,
    rubric: u32,
    results: usize,
    finding: String,
}

/// Look for better points on the oldest 70% of `samples` (oldest first) and
/// test them on the newest 30%. `Err` says why nothing is proposed. The same
/// samples always give the same answer.
fn analyze(rubric: &Rubric, samples: &[&Sample]) -> Result<(Vec<PointChange>, Part, Part), String> {
    let (fit, check) = samples.split_at(samples.len() * 7 / 10);
    let clean = check.iter().filter(|s| s.clean).count();
    let not_clean = check.len() - clean;
    let (Some(fit_before), Some(check_before), true) = (
        concordance(rubric, fit),
        concordance(rubric, check),
        clean.min(not_clean) >= MIN_CHECK,
    ) else {
        return Err(format!(
            "insufficient data: the newest 30% has {clean} clean and {not_clean} not clean \
             results; it needs {MIN_CHECK} of each, and both kinds within one model"
        ));
    };
    let built_in = built_in_rubric();
    let mut best = (rubric.clone(), fit_before);
    let mut changes = Vec::new();
    let mut eligible = 0;
    for q in &rubric.questions {
        let (yes, no) = answer_counts(&q.id, samples);
        if yes < MIN_ANSWERS || no < MIN_ANSWERS {
            continue;
        }
        eligible += 1;
        let least = built_in
            .questions
            .iter()
            .find(|b| b.id == q.id && b.points >= KEEP_FROM)
            .map_or(0, |_| KEEP_FROM);
        // On top of the changes already kept, so that together they help.
        let start = best.0.clone();
        let mut kept = None;
        for to in [q.points.checked_sub(1), q.points.checked_add(1)] {
            let Some(to) = to.filter(|to| (least..=MAX_POINTS).contains(to)) else {
                continue;
            };
            let Ok(tried) = start.with_value(&q.id, to) else {
                continue;
            };
            if let Some(c) = concordance(&tried, fit).filter(|c| *c > best.1 + 1e-9) {
                best = (tried, c);
                kept = Some(to);
            }
        }
        changes.extend(kept.map(|to| PointChange {
            id: q.id.clone(),
            from: q.points,
            to,
            yes,
            no,
        }));
    }
    if eligible == 0 {
        return Err(format!(
            "insufficient data: no question has {MIN_ANSWERS} yes and {MIN_ANSWERS} no results"
        ));
    }
    let fit = Part {
        results: fit.len(),
        before: fit_before,
        after: best.1,
    };
    let check = Part {
        results: check.len(),
        before: check_before,
        after: concordance(&best.0, check).unwrap_or(check_before),
    };
    if changes.is_empty() {
        return Err("no change orders the older results better".into());
    }
    let sigma = gain_over_chance(rubric, &best.0, &samples[fit.results..]);
    if check.after - check.before < MIN_GAIN || sigma < MIN_SIGMA {
        return Err(format!(
            "a change that helped on older results did not hold on newer ones \
             (concordance {:.2} → {:.2})",
            check.before, check.after
        ));
    }
    Ok((changes, fit, check))
}

fn new_weak(samples: &[Sample]) -> usize {
    samples.iter().filter(|s| s.weak && !s.analyzed).count()
}

/// Analyse once [`NEW_RESULTS`] new weak-model results are in. Claiming the
/// results, the analysis and its result are one write transaction, so of
/// several processes only one does it. Returns the new proposal, if any.
fn analyze_if_due(store: &Store, home: &Path, now_ms: i64) -> Result<Option<Proposal>, String> {
    // Look before taking the write lock; nearly every call ends here.
    if new_weak(&samples(&store.conn, home)?) < NEW_RESULTS {
        return Ok(None);
    }
    let tx =
        Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).map_err(sql_err)?;
    let all = samples(&tx, home)?;
    if new_weak(&all) < NEW_RESULTS {
        return Ok(None);
    }
    let weak: Vec<&Sample> = all.iter().filter(|s| s.weak).collect();
    let rubric = active_in(&tx)?;
    let (proposal, finding) = match analyze(&rubric, &weak) {
        Err(why) => (None, why),
        Ok((changes, fit, check)) => {
            let mut new = rubric.clone();
            for c in &changes {
                new = new.with_value(&c.id, c.to)?;
            }
            let (level_changes, recent) = level_changes(&tx, &rubric, &new)?;
            let proposal = Proposal {
                at: now_ms,
                rubric: rubric.version,
                changes,
                fit,
                check,
                level_changes,
                recent,
            };
            (Some(proposal), "a change is proposed".to_string())
        }
    };
    let analysis = Analysis {
        at: now_ms,
        rubric: rubric.version,
        results: weak.len(),
        finding,
    };
    set_state_json(&tx, "analysis", Some(to_json(&analysis)?))?;
    if let Some(p) = &proposal {
        set_state_json(&tx, "pending", Some(to_json(p)?))?;
    }
    {
        let mut claim = tx
            .prepare("UPDATE difficulty_records SET analyzed = 1 WHERE run = ?1 AND agent = ?2")
            .map_err(sql_err)?;
        for s in weak.iter().filter(|s| !s.analyzed) {
            claim.execute([&s.run, &s.agent]).map_err(sql_err)?;
        }
    }
    tx.commit().map_err(sql_err)?;
    Ok(proposal)
}

/// Called after an outcome was stored, on that writer's background thread.
pub(crate) fn after_outcome(store: &Store, home: &Path) {
    match analyze_if_due(store, home, chrono::Utc::now().timestamp_millis()) {
        Ok(Some(_)) => crate::note!(
            "nanopi: difficulty calibration proposes new points; see /stats difficulty"
        ),
        Ok(None) => {}
        Err(e) => crate::note!("nanopi: debug: difficulty calibration: {e}"),
    }
}

/// Lines of `/stats difficulty` (`history`: of its version list). Reads the
/// store only if it exists; never creates it.
pub fn stats_lines(history: bool) -> Vec<String> {
    let Some(path) = super::db_path() else {
        return vec!["stats: cannot resolve NANOPI_HOME".into()];
    };
    view(&path, history).unwrap_or_else(|e| vec![format!("stats: {e}")])
}

fn view(path: &Path, history: bool) -> Result<Vec<String>, String> {
    let store = if path.is_file() {
        Store::open_with_timeout(path, std::time::Duration::from_secs(1))?
    } else {
        // Nothing recorded: the same view over an empty store.
        let conn = Connection::open_in_memory().map_err(sql_err)?;
        conn.execute_batch(super::outcome::OUTCOMES_V3)
            .map_err(sql_err)?;
        super::rubric::ensure_tables(&conn)?;
        Store { conn }
    };
    if history {
        return super::rubric::history_lines(&store.conn);
    }
    overview(&store.conn, path.parent().unwrap_or(path))
}

fn part_line(name: &str, p: &Part) -> String {
    format!(
        "  {name}: concordance {:.2} → {:.2} on {} results",
        p.before, p.after, p.results
    )
}

fn overview(conn: &Connection, home: &Path) -> Result<Vec<String>, String> {
    let rubric = active_in(conn)?;
    let all = samples(conn, home)?;
    let weak: Vec<&Sample> = all.iter().filter(|s| s.weak).collect();
    let mut out = vec![format!("Difficulty rubric v{} (active)", rubric.version)];
    let graded = |name: &str, table: &[(u64, u32)]| {
        let rows: Vec<_> = table.iter().map(|(n, p)| format!("{n}+ = {p}")).collect();
        format!("  {name}: {}", rows.join(", "))
    };
    out.push("Points for yes, with the weak-model results that answered yes / no:".into());
    for q in &rubric.questions {
        let (yes, no) = answer_counts(&q.id, &weak);
        out.push(format!("  {} {} · {yes} / {no}", q.id, q.points));
    }
    out.push(graded("files_changed", &rubric.files_points));
    out.push(graded("steps", &rubric.step_points));
    out.push(format!(
        "  medium from {}, hard from {}",
        rubric.medium_from, rubric.hard_from
    ));

    if all.is_empty() {
        out.push(
            "No finished task with an assessment is recorded yet; older tasks have none and \
             do not count."
                .into(),
        );
    }
    out.push(format!(
        "Next analysis: {} of {NEW_RESULTS} new weak-model results.",
        new_weak(&all)
    ));
    out.push(match state_json::<Analysis>(conn, "analysis")? {
        Some(a) => format!(
            "Last analysis: {}, {} weak-model results, rubric v{}: {}.",
            local_day(a.at),
            a.results,
            a.rubric,
            a.finding
        ),
        None => "Last analysis: none yet.".into(),
    });
    match state_json::<Proposal>(conn, "pending")? {
        Some(p) => {
            out.push(format!(
                "Pending proposal ({}, against v{}):",
                local_day(p.at),
                p.rubric
            ));
            out.extend(p.changes.iter().map(|c| {
                format!(
                    "  {} {} → {} ({} yes / {} no results)",
                    c.id, c.from, c.to, c.yes, c.no
                )
            }));
            out.push(part_line("older 70%, used to find it", &p.fit));
            out.push(part_line("newer 30%, used to check it", &p.check));
            out.push(format!(
                "  {} of the {} most recent tasks would change level",
                p.level_changes, p.recent
            ));
            out.push("  /stats difficulty apply | dismiss".into());
        }
        None => out.push("Pending proposal: none.".into()),
    }
    out.push(
        "Limits: routing keeps hard tasks away from weak models and hard work is split first, \
         so the harder questions get few weak-model results, many from small pieces."
            .into(),
    );

    let easy = Difficulty::Easy.as_str();
    let easy_weak = weak.iter().filter(|s| s.difficulty == easy);
    let (n, failed) = easy_weak.fold((0, 0), |(n, f), s| (n + 1, f + usize::from(!s.clean)));
    if n >= EASY_FAILS.1 && failed as f64 / n as f64 >= EASY_FAILS.0 {
        out.push(format!(
            "Easy tasks still fail often on weak models ({failed} of {n} not clean). Step points, \
             file points and bands are never proposed automatically; change them with \
             /stats difficulty set."
        ));
    }
    let missed: Vec<_> = all
        .iter()
        .rev()
        .filter(|s| s.difficulty == easy && !s.clean)
        .collect();
    if !missed.is_empty() {
        out.push(format!(
            "Rated easy but not clean ({}, newest first):",
            missed.len()
        ));
        out.extend(missed.iter().take(LISTED).map(|s| {
            format!(
                "  {}/{} · {} · score {} · {}",
                display_safe(&s.run),
                display_safe(&s.agent),
                display_safe(&s.model),
                s.score,
                display_safe(&s.reason)
            )
        }));
    }
    out.extend(strong_lines(&all));
    Ok(out)
}

/// Mean tokens and time of strong models by level.
fn strong_lines(all: &[Sample]) -> Vec<String> {
    // model → level → (results, tokens, ms)
    let mut models: BTreeMap<&str, BTreeMap<Option<Difficulty>, (f64, f64, f64)>> = BTreeMap::new();
    for s in all.iter().filter(|s| {
        !s.weak
            && s.tokens > 0.0
            && s.duration_ms > 0.0
            && s.duration_ms <= MAX_PLAUSIBLE_DURATION_MS
    }) {
        let sum = models
            .entry(&s.model)
            .or_default()
            .entry(Difficulty::parse(&s.difficulty))
            .or_default();
        *sum = (sum.0 + 1.0, sum.1 + s.tokens, sum.2 + s.duration_ms);
    }
    if models.is_empty() {
        return Vec::new();
    }
    let mut out = vec![
        "Strong models, mean tokens and time by level (indirect evidence, never used to change \
         points):"
            .to_string(),
    ];
    for (model, levels) in models {
        let levels: Vec<_> = levels
            .iter()
            .map(|(level, (n, tokens, ms))| {
                format!(
                    "{} {} {} (n={n})",
                    level.map_or("unrated", Difficulty::as_str),
                    fmt_tokens(tokens / n),
                    fmt_duration(ms / n)
                )
            })
            .collect();
        out.push(format!("  {}: {}", display_safe(model), levels.join(", ")));
    }
    out
}

#[cfg(test)]
mod tests;
