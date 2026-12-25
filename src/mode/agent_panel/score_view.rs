//! The Brief tab's account of a scored (versioned) `route.json`: the cause of
//! the pick first, then the archived components. Nothing is recalculated or
//! re-routed; what the archive does not hold is said to be missing.

use super::{CardLine, LineKind};
use serde_json::Value;

/// Columns of a [`LineKind::ScoreRow`], tab-separated in the line's text.
const COLUMNS: [&str; 7] = ["total", "succ", "cost", "speed", "tag", "hlth", "idle"];
/// Room for `0.000`, plus a `?` on cost and speed, and a gap.
const CELLS: [usize; 7] = [6, 6, 7, 7, 6, 6, 5];
const INDENT: usize = 4;

pub(super) fn is_scored(meta: &Value) -> bool {
    meta["candidates"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|r| !r["score_version"].is_null()))
}

fn clean(v: &Value) -> Option<String> {
    v.as_str()
        .map(super::super::agents_strip::sanitize)
        .filter(|s| !s.trim().is_empty())
}

fn short(id: &str) -> String {
    let id = id.rsplit('/').next().unwrap_or_default();
    id.strip_prefix("claude-").unwrap_or(id).to_string()
}

fn name(row: &Value) -> String {
    clean(&row["id"]).map_or_else(|| "—".into(), |id| short(&id))
}

fn score(row: &Value) -> String {
    row["total"]
        .as_f64()
        .map_or_else(|| "score not recorded".into(), |v| format!("score {v:.3}"))
}

fn duration(ms: u64) -> String {
    match ms {
        ms if ms < 3_600_000 => format!("{}m", ms / 60_000),
        ms if ms < 172_800_000 => format!("{}h", ms / 3_600_000),
        ms => format!("{}d", ms / 86_400_000),
    }
}

/// The recorded health problems of a row.
fn health_problem(row: &Value) -> Option<String> {
    let h = &row["health"];
    let mut out: Vec<String> = clean(&h["severe"])
        .map(|s| format!("severe {s}"))
        .into_iter()
        .collect();
    if h["low_balance"].as_f64().is_some_and(|v| v > 1e-9) {
        out.push("low balance".into());
    }
    (!out.is_empty()).then(|| out.join(", "))
}

/// `a (why), b (why), +n more`.
fn listed(items: Vec<String>) -> String {
    let more = match items.len().saturating_sub(3) {
        0 => String::new(),
        n => format!(", +{n} more"),
    };
    format!("{}{more}", items[..items.len().min(3)].join(", "))
}

/// The task's effective difficulty and the archived points behind it.
/// Without an assessment only the `recorded` level is shown; nothing is
/// rated again.
pub(super) fn difficulty(
    plan: Option<&crate::agent::brief::DispatchPlan>,
    recorded: Option<&str>,
) -> Vec<CardLine> {
    use LineKind::*;
    let line = |kind, text| CardLine { kind, text };
    let Some((plan, a)) = plan.and_then(|p| Some((p, p.assessment.as_ref()?))) else {
        return vec![match recorded {
            Some(level) => line(
                Body,
                format!("  Task difficulty: {level} (points not recorded)"),
            ),
            None => line(Dim, "  Task difficulty: not recorded".into()),
        }];
    };
    let (level, computed) = (plan.difficulty(), a.result.difficulty);
    let raised = if level > computed {
        format!(" (raised from {})", computed.as_str())
    } else {
        String::new()
    };
    let yes = a.yes_points();
    let yes = if yes.is_empty() {
        "none".to_string()
    } else {
        crate::agent::difficulty::points_label(&yes)
    };
    vec![
        line(
            Body,
            format!(
                "  Task difficulty: {}{raised} · points {} (rubric v{})",
                level.as_str(),
                a.result.score,
                a.rubric
            ),
        ),
        line(Dim, format!("    yes: {}", super::brief_line(&yes))),
        line(
            Dim,
            format!(
                "    files changed: {} (+{}) · plan steps: {} (+{})",
                a.given.files_changed,
                a.result.files_points,
                plan.steps.len(),
                a.result.step_points
            ),
        ),
        line(Dim, format!("    reason: {}", super::brief_line(&a.reason))),
    ]
}

/// The selected row's archived total and what each weighted component adds.
pub(super) fn breakdown(meta: &Value, retried: bool) -> Vec<CardLine> {
    use LineKind::*;
    let line = |kind, text| CardLine { kind, text };
    let Some(row) = meta["candidates"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["id"] == meta["chosen"]))
    else {
        return Vec::new();
    };
    let number = |v: Option<f64>| v.map_or_else(|| "—".to_string(), |v| format!("{v:.3}"));
    let pick = if retried { "First pick" } else { "Selected" };
    let mut out = vec![line(
        Body,
        format!(
            "  {pick} model score: {} ({}) · component × weight = part",
            number(row["total"].as_f64()),
            name(row)
        ),
    )];
    for key in ["success", "cost", "speed", "tag", "health"] {
        let value = row["components"][key].as_f64();
        let weight = row["weights"][key].as_f64();
        let neutral = (key == "cost" && row["cost_known"] == false)
            || (key == "speed" && row.get("mean_ms").is_some_and(Value::is_null));
        let note = if neutral {
            " (not measured; neutral)"
        } else {
            ""
        };
        out.push(line(
            Body,
            format!(
                "    {key} {} × {} = {}{note}",
                number(value),
                number(weight),
                number(value.zip(weight).map(|(v, w)| v * w))
            ),
        ));
    }
    out.push(line(
        Dim,
        "    total as archived; rounded parts may not add up exactly".into(),
    ));
    out
}

/// Why the archived pick was made, most decisive sentence first.
pub(super) fn decision(meta: &Value) -> Vec<String> {
    let rows: &[Value] = meta["candidates"].as_array().map_or(&[], Vec::as_slice);
    let chosen = clean(&meta["chosen"]).unwrap_or_default();
    let Some(ci) = rows.iter().position(|r| r["id"] == meta["chosen"]) else {
        return vec![format!(
            "not fully recorded: {} has no score row in this archive.",
            short(&chosen)
        )];
    };
    let c = &rows[ci];
    let winner = name(c);
    let rotation = &meta["rotation"];
    let outcome = rotation["outcome"].as_str();
    let count = rotation["count"]
        .as_u64()
        .zip(rotation["limit"].as_u64())
        .map(|(n, max)| format!("{n}/{max}"));
    let leader = rows.iter().find(|r| r["id"] == meta["score_leader"]);
    let rotated = matches!(outcome, Some("new" | "overdue"));
    let mut lines = Vec::new();

    if rotated {
        let turn = count
            .as_ref()
            .map_or_else(String::new, |n| format!(" at dispatch {n}"));
        let why = if outcome == Some("new") {
            "it is new (never used)".to_string()
        } else {
            match (
                rotation["chosen_idle_ms"].as_u64(),
                rotation["idle_hours"].as_u64(),
            ) {
                (Some(ms), Some(min)) => {
                    format!("it was idle {} (threshold {min}h)", duration(ms))
                }
                _ => "it was overdue (age not recorded)".into(),
            }
        };
        match leader.filter(|l| l["id"] != c["id"]) {
            Some(l) => {
                lines.push(format!("Rotation picked {winner}{turn}: {why}."));
                lines.push(format!(
                    "Score leader {} ({}) did not win; {winner} has {}.",
                    name(l),
                    score(l),
                    score(c)
                ));
            }
            None => lines.push(format!(
                "{winner} led the ranking ({}) and was also the rotation pick{turn}: {why}.",
                score(c)
            )),
        }
    } else if outcome == Some("replayed") {
        lines.push(format!(
            "{winner} repeats the decision already made for this dispatch ({}).",
            score(c)
        ));
    } else if rows.len() == 1 {
        lines.push(format!(
            "{winner} was the only scored candidate ({}).",
            score(c)
        ));
    } else {
        let total = c["total"].as_f64();
        let higher = |r: &&Value| r["total"].as_f64().zip(total).is_some_and(|(a, b)| a > b);
        if total.is_none() {
            lines.push(format!("{winner} was selected; its score is not recorded."));
        } else if !rows.iter().any(|r| higher(&r)) {
            lines.push(format!("{winner} had the highest score ({}).", score(c)));
        } else if ci == 0 {
            lines.push(format!("{winner} ranked first ({}).", score(c)));
        } else {
            lines.push(format!("{winner} was selected ({}).", score(c)));
        }
    }

    // Higher scores that health put behind, and higher ranks that were skipped.
    let total = c["total"].as_f64();
    let yielded: Vec<String> = rows
        .iter()
        .enumerate()
        .filter(|(i, r)| {
            *i != ci
                && r["health"]["yielded"] == true
                && r["total"].as_f64().zip(total).is_some_and(|(a, b)| a > b)
        })
        .map(|(_, r)| {
            format!(
                "{} ({}, {})",
                name(r),
                score(r),
                health_problem(r).unwrap_or_else(|| "cause not recorded".into())
            )
        })
        .collect();
    if !yielded.is_empty() {
        lines.push(format!(
            "Health: scored higher but ranked behind healthy workers: {}.",
            listed(yielded)
        ));
    }
    if !rotated && outcome != Some("replayed") && ci > 0 {
        let above = rows[..ci].iter().map(name).collect();
        lines.push(format!(
            "Ranked higher but not dispatched (unavailable then): {}.",
            listed(above)
        ));
    }

    let counter = count.map_or_else(String::new, |n| format!(" (counter {n})"));
    match outcome {
        Some("new" | "overdue") => {}
        Some("ordinary") => match clean(&rotation["detail"]) {
            Some(detail) => lines.push(format!("Rotation was due{counter}: {detail}.")),
            None => lines.push(format!("Ordinary pick; no rotation this time{counter}.")),
        },
        Some("disabled") => lines.push("Idle rotation is turned off.".into()),
        Some("not_counted") => {
            lines.push("This task's difficulty does not count towards rotation.".into())
        }
        Some("replayed") => lines.push("The rotation counter was not advanced again.".into()),
        Some("unavailable") => lines.push(format!(
            "Rotation unavailable: {}.",
            clean(&rotation["detail"]).unwrap_or_else(|| "cause not recorded".into())
        )),
        Some(_) => lines.push("Rotation outcome not recognised.".into()),
        None => lines.push("No rotation decision recorded for this dispatch.".into()),
    }

    let excluded: Vec<String> = rotation["excluded"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let why = clean(&e["reason"])?;
            Some(match clean(&e["id"]) {
                Some(id) => format!("{} ({why})", short(&id)),
                None => why,
            })
        })
        .collect();
    if !excluded.is_empty() {
        lines.push(format!("Not open to rotation: {}.", listed(excluded)));
    }
    let above_task: Vec<String> = meta["difficulty_excluded"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| !rows.iter().any(|r| r["id"] == e["id"]))
        .filter_map(|e| {
            let ceiling = clean(&e["max_difficulty"])?;
            Some(format!("{} ({ceiling} ceiling)", name(e)))
        })
        .collect();
    if !above_task.is_empty() {
        lines.push(format!("Excluded by difficulty: {}.", listed(above_task)));
    }
    if meta["stats_unavailable"]
        .as_array()
        .is_some_and(|items| !items.is_empty())
    {
        lines.push("Some statistics were unavailable; priors were used.".into());
    }
    lines
}

/// Weights and one two-line entry per archived candidate, in rank order.
pub(super) fn table(meta: &Value, retried: bool) -> Vec<CardLine> {
    use LineKind::*;
    let line = |kind, text| CardLine { kind, text };
    let rows: &[Value] = meta["candidates"].as_array().map_or(&[], Vec::as_slice);
    let heading = match meta["scored_count"].as_u64() {
        Some(n) if n > rows.len() as u64 => format!("  Scores ({}/{n} shown)", rows.len()),
        _ => "  Scores (0–1, higher is better)".into(),
    };
    let mut out = vec![line(Section, heading)];
    if let Some(tag) = clean(&meta["task_tag"]) {
        out.push(line(Body, format!("  Task tag: {tag}")));
    }
    let weights = rows
        .iter()
        .find(|r| r["id"] == meta["chosen"])
        .or_else(|| rows.first())
        .map(|r| &r["weights"]);
    let weights: Vec<String> = ["success", "cost", "speed", "tag", "health"]
        .iter()
        .filter_map(|key| {
            let w = weights?[*key].as_f64()?;
            Some(format!("{key} {:.0}%", w * 100.0))
        })
        .collect();
    out.push(line(
        Body,
        if weights.is_empty() {
            "  Weights: not recorded".into()
        } else {
            format!("  Weights: {}", weights.join(" · "))
        },
    ));
    out.push(line(ScoreRow, COLUMNS.join("\t")));
    let number = |v: &Value| {
        v.as_f64()
            .map_or_else(|| "—".to_string(), |v| format!("{v:.3}"))
    };
    let mut unknown = false;
    for (i, r) in rows.iter().enumerate() {
        let rank = r["rank"].as_u64().unwrap_or(i as u64 + 1);
        let selected = r["id"] == meta["chosen"];
        let mut head = format!(
            "  {rank}{}{}",
            if selected { " ▶ " } else { "   " },
            clean(&r["id"]).unwrap_or_else(|| "—".into())
        );
        if selected {
            head.push_str(if retried {
                " [first pick]"
            } else {
                " [selected]"
            });
        }
        if let Some(n) = r["n"].as_u64() {
            head.push_str(&format!(" · n={n}"));
        }
        if let Some(problem) = health_problem(r) {
            head.push_str(&format!(" · {problem}"));
        }
        out.push(line(if selected { Header } else { Body }, head));
        let c = &r["components"];
        let mut neutral = |v: &Value, missing: bool| {
            let mut text = number(v);
            if missing {
                unknown = true;
                text.push('?');
            }
            text
        };
        let cost = neutral(&c["cost"], r["cost_known"] == false);
        let speed = neutral(&c["speed"], r.get("mean_ms").is_some_and(Value::is_null));
        let idle = match r["idle_ms"].as_u64() {
            Some(ms) => duration(ms),
            None if r["idle_known"] == true => "new".into(),
            None => "—".into(),
        };
        out.push(line(
            ScoreRow,
            [
                number(&r["total"]),
                number(&c["success"]),
                cost,
                speed,
                number(&c["tag"]),
                number(&c["health"]),
                idle,
            ]
            .join("\t"),
        ));
    }
    if unknown {
        out.push(line(Dim, "  ? = not measured; scored neutral".into()));
    }
    out.push(line(
        Dim,
        "  n = past outcomes behind success · idle is never scored".into(),
    ));
    out
}

/// A score row as drawn: aligned columns, or labelled pairs when `width`
/// cannot hold them (the header row is then dropped).
pub(super) fn draw_row(text: &str, width: usize) -> Vec<String> {
    let cells: Vec<&str> = text.split('\t').collect();
    if width >= INDENT + CELLS.iter().sum::<usize>() {
        let row: String = cells
            .iter()
            .zip(CELLS)
            .map(|(c, w)| format!("{c:>w$}"))
            .collect();
        return vec![format!("{}{row}", " ".repeat(INDENT))];
    }
    if cells.first() == Some(&COLUMNS[0]) {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    for (label, cell) in COLUMNS.iter().zip(cells) {
        let pair = format!("{label} {cell}");
        match out.last_mut() {
            Some(last) if last.chars().count() + 2 + pair.chars().count() <= width => {
                last.push_str("  ");
                last.push_str(&pair);
            }
            _ => out.push(format!("  {pair}")),
        }
    }
    out
}
