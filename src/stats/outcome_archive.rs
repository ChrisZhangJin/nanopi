//! Read one finished worker archive (`<project>/.nanopi/agents/<run>/<aN>/`)
//! into an [`OutcomeRow`] (v0.19 phase 1b). Pure over the files: used when an
//! agent reaches a terminal state and, later, by the history backfill.

use std::path::Path;

use crate::agent::brief::front_matter_get;

use super::outcome::{outcome_score, OutcomeRow};

/// Terminal states a report may carry.
const TERMINAL: [&str; 5] = ["done", "limit_reached", "failed", "stopped", "interrupted"];

fn rfc3339_ms(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s.trim())
        .ok()
        .map(|t| t.timestamp_millis())
}

/// Step numbers of the submitted `steps/NN.md` files, ascending.
fn submitted_steps(dir: &Path) -> Vec<u32> {
    let mut out: Vec<u32> = std::fs::read_dir(dir.join("steps"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let stem = name.to_str()?.strip_suffix(".md")?.to_string();
            if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            stem.parse().ok()
        })
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Planned step count: `plan.json`'s `steps` array length (0 if unreadable).
fn planned_steps(dir: &Path) -> u32 {
    std::fs::read(dir.join("plan.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| {
            v.get("steps")
                .and_then(|s| s.as_array())
                .map(|a| a.len() as u32)
        })
        .unwrap_or(0)
}

/// Failed entries in the `## Checks` section of one step file: a bullet
/// reporting an explicit non-zero exit code. Conservative on purpose: a
/// search tool's "no match" exit 1 (grep/rg) is not a failure, and free text
/// without an explicit exit code never counts.
pub fn count_failed_checks(step_md: &str) -> u32 {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    // Matched against the ASCII-lowercased item (the crate is built without
    // Unicode case folding).
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(?:exit(?:[ _]?code)?|退出码?)[ \t]*[:=→]?[ \t]*(-?[0-9]+)")
            .expect("static regex")
    });
    let mut in_checks = false;
    let mut failed = 0;
    for line in step_md.lines() {
        if line.starts_with("## ") {
            in_checks = line.trim_end() == "## Checks";
            continue;
        }
        if !in_checks {
            continue;
        }
        let Some(item) = line.trim_start().strip_prefix("- ") else {
            continue;
        };
        let lower = item.to_ascii_lowercase();
        if lower.contains("grep") || lower.contains("rg ") || lower.starts_with("rg") {
            continue;
        }
        if re
            .captures_iter(&lower)
            .any(|c| c[1].parse::<i64>().map(|n| n != 0).unwrap_or(false))
        {
            failed += 1;
        }
    }
    failed
}

/// Any `provider_failure` event in `events.jsonl` (approximation of an
/// account-level provider fault).
fn had_provider_failure(dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join("events.jsonl")) else {
        return false;
    };
    text.lines().any(|l| {
        serde_json::from_str::<serde_json::Value>(l)
            .ok()
            .and_then(|v| {
                v.get("kind")
                    .and_then(|k| k.as_str())
                    .map(|k| k == "provider_failure")
            })
            .unwrap_or(false)
    })
}

/// Parse one agent archive. `None` without a `report.md` or when its state is
/// not terminal; missing optional pieces default to zero / empty.
pub fn outcome_from_archive(dir: &Path) -> Option<OutcomeRow> {
    let report = std::fs::read_to_string(dir.join("report.md")).ok()?;
    let state = front_matter_get(&report, "state")?;
    if !TERMINAL.contains(&state.as_str()) {
        return None;
    }
    let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap_or_default();
    let fm = |k: &str| front_matter_get(&brief, k).filter(|v| !v.trim().is_empty());
    let agent = dir.file_name()?.to_str()?.to_string();
    let run = dir.parent()?.file_name()?.to_str()?.to_string();

    let steps = submitted_steps(dir);
    let steps_total = planned_steps(dir);
    let steps_done = steps.len() as u32;
    let checks_failed = steps
        .last()
        .and_then(|n| std::fs::read_to_string(dir.join("steps").join(format!("{n:02}.md"))).ok())
        .map(|t| count_failed_checks(&t))
        .unwrap_or(0);
    let worktree_outcome = fm("worktree_outcome");
    let stop_by = fm("stop_by");
    let provider_fault = had_provider_failure(dir);
    let score = outcome_score(
        &state,
        steps_done,
        steps_total,
        worktree_outcome.as_deref(),
        checks_failed,
        stop_by.as_deref(),
        provider_fault,
    );

    let started = fm("started").and_then(|s| rfc3339_ms(&s));
    let ended = front_matter_get(&report, "ended").and_then(|s| rfc3339_ms(&s));
    let at = ended.unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    let duration_ms = match (started, ended) {
        (Some(s), Some(e)) if e > s => (e - s) as u64,
        _ => 0,
    };
    let num = |k: &str| {
        front_matter_get(&report, k)
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0)
    };
    let cache = crate::agent::brief::read_cache_sample(dir);

    Some(OutcomeRow {
        run,
        agent,
        at,
        account: fm("account").unwrap_or_default(),
        model: fm("model").unwrap_or_default(),
        difficulty: fm("difficulty").unwrap_or_default(),
        steps_total,
        steps_done,
        state,
        worktree_outcome,
        checks_failed,
        stop_by,
        provider_fault,
        superseded_by: None,
        score,
        turns: num("turns"),
        tokens: num("tokens"),
        duration_ms,
        cache_hits: cache.map(|c| c.hits).unwrap_or(0),
        cache_input: cache.map(|c| c.input).unwrap_or(0),
        tag: crate::agent::brief::load_plan(dir).and_then(|p| p.tag().map(str::to_owned)),
    })
}

/// Counts of one [`backfill`] pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackfillCounts {
    pub scanned: usize,
    pub recorded: usize,
    /// Not terminal (or no report) / terminal but not a sample (`score` None).
    pub skipped: usize,
}

fn is_agent_dir_name(name: &str) -> bool {
    name.strip_prefix('a')
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// Agent archive directories under `root`: `root/<run>/a<N>/`, or
/// `root/a<N>/` when `root` is itself a run directory. Sorted.
pub fn archive_dirs(root: &Path) -> Vec<std::path::PathBuf> {
    let subdirs = |d: &Path| -> Vec<std::path::PathBuf> {
        let mut v: Vec<_> = std::fs::read_dir(d)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        v.sort();
        v
    };
    let name_ok = |p: &Path| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_agent_dir_name)
    };
    let mut out = Vec::new();
    for child in subdirs(root) {
        if name_ok(&child) {
            out.push(child);
        } else {
            out.extend(subdirs(&child).into_iter().filter(|g| name_ok(g)));
        }
    }
    out
}

/// Import every finished, scored archive under `root` with
/// [`super::outcome::Store::record_outcome`] (an upsert on `(run, agent)`,
/// so a rerun changes nothing). Stops with unknown source score `None`
/// and are skipped, as are non-terminal archives.
pub fn backfill(
    store: &mut super::tool_durations::Store,
    root: &Path,
) -> Result<BackfillCounts, String> {
    let mut c = BackfillCounts::default();
    for dir in archive_dirs(root) {
        c.scanned += 1;
        match outcome_from_archive(&dir) {
            Some(row) if row.score.is_some() => {
                store.record_outcome(&row)?;
                c.recorded += 1;
            }
            _ => c.skipped += 1,
        }
    }
    Ok(c)
}

/// `nanopi stats backfill-outcomes [dir]`: `dir` defaults to the project
/// archive root of `cwd`. Opens (creating) the default store.
pub fn backfill_lines(dir: Option<&str>, cwd: &Path) -> Vec<String> {
    let root = match dir {
        Some(d) => cwd.join(d),
        None => crate::paths::project_agents_dir(cwd),
    };
    if !root.is_dir() {
        return vec![format!(
            "stats: no agent archive directory at {}",
            root.display()
        )];
    }
    let result =
        super::tool_durations::Store::open_default().and_then(|mut s| backfill(&mut s, &root));
    match result {
        Ok(c) => vec![format!(
            "scanned {}, recorded {}, skipped {} (not terminal / unscored)",
            c.scanned, c.recorded, c.skipped
        )],
        Err(e) => vec![format!("stats: {e}")],
    }
}

/// Manual read-only trial over a real archive:
/// `NANOPI_TRIAL_ARCHIVE=<dir> cargo test --lib trial_parse -- --ignored --nocapture`.
#[cfg(test)]
#[test]
#[ignore]
fn trial_parse() {
    let dir = std::env::var("NANOPI_TRIAL_ARCHIVE").expect("NANOPI_TRIAL_ARCHIVE");
    println!("TRIAL {:?}", outcome_from_archive(Path::new(&dir)));
}

#[cfg(test)]
mod tests;
