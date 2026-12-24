//! Pre-request compaction shared by explicit resumes and live model changes.

use std::hash::{Hash, Hasher};

use tokio::sync::mpsc;

use super::{Agent, AgentError, Provider};
use crate::agent::compact::{self, CHARS_PER_TOKEN_ESTIMATE, KEEP_RECENT_TOKENS};
use crate::agent::compact_metrics::{
    self as metrics, CompactionMetrics, Outcome, PendingContinuation, SummaryMetrics,
};
use crate::agent::context::Context;
use crate::event::{AgentEvent, Usage};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Eligibility {
    Skipped { reason: &'static str },
    Committed { reason: &'static str },
    Failed { reason: &'static str },
}

#[derive(Default)]
pub struct CompactGate {
    pending: Option<&'static str>,
    checked_history: Option<u64>,
    /// History version last considered by an idle pass (ISSUE #5).
    idle_checked: Option<u64>,
    /// Local last-activity time restored from the session (ISSUE #5):
    /// the later of the last user message and the last idle attempt.
    /// Local metadata only; never part of a provider request.
    last_activity: Option<String>,
    previous: Option<PreviousEndpoint>,
    /// History version the outgoing endpoint already tried to summarize
    /// before a switch: it is not asked again for the same version.
    left_version: Option<u64>,
    /// Per-gate override of `[compaction] auto_compact` (tests); `None`
    /// follows the process-wide [`compact::auto_compact_enabled`].
    pub(super) auto_compact: Option<bool>,
    /// Per-gate override of `[compaction] resume_min_tokens` (tests);
    /// `None` follows the process-wide [`compact::resume_min_tokens`].
    pub(crate) resume_min_tokens: Option<u64>,
    pub(super) continuation: Option<PendingContinuation>,
    #[cfg(test)]
    pub(super) metrics_path: Option<std::path::PathBuf>,
}

struct PreviousEndpoint {
    model: String,
    provider: Box<dyn Provider>,
    window: Option<u32>,
    base: Context,
}

impl CompactGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn metrics_path(&self) -> Option<std::path::PathBuf> {
        #[cfg(test)]
        return self.metrics_path.clone();
        #[cfg(not(test))]
        crate::paths::nanopi_home()
            .as_deref()
            .map(metrics::metrics_path)
    }

    /// Restore idle-compaction state replayed from the session JSONL.
    pub(crate) fn restore_idle(&mut self, version: Option<u64>, last_activity: Option<String>) {
        self.idle_checked = version;
        self.last_activity = last_activity;
    }

    /// Local last-activity timestamp restored from the session, if any.
    /// Seeds the TUI idle timer after start-up, `/resume` and `--continue`.
    pub(crate) fn last_activity(&self) -> Option<&str> {
        self.last_activity.as_deref()
    }

    /// `[compaction] auto_compact`: when off, resume / model-switch /
    /// idle compaction never arm; only the threshold `maybe_compact`
    /// and a manual `/compact` remain.
    pub(crate) fn auto_compact(&self) -> bool {
        self.auto_compact
            .unwrap_or_else(compact::auto_compact_enabled)
    }

    /// `[compaction] resume_min_tokens`: below this estimated size a
    /// resume / model-switch pass is skipped (`below-size`).
    pub(crate) fn resume_min_tokens(&self) -> u64 {
        self.resume_min_tokens
            .unwrap_or_else(compact::resume_min_tokens)
    }

    pub(crate) fn arm_resume(&mut self) {
        if !self.auto_compact() {
            return;
        }
        self.pending = Some("resume");
    }

    /// Called only when a new orchestrator endpoint is actually applied.
    pub(crate) fn arm_model_switch(
        &mut self,
        current: (&str, &str),
        next: (&str, &str),
        old_provider: Box<dyn Provider>,
        old_base: &Context,
    ) {
        if current == next || !self.auto_compact() {
            return;
        }
        self.pending.get_or_insert("model-switch");
        if self.left_version == Some(fingerprint(old_base)) {
            return;
        }
        // Several switches before a turn should keep the endpoint that
        // actually saw this conversation, not an intermediate selection.
        self.previous.get_or_insert_with(|| PreviousEndpoint {
            model: current.1.into(),
            provider: old_provider,
            window: crate::models::context_window(current.1),
            base: old_base.clone(),
        });
    }

    pub(super) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Request-free eligibility, shared by every trigger of this gate:
    /// `Ok(safety)` when a pass should run, else the skip reason. `window`
    /// belongs to the model that will receive the next ordinary request.
    fn eligibility(
        &self,
        ctx: &Context,
        prompt: &str,
        window: Option<u32>,
    ) -> Result<bool, &'static str> {
        if self.checked_history == Some(fingerprint(ctx)) {
            return Err("already-checked");
        }
        let chars = ctx.estimate_chars().saturating_add(prompt.len());
        let safety = compact::should_auto_compact(chars, window);
        let tokens = chars / CHARS_PER_TOKEN_ESTIMATE;
        let below_size = !safety && (tokens as u64) < self.resume_min_tokens();
        match compact::find_compact_boundary(&ctx.messages, KEEP_RECENT_TOKENS) {
            None if !safety => Err("short"),
            None => Err("no-boundary"),
            // Too small to be worth a summary request on its own; the
            // in-turn safety threshold still covers growth later.
            Some(_) if below_size => Err("below-size"),
            // A cut that only replaces the prior checkpoint does not
            // summarize any new history. This survives process restarts.
            Some(1) if !safety && has_prior_summary(ctx) => Err("no-growth"),
            // Already compacted and too few new user turns since: a
            // resume / model switch alone does not justify another
            // pass. Counted from the replayed context, so it survives
            // restarts. The safety threshold is never gated.
            Some(_) if !safety && recent_compact(ctx) => Err("recent-compact"),
            _ => Ok(safety),
        }
    }

    pub(super) async fn check(
        &mut self,
        agent: &mut Agent,
        prompt: &str,
        tx: Option<&mpsc::Sender<AgentEvent>>,
    ) -> Result<Eligibility, AgentError> {
        let window = crate::models::context_window(&agent.model);
        self.check_for_window(agent, prompt, window, tx).await
    }

    /// [`CompactGate::check`] against the `window` of the model that gets
    /// the next ordinary request. Before a switch that is not yet the
    /// agent's own model, which still writes the summary.
    async fn check_for_window(
        &mut self,
        agent: &mut Agent,
        prompt: &str,
        window: Option<u32>,
        tx: Option<&mpsc::Sender<AgentEvent>>,
    ) -> Result<Eligibility, AgentError> {
        let started = Instant::now();
        let trigger = self.pending.expect("only check an armed gate");
        let mut metric = CompactionMetrics::new(trigger, &agent.model);
        let request_chars = |ctx: &Context| ctx.estimate_chars().saturating_add(prompt.len());
        let eligible = self.eligibility(&agent.context, prompt, window);
        self.checked_history = Some(fingerprint(&agent.context));
        let outcome = match eligible {
            Err(reason) => Eligibility::Skipped { reason },
            Ok(safety) => {
                let reason = if safety { "safety" } else { trigger };
                let provider = WindowedSummary {
                    previous: self.previous.take(),
                    target_window: crate::models::context_window(&agent.model),
                };
                if agent
                    .compact_for_gate(tx, reason, &provider, &mut metric)
                    .await
                {
                    self.checked_history = Some(fingerprint(&agent.context));
                    Eligibility::Committed { reason }
                } else {
                    Eligibility::Failed {
                        reason: "attempt-failed",
                    }
                }
            }
        };
        self.previous = None;
        let chars = request_chars(&agent.context);
        let over_window = exceeds(chars, window);
        let (status, reason) = match outcome {
            Eligibility::Skipped { reason } => (Outcome::Skipped, reason),
            Eligibility::Committed { reason } => (Outcome::Committed, reason),
            Eligibility::Failed { reason } => (Outcome::Failed, reason),
        };
        metric.outcome = status;
        metric.reason = reason.into();
        metric.over_window = over_window;
        metric.compact_elapsed_ms = metrics::elapsed_ms(started);
        if !over_window || status == Outcome::Committed {
            // A repeated check with no new history does not supersede a
            // pass that is still waiting for its first ordinary request.
            if status == Outcome::Committed
                || self
                    .continuation
                    .as_ref()
                    .is_none_or(|prior| !prior.committed && reason != "already-checked")
            {
                self.continuation = Some(PendingContinuation {
                    id: metric.id.clone(),
                    committed: status == Outcome::Committed,
                });
            }
        }
        metrics::record_pass(self.metrics_path().as_deref(), metric);
        if over_window {
            // Leave the gate armed so retrying the same turn cannot send
            // the oversized request or repeat the summary for this version.
            return Err(AgentError::OverWindow {
                model: agent.model.clone(),
                chars,
                window,
            });
        }
        self.pending = None;
        Ok(outcome)
    }
}

/// How a pass that ran before leaving a session or endpoint ended. Only
/// `Committed` changed anything; every other end keeps the full history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeaveOutcome {
    NotDue,
    Committed,
    Failed,
    Skipped,
    TimedOut,
}

/// Metrics trigger of a pass that runs before a normal interactive exit.
pub(crate) const QUIT_TRIGGER: &str = "quit";
/// Metrics trigger of a pass around a model change.
pub(crate) const SWITCH_TRIGGER: &str = "model-switch";

/// Metrics trigger of an idle-triggered pass (ISSUE #5).
pub(crate) const IDLE_TRIGGER: &str = "idle";

impl Agent {
    /// Whether a resume / model-switch check is armed for the next turn.
    pub(crate) fn compact_gate_pending(&self) -> bool {
        self.compact_gate.is_pending()
    }

    /// Run the armed resume / model-switch gate now, with no prompt: the
    /// same [`CompactGate::check`] (eligibility, `below-size`, metrics) the
    /// next turn would run, so the TUI can do it right after a session is
    /// loaded instead of on the first message. No-op (`None`) when the
    /// gate is not armed. Returns true if a checkpoint committed. Errors
    /// (an oversized context) leave the gate armed for the turn path.
    pub(crate) async fn check_compact_gate_now(&mut self) -> Option<bool> {
        if !self.compact_gate.is_pending() {
            return None;
        }
        let mut gate = std::mem::take(&mut self.compact_gate);
        let result = gate.check(self, "", None).await;
        self.compact_gate = gate;
        Some(matches!(result, Ok(Eligibility::Committed { .. })))
    }

    /// Whether [`Agent::compact_before_leaving`] would send a request now.
    /// `next_model` gets the next ordinary request (this agent's own model
    /// at exit). Request-free, changes nothing.
    pub(crate) fn leaving_compact_due(&self, next_model: &str) -> bool {
        let window = crate::models::context_window(next_model);
        self.compact_gate.auto_compact()
            // This history was already offered to an endpoint being left.
            && self.compact_gate.left_version != Some(fingerprint(&self.context))
            && self
                .compact_gate
                .eligibility(&self.context, "", window)
                .is_ok()
    }

    /// Run the gate while this endpoint's prompt cache is still warm: at
    /// exit, or before switching to `next_model`. The current endpoint
    /// writes the summary. Ends early on `skip` or after `limit` by dropping
    /// the pass, so nothing is left running. The checkpoint commit has no
    /// await point and is therefore never interrupted.
    pub(crate) async fn compact_before_leaving(
        &mut self,
        trigger: &'static str,
        next_model: &str,
        limit: std::time::Duration,
        skip: tokio_util::sync::CancellationToken,
    ) -> LeaveOutcome {
        if !self.leaving_compact_due(next_model) {
            return LeaveOutcome::NotDue;
        }
        let started = Instant::now();
        let window = crate::models::context_window(next_model);
        let before = fingerprint(&self.context);
        // Held here, not in the pass, so dropping the pass keeps the gate.
        let mut gate = std::mem::take(&mut self.compact_gate);
        let armed = gate.pending.replace(trigger);
        let cut_short = tokio::select! {
            biased;
            _ = skip.cancelled() => Some(LeaveOutcome::Skipped),
            _ = tokio::time::sleep(limit) => Some(LeaveOutcome::TimedOut),
            _ = gate.check_for_window(self, "", window, None) => None,
        };
        let version = fingerprint(&self.context);
        // Cut short after the commit (only its hooks were still running):
        // the pass did happen.
        let committed = version != before;
        let outcome = match cut_short {
            _ if committed => LeaveOutcome::Committed,
            Some(end) => end,
            None => LeaveOutcome::Failed,
        };
        if let Some(end) = cut_short {
            let mut metric = CompactionMetrics::new(trigger, &self.model);
            (metric.outcome, metric.reason) = match (committed, end) {
                (true, _) => (Outcome::Committed, trigger.into()),
                (_, LeaveOutcome::TimedOut) => (Outcome::Failed, "timeout".into()),
                _ => (Outcome::Skipped, "user-skip".into()),
            };
            metric.compact_elapsed_ms = metrics::elapsed_ms(started);
            metrics::record_pass(gate.metrics_path().as_deref(), metric);
        }
        gate.left_version = Some(version);
        // One attempt per version. The exception is a history the next
        // model cannot take as it is: that model may still try itself.
        let safety = compact::should_auto_compact(self.context.estimate_chars(), window);
        gate.checked_history = (committed || !safety).then_some(version);
        gate.pending = if committed { None } else { armed };
        self.compact_gate = gate;
        outcome
    }

    /// Request-free eligibility of an idle compaction (ISSUE #5): the same
    /// size threshold as the in-turn trigger, an available budget, no gate
    /// already armed for the next turn, a legal boundary that summarizes new
    /// history, and a history version not yet considered by an idle pass.
    /// Records the skip reason in the compaction metrics.
    pub(crate) fn idle_compact_precheck(&mut self, budget_ok: bool) -> Result<(), &'static str> {
        let version = fingerprint(&self.context);
        let window = crate::models::context_window(&self.model);
        let reason = if !self.compact_gate.auto_compact() {
            Some("auto-compact-off")
        } else if self.compact_gate.idle_checked == Some(version) {
            Some("already-checked")
        } else if self.compact_gate.is_pending() {
            // The resume/model-switch gate handles this before the next turn.
            Some("gate-pending")
        } else if !compact::should_auto_compact(self.context.estimate_chars(), window) {
            Some("below-threshold")
        } else if !budget_ok {
            Some("no-budget")
        } else {
            match compact::find_compact_boundary(&self.context.messages, KEEP_RECENT_TOKENS) {
                None => Some("no-boundary"),
                Some(1) if has_prior_summary(&self.context) => Some("no-growth"),
                _ => None,
            }
        };
        let Some(reason) = reason else {
            // An attempt follows: persist the version so a reload never
            // re-requests it, whatever the attempt's outcome. Skips are
            // request-free anyway and stay in memory only.
            self.mark_idle_checked(version);
            return Ok(());
        };
        self.compact_gate.idle_checked = Some(version);
        let mut metric = CompactionMetrics::new(IDLE_TRIGGER, &self.model);
        metric.reason = reason.into();
        metrics::record_pass(self.compact_gate.metrics_path().as_deref(), metric);
        Err(reason)
    }

    /// Run an idle pass through [`Agent::compact_now`] (candidate, atomic
    /// checkpoint, live context unchanged on failure). The user wins: once
    /// `yield_to` is cancelled the pass is dropped before it can commit, and
    /// the history is left as it was. Returns true if a checkpoint committed.
    pub(crate) async fn idle_compact_now(
        &mut self,
        yield_to: tokio_util::sync::CancellationToken,
    ) -> bool {
        let started = Instant::now();
        let before = fingerprint(&self.context);
        let committed = tokio::select! {
            biased;
            _ = yield_to.cancelled() => None,
            ran = self.compact_now(None, IDLE_TRIGGER) => Some(ran),
        };
        let after = fingerprint(&self.context);
        self.mark_idle_checked(after);
        match committed {
            Some(ran) => ran,
            // Cancelled after the checkpoint was already committed (only its
            // hooks were still running): the pass did happen.
            None if after != before => true,
            None => {
                crate::agent::compact_progress::abandon();
                let mut metric = CompactionMetrics::new(IDLE_TRIGGER, &self.model);
                metric.reason = "user-input".into();
                metric.compact_elapsed_ms = metrics::elapsed_ms(started);
                metrics::record_pass(self.compact_gate.metrics_path().as_deref(), metric);
                false
            }
        }
    }
}

impl Agent {
    /// Record that an idle pass considered `version`, in memory and — once
    /// per new version — as local session metadata so a reload does not
    /// re-request it. Best effort: a failed write never fails the session.
    fn mark_idle_checked(&mut self, version: u64) {
        if self.compact_gate.idle_checked == Some(version) {
            return;
        }
        self.compact_gate.idle_checked = Some(version);
        if crate::session::append_idle_compact_attempt(&self.session_path, version).is_ok() {
            self.compact_gate.last_activity = Some(crate::util::time::now_iso8601());
        }
    }
}

fn fingerprint(ctx: &Context) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // Endpoint/tool changes do not create a new version of the conversation.
    serde_json::to_vec(&ctx.messages)
        .expect("serializable context messages")
        .hash(&mut h);
    h.finish()
}

fn has_prior_summary(ctx: &Context) -> bool {
    use crate::agent::context::{ContentBlock, ContextMessage};
    matches!(ctx.messages.first(), Some(ContextMessage::User { content })
        if matches!(content.first(), Some(ContentBlock::Text { text })
            if text.starts_with(compact::PRIOR_SUMMARY_PREFIX)))
}

/// Minimum new user turns after the last compaction before a
/// resume / model-switch pass may compact again (safety excepted).
pub(crate) const MIN_NEW_USER_TURNS: usize = 4;

/// Human user turns after the leading compaction summary. Synthetic user
/// messages (summaries, and system notices delivered as user messages:
/// agent/job/chain reports, scheduled tasks, watchdog, goal nudges) are
/// not turns; tool results are their own message kind and never counted.
pub(crate) fn user_turns_since_summary(ctx: &Context) -> usize {
    use crate::agent::context::{ContentBlock, ContextMessage};
    ctx.messages
        .iter()
        .skip(1)
        .filter(|m| match m {
            ContextMessage::User { content } => !matches!(content.first(),
                Some(ContentBlock::Text { text }) if is_synthetic_user_text(text)),
            _ => false,
        })
        .count()
}

const BRANCH_SUMMARY_PREFIX: &str = "[Branch summary from the abandoned line of";

/// Prefixes of user-role messages nanopi injects on its own. Kept in one
/// place; each names its producer.
const SYSTEM_NOTICE_PREFIXES: &[&str] = &[
    // agent_registry::report_entry, continue_ `[agent X stopped]`,
    // worktree `[agent X worktree]`, process/run `[agent stopped: …]`.
    "[agent ",
    // tool::job completion notice.
    "[job ",
    // The removed `schedule_task` tool; old sessions still hold these.
    "[Scheduled task #",
    // dispatch: `[chain cN finished: …]`, `[chain finished] …`.
    "[chain ",
    // dispatch: `[batch bN integration] …`.
    "[batch ",
    // watchdog runner registry notice.
    "[watchdog] ",
    // goal::continuation prompt.
    "[goal not yet met] ",
];

/// True for a user message that is not human input: a compaction or
/// branch summary, or a system notice (see [`SYSTEM_NOTICE_PREFIXES`]).
pub(crate) fn is_synthetic_user_text(text: &str) -> bool {
    text.starts_with(compact::PRIOR_SUMMARY_PREFIX)
        || text.starts_with(BRANCH_SUMMARY_PREFIX)
        || SYSTEM_NOTICE_PREFIXES.iter().any(|p| text.starts_with(p))
}

fn recent_compact(ctx: &Context) -> bool {
    has_prior_summary(ctx) && user_turns_since_summary(ctx) < MIN_NEW_USER_TURNS
}

fn exceeds(chars: usize, window: Option<u32>) -> bool {
    window.is_some_and(|w| chars.div_ceil(CHARS_PER_TOKEN_ESTIMATE) > w as usize)
}

pub(super) struct WindowedSummary {
    previous: Option<PreviousEndpoint>,
    target_window: Option<u32>,
}

pub(super) struct SummaryProvider<'a> {
    pub policy: Option<&'a WindowedSummary>,
    pub target: &'a dyn Provider,
    pub target_model: &'a str,
    pub observation: Mutex<Option<SummaryMetrics>>,
}

#[async_trait::async_trait]
impl Provider for SummaryProvider<'_> {
    fn id(&self) -> &'static str {
        self.target.id()
    }

    async fn stream_prefix_append(
        &self,
        base: &Context,
        instruction: &str,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Option<Usage>, String> {
        let (provider, model, base, window) = match self.policy.and_then(|p| p.previous.as_ref()) {
            Some(old) if fingerprint(&old.base) == fingerprint(base) => (
                old.provider.as_ref(),
                old.model.as_str(),
                &old.base,
                old.window,
            ),
            Some(_) => return Ok(None), // no intact old prefix
            None => (
                self.target,
                self.target_model,
                base,
                self.policy.and_then(|p| p.target_window),
            ),
        };
        if window.is_some()
            && exceeds(
                base.estimate_chars().saturating_add(instruction.len()),
                window,
            )
        {
            return Ok(None); // nothing was sent; the independent prompt may fit
        }
        let mut observation = None;
        let result =
            metrics::summarize_append(&mut observation, provider, model, base, instruction, tx)
                .await;
        *self.observation.lock().unwrap_or_else(|e| e.into_inner()) = observation;
        result
    }

    async fn stream_turn(
        &self,
        ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        if self
            .policy
            .is_some_and(|p| exceeds(ctx.estimate_chars(), p.target_window))
        {
            return Err("independent summary exceeds target window".into());
        }
        let mut observation = None;
        let result = metrics::summarize_independent(
            &mut observation,
            self.target,
            self.target_model,
            ctx,
            tx,
        )
        .await;
        *self.observation.lock().unwrap_or_else(|e| e.into_inner()) = observation;
        result
    }
}

#[cfg(test)]
#[path = "compact_gate/tests.rs"]
mod tests;
