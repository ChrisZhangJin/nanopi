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
pub(crate) fn had_provider_failure(dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join("events.jsonl")) else {
        return false;
    };
    text.lines().fold(false, |fault, l| {
        let event = serde_json::from_str::<serde_json::Value>(l).ok();
        match event.as_ref().and_then(|v| v["kind"].as_str()) {
            Some("provider_failure") => true,
            // Failures before a model transfer belong to the old model.
            Some("transfer") => false,
            _ => fault,
        }
    })
}

/// Parse one agent archive. `None` without a `report.md` or when its state is
/// not terminal; missing optional pieces default to zero / empty. The
/// identity is exactly what the brief recorded: an old archive is never
/// completed by guessing (see [`outcome_from_archive_with_route`]).
pub fn outcome_from_archive(dir: &Path) -> Option<OutcomeRow> {
    outcome_from_archive_with_route(dir, None)
}

/// The `(account, model)` to store for a dispatch: the live registry
/// entry's resolved route when it names both (the identity the worker
/// actually ran on), else the brief's own values untouched — empty or
/// `(inherit)` stay as written, so history can tell them apart later.
fn stored_identity(
    brief_account: Option<String>,
    brief_model: Option<String>,
    live: Option<&crate::worker_routing::RouteRecord>,
) -> (String, String) {
    let usable = |v: Option<&str>| {
        v.map(str::trim)
            .filter(|s| !s.is_empty() && *s != "(inherit)")
            .map(str::to_owned)
    };
    if let Some(r) = live {
        if let (Some(account), Some(model)) =
            (usable(r.account.as_deref()), usable(r.model.as_deref()))
        {
            return (account, model);
        }
    }
    (
        brief_account.unwrap_or_default(),
        brief_model.unwrap_or_default(),
    )
}

/// [`outcome_from_archive`] for a dispatch this process tracked: `live` is
/// the registry entry's resolved [`RouteRecord`](crate::worker_routing::RouteRecord)
/// (todo 0.19.1 #6). A complete live route outranks a brief that lacks the
/// identity (`model: (inherit)`, no `account:`); an incomplete one changes
/// nothing. Backfill has no live entry and always passes `None`.
pub fn outcome_from_archive_with_route(
    dir: &Path,
    live: Option<&crate::worker_routing::RouteRecord>,
) -> Option<OutcomeRow> {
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
    let (account, model) = stored_identity(fm("account"), fm("model"), live);

    Some(OutcomeRow {
        run,
        agent,
        at,
        account,
        model,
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

/// Explicit goal tags of every archived dispatch under `root` (todo 0.19.1
/// #3): all `goals[].tag` of each readable `plan.json`, paired with the
/// dispatch time (`started` in `brief.md`, else 0). Archives whose brief
/// names a test or unknown `(account, model)` are skipped (same rule as
/// routing, [`super::outcome::routable_identity`]); an unreadable plan or
/// a goal without a tag contributes nothing. Nothing is inferred from
/// goal text. Not normalised or deduplicated here — the store does that.
pub fn archived_goal_tags(root: &Path) -> Vec<(String, i64)> {
    let mut out = Vec::new();
    for dir in archive_dirs(root) {
        let Some(plan) = crate::agent::brief::load_plan(&dir) else {
            continue;
        };
        let brief = std::fs::read_to_string(dir.join("brief.md")).unwrap_or_default();
        let fm = |k: &str| front_matter_get(&brief, k).unwrap_or_default();
        if !super::outcome::routable_identity(&fm("account"), &fm("model")) {
            continue;
        }
        let at = rfc3339_ms(&fm("started")).unwrap_or(0);
        out.extend(
            plan.goals
                .iter()
                .filter_map(|g| g.tag.clone())
                .map(|t| (t, at)),
        );
    }
    out
}

/// Backfill `goal_tags` from history once per start, in the background
/// (todo 0.19.1 #3): trusted `dispatch_outcomes.tag` rows plus the
/// explicit goal tags of the project archive at `cwd`'s `.nanopi/agents`.
/// Idempotent and never overwrites (see
/// [`super::outcome::Store::backfill_goal_tags`]), so running it on every
/// start is safe; it never blocks or fails the caller. Only an existing
/// store is touched (a fresh install has no history). Under `cfg(test)`
/// nothing runs unless the caller owns the scratch home.
pub fn backfill_goal_tags_in_background(home: &Path, cwd: &Path) {
    if home.as_os_str().is_empty() {
        return;
    }
    #[cfg(test)]
    if !crate::owns_test_home() {
        return;
    }
    let path = super::db_path_in(home);
    if !path.exists() {
        return;
    }
    let root = crate::paths::project_agents_dir(cwd);
    let spawned = std::thread::Builder::new()
        .name("stats-goal-tag-backfill".into())
        .spawn(move || {
            let archived = if root.is_dir() {
                archived_goal_tags(&root)
            } else {
                Vec::new()
            };
            let r = super::tool_durations::Store::open(&path)
                .and_then(|mut s| s.backfill_goal_tags(&archived));
            if let Err(e) = r {
                crate::note!("nanopi: debug: goal tag backfill: {e}");
            }
        });
    if let Err(e) = spawned {
        crate::note!("nanopi: debug: goal tag backfill thread: {e}");
    }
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
