use crate::mode::tui::*;
use crate::tool::job::{CancelRequest, JobManager, JobTail};

/// Run one `/jobs` command against `jobs` (`None`: this process never
/// started a job) and return the lines to print with their colours. Pure
/// of the terminal, so the tests drive it directly.
pub(in crate::mode::tui) fn jobs_command_lines(
    cmd: &JobsCmd,
    jobs: Option<&JobManager>,
    workers: &[(String, usize)],
    width: usize,
) -> Vec<(String, Color)> {
    let gray = Color::Gray;
    let dim = Color::DarkGray;
    match cmd {
        JobsCmd::List => {
            jobs_table_lines(jobs.map(|m| m.views()).unwrap_or_default(), workers, width)
                .into_iter()
                .enumerate()
                .map(|(i, l)| (l, if i == 0 { dim } else { gray }))
                .collect()
        }
        JobsCmd::Show(id) => {
            let Some(m) = jobs else {
                return vec![(
                    format!("no job {}", agents_strip::sanitize(id)),
                    Color::Yellow,
                )];
            };
            match m.tail_lines(id, JOBS_TAIL_LINES) {
                JobTail::Unknown => vec![(
                    format!(
                        "no job {} (or the id is ambiguous)",
                        agents_strip::sanitize(id)
                    ),
                    Color::Yellow,
                )],
                JobTail::Cleaned => vec![(
                    "output cleaned up (the job ended more than 10 minutes ago)".to_string(),
                    Color::Yellow,
                )],
                JobTail::Lines(lines) if lines.is_empty() => {
                    vec![("(no output yet)".to_string(), dim)]
                }
                JobTail::Lines(lines) => lines
                    .into_iter()
                    .map(|l| (agents_strip::sanitize(&l), gray))
                    .collect(),
            }
        }
        JobsCmd::Cancel(target) => {
            let Some(m) = jobs else {
                return vec![("no background jobs".to_string(), dim)];
            };
            match target {
                JobsCancelTarget::All => {
                    let ids = m.request_cancel_all();
                    if ids.is_empty() {
                        vec![("no running jobs".to_string(), dim)]
                    } else {
                        vec![(format!("cancelling {}", ids.join(", ")), Color::Yellow)]
                    }
                }
                JobsCancelTarget::Id(id) => match m.request_cancel(id) {
                    CancelRequest::Unknown => vec![(
                        format!(
                            "no job {} (or the id is ambiguous)",
                            agents_strip::sanitize(id)
                        ),
                        Color::Yellow,
                    )],
                    CancelRequest::AlreadyDone(state) => vec![(
                        format!(
                            "{} already ended ({})",
                            agents_strip::sanitize(id),
                            state.as_str()
                        ),
                        dim,
                    )],
                    CancelRequest::Requested(short) => {
                        vec![(format!("cancelling {short}"), Color::Yellow)]
                    }
                },
            }
        }
        JobsCmd::Clean => {
            let n = jobs.map_or(0, |m| m.clean());
            vec![(format!("cleaned {n} finished job(s)"), dim)]
        }
    }
}

fn running_count(jobs: Option<&JobManager>) -> usize {
    jobs.map_or(0, |m| {
        m.views().iter().filter(|v| !v.state.is_terminal()).count()
    })
}

/// `/jobs`: the read-only and harmless forms run at once, also while a
/// turn is streaming; `cancel` asks first when one is (design §5.6).
pub(in crate::mode::tui) async fn jobs_commands(
    action: KeyAction,
    app: &mut App,
    term: &mut Term,
) -> Result<()> {
    let print = |term: &mut Term, lines: Vec<(String, Color)>| -> Result<()> {
        for (text, colour) in lines {
            insert_line(
                term,
                Line::from(Span::styled(text, Style::default().fg(colour))),
            )?;
        }
        Ok(())
    };
    let peeked = JobManager::shared_peeked();
    match action {
        KeyAction::Jobs(cmd) => {
            let streaming = app.status == Status::Streaming;
            if jobs_gate(&cmd, streaming) == JobsGate::Confirm {
                let JobsCmd::Cancel(target) = cmd else {
                    return Ok(());
                };
                let running = running_count(peeked.as_deref());
                if running == 0 {
                    return print(term, vec![("no running jobs".to_string(), Color::DarkGray)]);
                }
                insert_line(
                    term,
                    Line::from(Span::styled(
                        cancel_prompt(&target, running),
                        Style::default().fg(Color::Yellow),
                    )),
                )?;
                app.status_note = Some("cancel job? [y/N]".into());
                app.jobs_confirm = Some(target);
                return Ok(());
            }
            let workers = worker_job_counts(app);
            let width = status_width(term);
            print(
                term,
                jobs_command_lines(&cmd, peeked.as_deref(), &workers, width),
            )?;
        }
        KeyAction::JobsCancelConfirmed(target) => {
            app.status_note = None;
            let lines = jobs_command_lines(&JobsCmd::Cancel(target), peeked.as_deref(), &[], 80);
            print(term, lines)?;
        }
        KeyAction::JobsCancelDeclined => {
            app.status_note = None;
            print(
                term,
                vec![("job cancel declined".to_string(), Color::DarkGray)],
            )?;
        }
        KeyAction::JobsUsage(msg) => {
            insert_line(
                term,
                Line::from(Span::styled(
                    msg,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )),
            )?;
        }
        _ => {}
    }
    Ok(())
}
