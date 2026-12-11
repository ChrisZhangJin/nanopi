//! `schedule_task`: do something once, later, without holding the turn.
//!
//! The model used to "retry in a few minutes" with
//! `job_start("sleep 240")` + `job_wait`, which keeps its turn (and the
//! TUI's front end) busy the whole time. `schedule_task` instead records
//! the task and returns at once with its id and due time; the model then
//! ends its turn. When the task comes due the TUI's idle automation tick
//! sends it as a user message (`[Scheduled task #2, set 4m ago] …`), once,
//! as an unattended turn (no `ask_user`, like a `/loop` iteration).
//!
//! **Where it exists.** Only the interactive TUI main agent gets the tool:
//! its default registry and its orchestrator registry (on top of the
//! closed [`ToolRegistry::orchestrator`](crate::tool::ToolRegistry::orchestrator)
//! list, through the typed `add_schedule_task`). Workers, children and
//! `-p` never have it: they have no idle loop to fire a task from.
//!
//! **Limits.** A delay of 60 s – 24 h (anything else is refused with the
//! reason) and at most [`MAX_PENDING`] pending tasks per session. Tasks
//! live in memory only: they end with the session (`/new`, `/resume`,
//! fork, quit). `/schedule` lists them, `/schedule cancel <id|all>`
//! drops them.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::agent::context::ToolSpec;
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

pub const TOOL_NAME: &str = "schedule_task";
pub const MIN_DELAY_SECS: u64 = 60;
pub const MAX_DELAY_SECS: u64 = 24 * 3600;
/// Pending tasks one session may hold.
pub const MAX_PENDING: usize = 5;
/// Longest task text kept.
pub const MAX_TASK_CHARS: usize = 4000;

pub const USAGE: &str = "usage: /schedule (list pending tasks) · /schedule cancel <id|all>";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledTask {
    pub id: u32,
    pub task: String,
    pub reason: Option<String>,
    pub created: Instant,
    pub due: Instant,
}

#[derive(Debug, Default)]
struct Inner {
    /// Last id handed out; ids are never reused within a session.
    last_id: u32,
    tasks: Vec<ScheduledTask>,
}

/// One session's pending scheduled tasks. Cheap to clone: the TUI keeps
/// one handle and the registered tool another.
#[derive(Debug, Clone, Default)]
pub struct Schedule(Arc<Mutex<Inner>>);

impl Schedule {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record a task due `delay` after `now`. Refuses an out-of-range
    /// delay, an empty task, or a sixth pending task.
    pub fn add(&self, delay: Duration, task: &str, reason: Option<String>, now: Instant) -> Result<ScheduledTask, String> {
        let secs = delay.as_secs();
        if !(MIN_DELAY_SECS..=MAX_DELAY_SECS).contains(&secs) {
            return Err(delay_error(&secs.to_string()));
        }
        let task = task.trim();
        if task.is_empty() {
            return Err("`task` is empty: say what to do when the task comes due".into());
        }
        let task: String = task.chars().take(MAX_TASK_CHARS).collect();
        let mut g = self.lock();
        if g.tasks.len() >= MAX_PENDING {
            return Err(format!(
                "{MAX_PENDING} tasks are already pending in this session (the limit); wait for one to \
                 run, or ask the user to cancel one with /schedule cancel <id>"
            ));
        }
        g.last_id += 1;
        let t = ScheduledTask { id: g.last_id, task, reason, created: now, due: now + delay };
        g.tasks.push(t.clone());
        Ok(t)
    }

    /// Pending tasks, soonest first (ties by id).
    pub fn pending(&self) -> Vec<ScheduledTask> {
        let mut v = self.lock().tasks.clone();
        v.sort_by_key(|t| (t.due, t.id));
        v
    }

    pub fn len(&self) -> usize {
        self.lock().tasks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Remove and return the task that came due first, if any is due.
    /// One per call: several due tasks fire on successive idle ticks.
    pub fn take_due(&self, now: Instant) -> Option<ScheduledTask> {
        let mut g = self.lock();
        let i = g
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.due <= now)
            .min_by_key(|(_, t)| (t.due, t.id))
            .map(|(i, _)| i)?;
        Some(g.tasks.remove(i))
    }

    pub fn cancel(&self, id: u32) -> Option<ScheduledTask> {
        let mut g = self.lock();
        let i = g.tasks.iter().position(|t| t.id == id)?;
        Some(g.tasks.remove(i))
    }

    /// Drop every pending task; returns how many there were.
    pub fn cancel_all(&self) -> usize {
        std::mem::take(&mut self.lock().tasks).len()
    }

    /// The tool, bound to this schedule.
    pub fn tool(&self) -> ScheduleTaskTool {
        ScheduleTaskTool { schedule: self.clone() }
    }
}

fn delay_error(got: &str) -> String {
    format!(
        "delay_seconds must be a whole number from {MIN_DELAY_SECS} (1 minute) to {MAX_DELAY_SECS} \
         (24 hours); got {got}. For something sooner than a minute just do it now; for something \
         further out than a day, tell the user instead."
    )
}

/// `4m`, `1h05m`, `2d`: a coarse "how long ago / until" label.
pub fn coarse(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86_400 {
        let (h, m) = (s / 3600, (s % 3600) / 60);
        if m == 0 { format!("{h}h") } else { format!("{h}h{m:02}m") }
    } else {
        format!("{}d", s / 86_400)
    }
}

/// The user message a due task becomes.
pub fn fire_prompt(t: &ScheduledTask, now: Instant) -> String {
    let ago = coarse(now.saturating_duration_since(t.created));
    let mut s = format!("[Scheduled task #{}, set {ago} ago] {}", t.id, t.task);
    if let Some(r) = &t.reason {
        s.push_str(&format!("\n(Scheduled because: {r})"));
    }
    s
}

/// Footer segment: the soonest task's countdown, `+N` for the others.
pub fn footer_segment(tasks: &[ScheduledTask], now: Instant) -> Option<String> {
    let first = tasks.iter().min_by_key(|t| (t.due, t.id))?;
    let left = crate::util::duration::format_duration(first.due.saturating_duration_since(now));
    let more = if tasks.len() > 1 { format!(" +{}", tasks.len() - 1) } else { String::new() };
    Some(format!("⏲ #{} in {left}{more}", first.id))
}

/// `/schedule` output.
pub fn status_lines(tasks: &[ScheduledTask], now: Instant) -> Vec<String> {
    if tasks.is_empty() {
        return vec!["No scheduled tasks.".into(), USAGE.into()];
    }
    let mut out = vec![format!("⏲ {} scheduled task(s):", tasks.len())];
    for t in tasks {
        let left = crate::util::duration::format_duration(t.due.saturating_duration_since(now));
        let task = t.task.split_whitespace().collect::<Vec<_>>().join(" ");
        out.push(format!("  #{} in {left} · {task}", t.id));
    }
    out.push("  /schedule cancel <id|all> drops them".into());
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelTarget {
    Id(u32),
    All,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleCmd {
    List,
    Cancel(CancelTarget),
}

pub fn parse_args(arg: &str) -> Result<ScheduleCmd, String> {
    let words: Vec<&str> = arg.split_whitespace().collect();
    match words.as_slice() {
        [] | ["list"] | ["status"] => Ok(ScheduleCmd::List),
        ["cancel" | "rm" | "remove", target] => {
            if target.eq_ignore_ascii_case("all") {
                return Ok(ScheduleCmd::Cancel(CancelTarget::All));
            }
            target
                .trim_start_matches('#')
                .parse::<u32>()
                .map(|n| ScheduleCmd::Cancel(CancelTarget::Id(n)))
                .map_err(|_| format!("not a task id: `{target}`"))
        }
        ["cancel" | "rm" | "remove"] => Err("say which task: /schedule cancel <id|all>".into()),
        _ => Err(format!("unknown /schedule argument: `{}`", arg.trim())),
    }
}

/// The `schedule_task` tool.
pub struct ScheduleTaskTool {
    schedule: Schedule,
}

#[async_trait]
impl Tool for ScheduleTaskTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: TOOL_NAME.into(),
            description: format!(
                "Run a task once, later, without waiting in this turn: returns at once with the task id \
                 and due time; then end your turn. When it comes due (and the session is idle) the task \
                 arrives as a new message `[Scheduled task #N, set … ago] <task>`. Use it to check back \
                 on something (a deploy, CI, a rate limit) instead of `sleep` + job_wait. delay_seconds \
                 {MIN_DELAY_SECS}–{MAX_DELAY_SECS} (1 min – 24 h); at most {MAX_PENDING} pending per \
                 session; held in memory only, gone when the session ends."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "delay_seconds": {"type": "integer", "minimum": MIN_DELAY_SECS, "maximum": MAX_DELAY_SECS,
                        "description": "Seconds from now until the task runs (60–86400)."},
                    "task": {"type": "string",
                        "description": "What to do then, written as the instruction you will receive (self-contained)."},
                    "reason": {"type": "string", "description": "Optional: one short sentence on why later."}
                },
                "required": ["delay_seconds", "task"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let raw = &args["delay_seconds"];
        let secs = raw
            .as_u64()
            .or_else(|| raw.as_f64().filter(|f| f.fract() == 0.0 && *f >= 0.0).map(|f| f as u64))
            .ok_or_else(|| ToolError::InvalidArgs(delay_error(&raw.to_string())))?;
        let task = args["task"].as_str().unwrap_or_default();
        let reason = args["reason"].as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let now = Instant::now();
        let t = self
            .schedule
            .add(Duration::from_secs(secs), task, reason, now)
            .map_err(ToolError::InvalidArgs)?;
        let at = chrono::Local::now() + chrono::Duration::seconds(secs as i64);
        let text = json!({
            "id": t.id,
            "due_in": coarse(Duration::from_secs(secs)),
            "due_at": at.format("%Y-%m-%d %H:%M:%S").to_string(),
            "pending": self.schedule.len(),
            "note": "Scheduled. End your turn now; the task arrives as a new message when it is due and the session is idle."
        });
        Ok(ToolOutput { content: text.to_string(), is_error: false, metadata: None, images: Vec::new() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn ctx() -> ToolContext {
        ToolContext { cwd: PathBuf::from(".") }
    }

    #[tokio::test]
    async fn tool_returns_at_once_with_id_and_due_time() {
        let s = Schedule::new();
        let started = Instant::now();
        let out = s
            .tool()
            .execute(json!({"delay_seconds": 240, "task": "check the deploy", "reason": "rollout"}), &ctx())
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "no waiting in the turn");
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v["id"], 1);
        assert_eq!(v["due_in"], "4m");
        assert!(v["due_at"].as_str().unwrap().len() == 19, "{v}");
        assert!(v["note"].as_str().unwrap().contains("End your turn"));
        let p = s.pending();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].task, "check the deploy");
        assert_eq!(p[0].reason.as_deref(), Some("rollout"));
        assert_eq!(p[0].due.duration_since(p[0].created), Duration::from_secs(240));
    }

    #[tokio::test]
    async fn delay_limits_and_pending_cap() {
        let s = Schedule::new();
        let tool = s.tool();
        for bad in [json!(59), json!(86_401), json!(0), json!(-5), json!(90.5), json!("120")] {
            let err = tool.execute(json!({"delay_seconds": bad, "task": "x"}), &ctx()).await.unwrap_err();
            assert!(err.to_string().contains("60") && err.to_string().contains("86400"), "{err}");
        }
        assert!(tool.execute(json!({"task": "x"}), &ctx()).await.is_err(), "delay is required");
        assert!(tool.execute(json!({"delay_seconds": 60, "task": "  "}), &ctx()).await.is_err());
        assert!(s.is_empty(), "nothing refused was recorded");
        for d in [60, 86_400, 120, 300, 600] {
            tool.execute(json!({"delay_seconds": d, "task": "t"}), &ctx()).await.unwrap();
        }
        let err = tool.execute(json!({"delay_seconds": 60, "task": "sixth"}), &ctx()).await.unwrap_err();
        assert!(err.to_string().contains("5 tasks are already pending"), "{err}");
        assert_eq!(s.len(), MAX_PENDING);
        // A freed slot can be reused; ids are not.
        assert!(s.cancel(3).is_some());
        let t = s.add(Duration::from_secs(60), "again", None, Instant::now()).unwrap();
        assert_eq!(t.id, 6);
    }

    #[test]
    fn due_tasks_come_out_once_soonest_first() {
        let s = Schedule::new();
        let t0 = Instant::now();
        s.add(Duration::from_secs(300), "late", None, t0).unwrap();
        s.add(Duration::from_secs(120), "early", None, t0).unwrap();
        assert_eq!(s.take_due(t0 + Duration::from_secs(119)), None);
        let later = t0 + Duration::from_secs(400);
        let a = s.take_due(later).unwrap();
        assert_eq!((a.id, a.task.as_str()), (2, "early"));
        let b = s.take_due(later).unwrap();
        assert_eq!(b.id, 1);
        assert_eq!(s.take_due(later), None, "each fires once");
        assert_eq!(fire_prompt(&a, t0 + Duration::from_secs(240)), "[Scheduled task #2, set 4m ago] early");
        let r = ScheduledTask { reason: Some("CI".into()), ..a };
        assert!(fire_prompt(&r, t0).ends_with("\n(Scheduled because: CI)"));
    }

    #[test]
    fn countdown_list_and_cancel() {
        let s = Schedule::new();
        let t0 = Instant::now();
        assert_eq!(footer_segment(&s.pending(), t0), None);
        assert_eq!(status_lines(&s.pending(), t0)[0], "No scheduled tasks.");
        s.add(Duration::from_secs(600), "a", None, t0).unwrap();
        s.add(Duration::from_secs(220), "b\nsecond line", None, t0).unwrap();
        assert_eq!(footer_segment(&s.pending(), t0).as_deref(), Some("⏲ #2 in 3m40s +1"));
        let lines = status_lines(&s.pending(), t0);
        assert_eq!(lines[1], "  #2 in 3m40s · b second line");
        assert_eq!(lines[2], "  #1 in 10m00s · a");
        assert!(s.cancel(2).is_some());
        assert!(s.cancel(2).is_none());
        assert_eq!(footer_segment(&s.pending(), t0).as_deref(), Some("⏲ #1 in 10m00s"));
        assert_eq!(s.cancel_all(), 1);
        assert!(s.is_empty());
    }

    #[test]
    fn args() {
        assert_eq!(parse_args(""), Ok(ScheduleCmd::List));
        assert_eq!(parse_args("list"), Ok(ScheduleCmd::List));
        assert_eq!(parse_args("cancel 2"), Ok(ScheduleCmd::Cancel(CancelTarget::Id(2))));
        assert_eq!(parse_args("cancel #3"), Ok(ScheduleCmd::Cancel(CancelTarget::Id(3))));
        assert_eq!(parse_args("cancel ALL"), Ok(ScheduleCmd::Cancel(CancelTarget::All)));
        assert!(parse_args("cancel").is_err());
        assert!(parse_args("cancel x").is_err());
        assert!(parse_args("frobnicate").is_err());
    }

    #[test]
    fn coarse_labels() {
        assert_eq!(coarse(Duration::from_secs(45)), "45s");
        assert_eq!(coarse(Duration::from_secs(250)), "4m");
        assert_eq!(coarse(Duration::from_secs(3600)), "1h");
        assert_eq!(coarse(Duration::from_secs(3900)), "1h05m");
        assert_eq!(coarse(Duration::from_secs(86_400)), "1d");
    }
}
