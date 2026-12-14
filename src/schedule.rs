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
    pub fn add(
        &self,
        delay: Duration,
        task: &str,
        reason: Option<String>,
        now: Instant,
    ) -> Result<ScheduledTask, String> {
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
        let t = ScheduledTask {
            id: g.last_id,
            task,
            reason,
            created: now,
            due: now + delay,
        };
        g.tasks.push(t.clone());
        Ok(t)
    }

    /// Q2c: bring back a task an earlier process kept at a keep-quit. No
    /// delay bounds (it may be overdue: `due` <= `now` fires on the next
    /// idle tick), but [`MAX_PENDING`] still applies. Keeps `id` unless
    /// it is already pending, and never hands it out again.
    pub fn restore(
        &self,
        id: u32,
        task: &str,
        due: Instant,
        now: Instant,
    ) -> Result<ScheduledTask, String> {
        let task: String = task.trim().chars().take(MAX_TASK_CHARS).collect();
        if task.is_empty() {
            return Err("empty task".into());
        }
        let mut g = self.lock();
        if g.tasks.len() >= MAX_PENDING {
            return Err(format!("{MAX_PENDING} tasks are already pending"));
        }
        let id = if id == 0 || g.tasks.iter().any(|t| t.id == id) {
            g.last_id + 1
        } else {
            id
        };
        g.last_id = g.last_id.max(id);
        let t = ScheduledTask {
            id,
            task,
            reason: None,
            created: now,
            due,
        };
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
        ScheduleTaskTool {
            schedule: self.clone(),
        }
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
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{m:02}m")
        }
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
    let more = if tasks.len() > 1 {
        format!(" +{}", tasks.len() - 1)
    } else {
        String::new()
    };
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
            .or_else(|| {
                raw.as_f64()
                    .filter(|f| f.fract() == 0.0 && *f >= 0.0)
                    .map(|f| f as u64)
            })
            .ok_or_else(|| ToolError::InvalidArgs(delay_error(&raw.to_string())))?;
        let task = args["task"].as_str().unwrap_or_default();
        let reason = args["reason"]
            .as_str()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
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
        Ok(ToolOutput {
            content: text.to_string(),
            is_error: false,
            metadata: None,
            images: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests;
