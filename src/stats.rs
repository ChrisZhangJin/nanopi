//! Independent statistics module (`crate::stats`): time statistics with one
//! SQLite store, `~/.nanopi/stats.db` (file 0600, dir 0700), schema version
//! via `PRAGMA user_version`. First dataset: the watchdog's per-class tool
//! duration baseline ([`tool_durations`], `/stats tools`) and per-request model
//! response samples ([`model_response`], `/stats model-response`). Later
//! statistics each get their own submodule and table here.

pub mod calibration;
pub mod model_response;
pub mod outcome;
pub mod outcome_archive;
pub mod rotation;
pub mod rubric;
pub mod tool_durations;

use std::path::{Path, PathBuf};

/// Run a `/stats …` argument string for a session in `cwd` (shared by the
/// TUI and `nanopi stats`). The bool is false for a usage error or a
/// `stats:` failure line.
pub fn command_lines(arg: &str, cwd: &Path) -> (Vec<String>, bool) {
    use tool_durations::StatsCmd;
    let lines = match tool_durations::parse_stats_args(arg) {
        StatsCmd::Tools { all, filter } => {
            tool_durations::stats_lines(&crate::watchdog::repo_name(cwd), all, filter.as_deref())
        }
        StatsCmd::ModelResponse { filter } => model_response::stats_lines(filter.as_deref()),
        StatsCmd::Outcomes { filter, unknown } => {
            if unknown {
                outcome::unknown_stats_lines(filter.as_deref())
            } else {
                outcome::stats_lines(filter.as_deref())
            }
        }
        StatsCmd::Compaction { filter } => {
            compaction_lines(crate::paths::nanopi_home().as_deref(), filter.as_deref())
        }
        StatsCmd::Difficulty { history } => calibration::stats_lines(history),
        // `nanopi stats` is within reach of the model's shell.
        StatsCmd::ChangeDifficulty(_) => vec![
            "stats: only the user can change the difficulty rubric; run this command in the \
             nanopi TUI"
                .into(),
        ],
        StatsCmd::BackfillOutcomes { dir } => outcome_archive::backfill_lines(dir.as_deref(), cwd),
        StatsCmd::Usage(msg) => {
            return (
                msg.lines().map(str::to_string).collect(),
                arg.trim().is_empty(),
            );
        }
    };
    let ok = !lines.first().is_some_and(|l| l.starts_with("stats:"));
    (lines, ok)
}

/// Render `/stats compaction [filter]`: recent compaction passes (newest
/// first) with their summary call, retained-label ratio, and continuation
/// rounds. Read-only over `<nanopi_home>/compaction_metrics.jsonl`; a
/// missing home or file shows "No compaction measurements." — the same
/// "nothing recorded yet" shape as `/stats model-response`.
pub fn compaction_lines(home: Option<&Path>, filter: Option<&str>) -> Vec<String> {
    use crate::agent::compact_metrics::{read_rows, Outcome};
    use crate::event::Usage;

    fn usage_line(usage: Option<&Usage>) -> String {
        let Some(usage) = usage else {
            return "tokens=unknown cache=unknown".into();
        };
        let cache = usage
            .cache_sample
            .filter(|s| s.input > 0 && s.hits <= s.input)
            .map_or_else(
                || "unknown".into(),
                |s| {
                    format!(
                        "{:.1}% ({}/{} hit, {} miss)",
                        100.0 * s.hits as f64 / s.input as f64,
                        s.hits,
                        s.input,
                        s.input - s.hits
                    )
                },
            );
        format!(
            "in={} out={} cache={cache}",
            usage.input_tokens, usage.output_tokens
        )
    }

    let rows = home.map(|home| read_rows(home, filter)).unwrap_or_default();
    if rows.is_empty() {
        return vec!["No compaction measurements.".into()];
    }
    let mut lines =
        vec!["Recent compaction checks (provider token counts; monetary cost unknown)".into()];
    for (row, continuation) in rows.into_iter().rev() {
        let outcome = match row.outcome {
            Outcome::Committed => "committed",
            Outcome::Skipped => "skipped",
            Outcome::Failed => "failed",
        };
        lines.push(format!(
            "{} {}: {} ({}, {}) {} ms{}",
            row.timestamp,
            row.model,
            outcome,
            row.trigger,
            row.reason,
            row.compact_elapsed_ms,
            if row.over_window {
                " [over window]"
            } else {
                ""
            }
        ));
        if let Some(summary) = &row.summary {
            lines.push(format!(
                "  Summary: {} / {} / {} / {} ms / {}",
                summary.model,
                summary.provider_family,
                if summary.same_prefix_path {
                    "prefix append"
                } else {
                    "independent"
                },
                summary.summarize_elapsed_ms,
                usage_line(summary.usage.as_ref())
            ));
        } else {
            lines.push("  Summary: no measured call".into());
        }
        lines.push(format!(
            "  Retained explicit labels (exact lines): {}",
            row.retention.map_or_else(
                || "unknown".into(),
                |r| format!("{}/{}", r.exact, r.explicit)
            )
        ));
        if let Some(next) = continuation {
            lines.push(format!(
                "  Continuation: {} / {} rounds / {} ms",
                next.model,
                next.rounds.len(),
                next.elapsed_ms
            ));
            let mut total_in = 0u64;
            let mut total_out = 0u64;
            let mut complete = true;
            for (i, round) in next.rounds.iter().enumerate() {
                lines.push(format!(
                    "    Round {}: ~{} prompt chars / {} ms / {}",
                    i + 1,
                    round.prompt_chars,
                    round.elapsed_ms,
                    usage_line(round.usage.as_ref())
                ));
                if let Some(u) = &round.usage {
                    total_in += u64::from(u.input_tokens);
                    total_out += u64::from(u.output_tokens);
                } else {
                    complete = false;
                }
            }
            if let Some(summary) = &row.summary {
                if let Some(u) = &summary.usage {
                    total_in += u64::from(u.input_tokens);
                    total_out += u64::from(u.output_tokens);
                } else {
                    complete = false;
                }
            }
            if complete {
                lines.push(format!("  Total: in={total_in} out={total_out} tokens"));
            } else {
                lines.push("  Total tokens: unknown (incomplete usage)".into());
            }
        } else {
            lines.push("  Continuation: unknown".into());
        }
    }
    lines
}

/// Where the statistics store lives: `<nanopi_home>/stats.db`.
pub fn db_path() -> Option<PathBuf> {
    Some(db_path_in(&crate::paths::nanopi_home()?))
}

/// The store inside an explicit home directory.
pub fn db_path_in(home: &Path) -> PathBuf {
    home.join("stats.db")
}

/// A store error as the `stats store: …` line every submodule reports.
pub(crate) fn sql_err(e: rusqlite::Error) -> String {
    format!("stats store: {e}")
}

/// Another connection holds the lock, so the same statement may succeed later.
pub(crate) fn is_contention(e: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
    matches!(e.sqlite_error_code(), Some(DatabaseBusy | DatabaseLocked))
}

/// `v` as an SQLite INTEGER, saturating at `i64::MAX`.
pub(crate) fn clamp_i64(v: u64) -> i64 {
    v.min(i64::MAX as u64) as i64
}

/// Rename `src` (with its possible `-wal` / `-shm` companions) to a
/// non-clobbering timestamped backup next to itself. Best-effort: a missing
/// file is not an error, failures are debug-logged, startup never fails here.
/// The old database is kept, never deleted.
fn backup_sqlite_file(src: &Path) {
    let Ok(meta) = std::fs::metadata(src) else {
        return;
    };
    if !meta.is_file() {
        return;
    }
    let (dir, name) = match (src.parent(), src.file_name().and_then(|n| n.to_str())) {
        (Some(d), Some(n)) => (d, n.to_owned()),
        _ => return,
    };
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    // First choice `.<name>.backup-<stamp>`, then `.2`, `.3`, …: never overwrite.
    let mut target = dir.join(format!(".{name}.backup-{stamp}"));
    let mut n = 1;
    while target.exists() {
        n += 1;
        target = dir.join(format!(".{name}.backup-{stamp}.{n}"));
    }
    if let Err(e) = std::fs::rename(src, &target) {
        crate::note!("nanopi: debug: cannot back up {}: {e}", src.display());
        return;
    }
    // A stale `-wal`/`-shm` of the old database would corrupt a future
    // `ratings.db`; move it next to the backup. Missing companions are fine.
    let Some(backup) = target.file_name().and_then(|f| f.to_str()) else {
        return;
    };
    for suffix in ["-wal", "-shm"] {
        let old = dir.join(format!("{name}{suffix}"));
        if old.is_file() {
            let _ = std::fs::rename(&old, dir.join(format!("{backup}{suffix}")));
        }
    }
}

/// First open of the new store: rename the old ratings database (kept, never
/// deleted) and remove the two legacy JSON baseline files. Missing files are
/// fine; failures never block startup.
fn migrate_old_files(home: &Path) {
    backup_sqlite_file(&home.join("feedback").join("ratings.db"));
    // Pre-SQLite baseline cache: only these two files, a missing one is fine.
    let cache = home.join("cache");
    let _ = std::fs::remove_file(cache.join("tool-durations.json"));
    let _ = std::fs::remove_file(cache.join("baseline.key"));
}

#[cfg(test)]
mod tests;
