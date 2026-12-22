use crate::mode::tui::*;
use crate::tool::job::{JobState, JobView};

/// `/jobs` usage line, shown on any bad argument.
pub(in crate::mode::tui) const JOBS_USAGE: &str =
    "Usage: /jobs | /jobs <id> | /jobs cancel <id|all> | /jobs clean";

/// Lines of output `/jobs <id>` shows.
pub(in crate::mode::tui) const JOBS_TAIL_LINES: usize = 40;

/// What `/jobs cancel` was asked to cancel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::mode::tui) enum JobsCancelTarget {
    All,
    /// A short id (`j-1234`) or a hex prefix.
    Id(String),
}

/// A parsed `/jobs` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::mode::tui) enum JobsCmd {
    List,
    Show(String),
    Cancel(JobsCancelTarget),
    Clean,
}

/// Whether `/jobs` may run right now or must ask first. Only `cancel`
/// ever asks, and only while a turn is streaming: the model may be about
/// to `job_wait` on that job (design §5.6). Everything else is read-only
/// or harmless and runs at any time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::mode::tui) enum JobsGate {
    Run,
    Confirm,
}

pub(in crate::mode::tui) fn jobs_gate(cmd: &JobsCmd, streaming: bool) -> JobsGate {
    match cmd {
        JobsCmd::Cancel(_) if streaming => JobsGate::Confirm,
        _ => JobsGate::Run,
    }
}

fn valid_handle(word: &str) -> bool {
    !word.is_empty()
        && word.len() <= 40
        && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Parse the argument string after `/jobs`. Anything unrecognised is
/// `Err(JOBS_USAGE)` and does nothing.
pub(in crate::mode::tui) fn parse_jobs_args(arg: &str) -> Result<JobsCmd, String> {
    let usage = || JOBS_USAGE.to_string();
    let words: Vec<&str> = arg.split_whitespace().collect();
    match words.as_slice() {
        [] | ["list"] | ["ls"] => Ok(JobsCmd::List),
        ["clean"] => Ok(JobsCmd::Clean),
        ["cancel", "all"] => Ok(JobsCmd::Cancel(JobsCancelTarget::All)),
        ["cancel", id] if valid_handle(id) => Ok(JobsCmd::Cancel(JobsCancelTarget::Id(
            id.to_ascii_lowercase(),
        ))),
        [id] if valid_handle(id) && !matches!(*id, "cancel") => {
            Ok(JobsCmd::Show(id.to_ascii_lowercase()))
        }
        _ => Err(usage()),
    }
}

/// How a job's state reads in the table: a clean exit is `done`, a
/// non-zero one `failed`.
pub(in crate::mode::tui) fn state_word(v: &JobView) -> &'static str {
    match v.state {
        JobState::Exited if v.exit_code.is_some_and(|c| c != 0) => "failed",
        JobState::Exited => "done",
        s => s.as_str(),
    }
}

/// Whole-second `hms` label of a millisecond count (a thin wrapper, not a
/// separate format).
fn dur(ms: u64) -> String {
    crate::util::duration::hms(ms / 1000)
}

/// The jobs the table lists: not cleaned, running first, then the
/// finished ones most recently ended first.
pub(in crate::mode::tui) fn visible_sorted(mut views: Vec<JobView>) -> Vec<JobView> {
    views.retain(|v| !v.dismissed);
    views.sort_by_key(|v| (v.state.is_terminal(), v.ended_ago_ms.unwrap_or(0)));
    views
}

/// `workers: a3 1 running · a5 0` for the live workers; `None` when no
/// worker is live. Input: `(agent id, running job count)`.
pub(in crate::mode::tui) fn workers_line(workers: &[(String, usize)]) -> Option<String> {
    if workers.is_empty() {
        return None;
    }
    let parts: Vec<String> = workers
        .iter()
        .map(|(id, n)| {
            if *n > 0 {
                format!("{id} {n} running")
            } else {
                format!("{id} 0")
            }
        })
        .collect();
    Some(format!("workers: {}", parts.join(" · ")))
}

/// Running jobs per live worker, read from the timeline view the tick
/// already cached (`Phase::Job` spans still open). No file is read here.
pub(in crate::mode::tui) fn worker_job_counts(app: &App) -> Vec<(String, usize)> {
    use crate::agent::worker_timeline::Phase;
    app.agents_view
        .agents()
        .iter()
        .filter(|a| !a.state.is_terminal())
        .map(|a| {
            let n = a.live.as_ref().map_or(0, |l| {
                l.active.iter().filter(|s| s.ph == Phase::Job).count()
            });
            (a.id.clone(), n)
        })
        .collect()
}

/// The table as plain lines (header, one row per job, worker summary).
pub(in crate::mode::tui) fn jobs_table_lines(
    views: Vec<JobView>,
    workers: &[(String, usize)],
    width: usize,
) -> Vec<String> {
    let views = visible_sorted(views);
    let mut out = Vec::new();
    if views.is_empty() {
        out.push("no background jobs".to_string());
    } else {
        out.push(format!(
            " {:<7} {:<10} {:<7} {:<6} {:<8} {:<5} command",
            "id", "state", "time", "quiet", "output", "exit"
        ));
        for v in &views {
            let quiet = if v.state.is_terminal() {
                "-".to_string()
            } else {
                dur(v.quiet_ms)
            };
            let exit = v.exit_code.map_or("-".to_string(), |c| c.to_string());
            let label = v.label.as_deref().unwrap_or("");
            let head = format!(
                " {:<7} {:<10} {:<7} {:<6} {:<8} {:<5} ",
                v.short_id,
                state_word(v),
                dur(v.elapsed_ms),
                quiet,
                crate::archive::format_bytes(v.out_bytes),
                exit,
            );
            let room = width.saturating_sub(head.chars().count());
            out.push(format!(
                "{head}{}",
                agents_strip::truncate_to_width(label, room)
            ));
        }
    }
    if let Some(line) = workers_line(workers) {
        out.push(line);
    }
    out
}

/// The confirmation question for a streaming `/jobs cancel`.
pub(in crate::mode::tui) fn cancel_prompt(target: &JobsCancelTarget, running: usize) -> String {
    match target {
        JobsCancelTarget::All => {
            format!("Cancel all {running} running jobs? The model may be waiting on them [y/N]")
        }
        JobsCancelTarget::Id(id) => format!(
            "Cancel {}? The model may be waiting on it [y/N]",
            agents_strip::sanitize(id)
        ),
    }
}
