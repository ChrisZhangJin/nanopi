//! Read one finished worker archive (`<project>/.nanopi/agents/<run>/<aN>/`)
//! into an [`OutcomeRow`] (v0.19 phase 1b). Pure over the files: used when an
//! agent reaches a terminal state and, later, by the history backfill.

use std::path::Path;

use crate::agent::brief::front_matter_get;

use super::outcome::{outcome_score, OutcomeRow};

/// Terminal states a report may carry.
const TERMINAL: [&str; 5] = ["done", "limit_reached", "failed", "stopped", "interrupted"];

fn rfc3339_ms(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s.trim()).ok().map(|t| t.timestamp_millis())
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
        .and_then(|v| v.get("steps").and_then(|s| s.as_array()).map(|a| a.len() as u32))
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
        regex::Regex::new(r"(?:exit(?:[ _]?code)?|退出码?)[ \t]*[:=→]?[ \t]*(-?[0-9]+)").expect("static regex")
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
        let Some(item) = line.trim_start().strip_prefix("- ") else { continue };
        let lower = item.to_ascii_lowercase();
        if lower.contains("grep") || lower.contains("rg ") || lower.starts_with("rg") {
            continue;
        }
        if re.captures_iter(&lower).any(|c| c[1].parse::<i64>().map(|n| n != 0).unwrap_or(false)) {
            failed += 1;
        }
    }
    failed
}

/// Any `provider_failure` event in `events.jsonl` (approximation of an
/// account-level provider fault).
fn had_provider_failure(dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join("events.jsonl")) else { return false };
    text.lines().any(|l| {
        serde_json::from_str::<serde_json::Value>(l)
            .ok()
            .and_then(|v| v.get("kind").and_then(|k| k.as_str()).map(|k| k == "provider_failure"))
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
    let num = |k: &str| front_matter_get(&report, k).and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0);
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(state: &str, done: u32, total: u32, extra_brief: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("20261212-224135-d579ae6f").join("a3");
        std::fs::create_dir_all(dir.join("steps")).unwrap();
        std::fs::write(
            dir.join("brief.md"),
            format!(
                "---\nid: a3\nmodel: anthropic/m\nstate: {state}\nstarted: 2026-12-13T00:00:00+08:00\naccount: office\ndifficulty: easy\n{extra_brief}---\n\n# Brief\n"
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("report.md"),
            format!("---\nid: a3\nstate: {state}\nended: 2026-12-13T00:05:00+08:00\nturns: 2\ntokens: 1000\n---\n\n# Report\n"),
        )
        .unwrap();
        let steps: Vec<_> = (1..=total).map(|i| serde_json::json!({"text": format!("s{i}"), "goal": 1})).collect();
        std::fs::write(dir.join("plan.json"), serde_json::json!({"v": 2, "steps": steps}).to_string()).unwrap();
        for i in 1..=done {
            std::fs::write(dir.join("steps").join(format!("{i:02}.md")), "# Step\n\n## Checks\n\n- build exit 0\n").unwrap();
        }
        (tmp, dir)
    }

    #[test]
    fn done_all_steps_scores_one() {
        let (_t, dir) = archive("done", 3, 3, "");
        let row = outcome_from_archive(&dir).unwrap();
        assert_eq!(row.score, Some(1.0));
        assert_eq!((row.run.as_str(), row.agent.as_str()), ("20261212-224135-d579ae6f", "a3"));
        assert_eq!((row.steps_done, row.steps_total, row.turns, row.tokens), (3, 3, 2, 1000));
        assert_eq!(row.duration_ms, 300_000);
        assert_eq!((row.account.as_str(), row.model.as_str(), row.difficulty.as_str()), ("office", "anthropic/m", "easy"));
    }

    #[test]
    fn limit_reached_half_scores_quarter() {
        let (_t, dir) = archive("limit_reached", 2, 4, "");
        assert_eq!(outcome_from_archive(&dir).unwrap().score, Some(0.25));
    }

    #[test]
    fn user_stop_is_not_a_sample() {
        let (_t, dir) = archive("stopped", 1, 3, "stop_by: user\n");
        let row = outcome_from_archive(&dir).unwrap();
        assert_eq!(row.stop_by.as_deref(), Some("user"));
        assert_eq!(row.score, None);
    }

    #[test]
    fn verify_failed_scores_point_two() {
        let (_t, dir) = archive("done", 3, 3, "worktree_outcome: verify_failed\n");
        assert_eq!(outcome_from_archive(&dir).unwrap().score, Some(0.2));
    }

    #[test]
    fn no_report_or_non_terminal_is_none() {
        let (_t, dir) = archive("running", 0, 2, "");
        assert!(outcome_from_archive(&dir).is_none());
        std::fs::remove_file(dir.join("report.md")).unwrap();
        assert!(outcome_from_archive(&dir).is_none());
    }

    #[test]
    fn failed_last_check_and_provider_fault() {
        let (_t, dir) = archive("done", 2, 2, "");
        std::fs::write(
            dir.join("steps").join("02.md"),
            "# Step\n\n## Checks\n\n- cargo test → exit 101\n- grep foo → exit 1 (none left)\n- build exit 0\n\n## Other\n- exit 3\n",
        )
        .unwrap();
        let row = outcome_from_archive(&dir).unwrap();
        assert_eq!((row.checks_failed, row.score), (1, Some(0.2)));
        std::fs::write(dir.join("events.jsonl"), "{\"at\":1,\"kind\":\"provider_failure\"}\n").unwrap();
        let row = outcome_from_archive(&dir).unwrap();
        assert!(row.provider_fault);
        assert_eq!(row.score, None);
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
