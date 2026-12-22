//! `/goal <condition>`: keep working, turn after turn, until a separate
//! model judges the condition met.
//!
//! Modelled on Claude Code's `/goal` (a session-scoped, prompt-based
//! Stop hook): after every turn the condition and the conversation so
//! far go to an evaluator call with no tools, which returns one of
//! three verdicts with a short reason:
//!
//! - **met**: the goal is cleared and recorded as achieved;
//! - **not met**: another turn starts, with the reason as guidance;
//! - **impossible**: the goal is cleared and recorded as failed.
//!
//! The evaluator only sees what the conversation shows; it runs no
//! commands and reads no files. So a good condition names a check the
//! working model's own output can demonstrate ("`cargo test` passes").
//!
//! This module is the I/O-light half — parsing, prompts, verdicts,
//! error classification, the evaluator call. The TUI owns the state
//! machine's timing (when to evaluate, retry, pause).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::agent::context::{AssistantBlock, ContentBlock, Context, ContextMessage};
use crate::agent::loop_::Provider;
use crate::event::{AgentEvent, Usage};
use crate::tool::ask_user;

/// Longest condition accepted, as in Claude Code.
pub const MAX_CONDITION_CHARS: usize = 4000;

/// Consecutive evaluated turns without a single tool call before the
/// goal pauses: the model is answering the evaluator instead of working.
pub const NO_PROGRESS_LIMIT: u32 = 3;

/// Automatic retries after a transient turn error before pausing.
pub const MAX_RETRIES: u32 = 3;

/// Transcript budget for one evaluation, in characters. The tail is
/// kept: the latest turns are what decide whether the goal now holds.
const TRANSCRIPT_BUDGET: usize = 60_000;
/// Cap on any one tool result inside that transcript.
const TOOL_RESULT_CAP: usize = 2_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalCmd {
    /// Bare `/goal`.
    Status,
    /// `/goal clear` and its aliases.
    Clear,
    Set(String),
}

pub const USAGE: &str = "usage: /goal <condition> · /goal (status) · /goal clear";

pub fn parse_args(arg: &str) -> Result<GoalCmd, String> {
    let a = arg.trim();
    if a.is_empty() {
        return Ok(GoalCmd::Status);
    }
    if matches!(
        a.to_ascii_lowercase().as_str(),
        "clear" | "stop" | "off" | "reset" | "none" | "cancel"
    ) {
        return Ok(GoalCmd::Clear);
    }
    let n = a.chars().count();
    if n > MAX_CONDITION_CHARS {
        return Err(format!(
            "goal condition is {n} characters; the limit is {MAX_CONDITION_CHARS}"
        ));
    }
    Ok(GoalCmd::Set(a.to_string()))
}

/// The active goal of a session.
#[derive(Debug, Clone)]
pub struct Goal {
    pub condition: String,
    pub started: Instant,
    /// Turns the evaluator has judged so far.
    pub turns_evaluated: u32,
    /// Session tokens (input + output) when the goal was set, so the
    /// status can show what the goal has cost.
    pub tokens_at_start: u64,
    /// Tokens the evaluator itself used.
    pub eval_tokens: u64,
    pub last_reason: Option<String>,
    /// Why the goal stopped driving turns, if it did. Cleared by the
    /// user's next prompt.
    pub paused: Option<String>,
    /// Evaluated turns in a row that made no tool call.
    pub no_progress: u32,
    /// Automatic retries spent since the last good turn.
    pub retries: u32,
    /// When a retry after a transient error is due.
    pub retry_at: Option<Instant>,
    /// Bumped on every change of goal, so a verdict that comes back for
    /// a goal since replaced or cleared is dropped.
    pub generation: u64,
    /// What the user and the assistant agreed the goal is, when there
    /// was a preflight interview (or a headless run derived one). Every
    /// prompt and every verdict is measured against this.
    pub agreement: Option<Agreement>,
}

impl Goal {
    pub fn new(condition: String, tokens_now: u64, generation: u64) -> Self {
        Self {
            condition,
            started: Instant::now(),
            turns_evaluated: 0,
            tokens_at_start: tokens_now,
            eval_tokens: 0,
            last_reason: None,
            paused: None,
            no_progress: 0,
            retries: 0,
            retry_at: None,
            generation,
            agreement: None,
        }
    }

    /// The next goal turn's prompt: the kickoff before anything was
    /// judged, a continuation with the last reason afterwards. Both
    /// carry the confirmed agreement, so the model works to the same
    /// criteria the evaluator judges.
    pub fn turn_prompt(&self) -> String {
        match &self.last_reason {
            Some(r) => continue_prompt_with(&self.condition, r, self.agreement.as_ref()),
            None => kickoff_prompt_with(&self.condition, self.agreement.as_ref()),
        }
    }

    /// The user spoke: a paused goal drives turns again, with fresh
    /// counters.
    pub fn resume_on_user_prompt(&mut self) {
        self.paused = None;
        self.no_progress = 0;
        self.retries = 0;
        self.retry_at = None;
    }

    pub fn spent(&self, tokens_now: u64) -> u64 {
        tokens_now.saturating_sub(self.tokens_at_start) + self.eval_tokens
    }
}

/// A goal that resolved earlier in the session, for `/goal` status.
#[derive(Debug, Clone)]
pub struct Finished {
    pub condition: String,
    pub achieved: bool,
    pub reason: String,
    pub elapsed: Duration,
    pub turns: u32,
    pub tokens: u64,
}

// ── the alignment agreement ──────────────────────────────────────────
//
// `/goal <condition>` does not start on the condition alone: a short
// read-only interview turns it into an agreement — outcome, what is out
// of scope, what was assumed, and every mandatory criterion with the
// concrete evidence that proves it. The kickoff prompt, every
// continuation and the evaluator all carry the same criteria, so the
// model works toward what the user actually confirmed and a criterion
// whose evidence never appears cannot count as met.

/// One mandatory acceptance criterion and what proves it. The
/// requirement is what must hold; the evidence is the check, artifact
/// or output that shows it does — and because the evaluator sees only
/// the conversation, the evidence has to be something a turn can print.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Criterion {
    pub requirement: String,
    pub evidence: String,
}

/// What the user and the assistant agreed the goal is, before any turn
/// ran.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Agreement {
    /// The desired outcome, in one line — normally the condition itself.
    pub outcome: String,
    /// What the goal must not touch.
    #[serde(default)]
    pub out_of_scope: Vec<String>,
    /// What was assumed rather than asked.
    #[serde(default)]
    pub assumptions: Vec<String>,
    /// What must be shown, one entry per mandatory criterion.
    #[serde(default)]
    pub criteria: Vec<Criterion>,
    /// `true` when the user confirmed it in the interview; `false` when
    /// it was derived because there was nobody to ask (a `-p` run).
    #[serde(default)]
    pub confirmed: bool,
}

impl Agreement {
    /// Nothing empty, no criterion without its evidence: an agreement
    /// that is not complete must not be used to start a goal.
    pub fn is_complete(&self) -> bool {
        !self.outcome.trim().is_empty()
            && !self.criteria.is_empty()
            && self
                .criteria
                .iter()
                .all(|c| !c.requirement.trim().is_empty() && !c.evidence.trim().is_empty())
    }

    fn out_of_scope_text(&self) -> String {
        if self.out_of_scope.is_empty() {
            "nothing beyond the condition".to_string()
        } else {
            self.out_of_scope.join("; ")
        }
    }

    /// The lines the user reads before confirming, and in `/goal`
    /// status afterwards.
    pub fn lines(&self) -> Vec<String> {
        let mut out = vec![format!("◎ goal agreement — {}", self.outcome.trim())];
        out.push(format!("  out of scope: {}", self.out_of_scope_text()));
        if !self.assumptions.is_empty() {
            out.push(format!("  assumptions: {}", self.assumptions.join("; ")));
        }
        out.push(
            "  acceptance criteria — each needs its evidence shown before the goal counts as met:"
                .into(),
        );
        for (i, c) in self.criteria.iter().enumerate() {
            out.push(format!("    {}. {}", i + 1, c.requirement.trim()));
            out.push(format!("       evidence: {}", c.evidence.trim()));
        }
        out.push(format!(
            "  {}",
            if self.confirmed {
                "confirmed by you — nothing ran before this"
            } else {
                "not confirmed with you (no one to ask): derived from the condition"
            }
        ));
        out
    }

    pub fn render(&self) -> String {
        self.lines().join("\n")
    }

    /// The block the prompts carry (kickoff, continuation, evaluator),
    /// so all three read byte-identical criteria.
    pub fn block(&self) -> String {
        let mut s = String::new();
        s.push_str(&format!(
            "Goal agreement ({}):\n",
            if self.confirmed {
                "confirmed by the user"
            } else {
                "assumed, nobody could be asked"
            }
        ));
        s.push_str(&format!("Outcome: {}\n", self.outcome.trim()));
        s.push_str(&format!("Out of scope: {}\n", self.out_of_scope_text()));
        if !self.assumptions.is_empty() {
            s.push_str(&format!("Assumptions: {}\n", self.assumptions.join("; ")));
        }
        s.push_str("Mandatory acceptance criteria — each is met only when its evidence is in the transcript:\n");
        for (i, c) in self.criteria.iter().enumerate() {
            s.push_str(&format!(
                "{}. {}\n   evidence: {}\n",
                i + 1,
                c.requirement.trim(),
                c.evidence.trim()
            ));
        }
        s
    }
}

/// The agreement as a prompt section, or nothing when there is none
/// (an old goal, or one that never got an interview).
fn agreement_block(a: Option<&Agreement>, lead: &str) -> String {
    match a.filter(|a| a.is_complete()) {
        Some(a) => format!("{lead}{}", a.block()),
        None => String::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Met,
    NotMet,
    Impossible,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evaluation {
    pub verdict: Verdict,
    pub reason: String,
}

pub const EVALUATOR_SYSTEM: &str = "You judge whether a coding assistant has met a goal. \
You are given the goal and a transcript of the work so far (USER, ASSISTANT, tool calls and \
TOOL results). Judge ONLY from evidence in the transcript — you cannot run commands or read \
files. A goal is met only when the transcript shows it (for example a test run that passed \
after the last relevant change); the assistant merely claiming success is not enough when \
the goal names a check that was not shown. If the goal includes a limit (a number of turns, \
a time), apply it from the transcript. Reply with ONE JSON object and nothing else:\n\
{\"verdict\": \"met\" | \"not_met\" | \"impossible\", \"reason\": \"<one or two sentences>\"}\n\
Use \"impossible\" only when the goal can never be satisfied (it contradicts itself, needs \
something that does not exist, or the user forbade the only way to reach it). For \
\"not_met\", the reason must say concretely what is still missing, as guidance for the next \
turn.\n\n\
When an <acceptance_criteria> block is present, judge against it: every criterion is \
mandatory, and one is met only when the transcript shows the evidence that criterion names \
(typically the output of the stated command) from after the last relevant change. A \
criterion whose evidence is missing is NOT met, however convincingly the assistant says it \
is done. Report a verdict of \"not_met\" naming the criterion that is still unproven.";

/// The one evaluation request. With an agreement, the criteria ride
/// along in their own block; the goal text stays as the user wrote it.
pub fn evaluator_request_with(
    condition: &str,
    agreement: Option<&Agreement>,
    transcript: &str,
) -> String {
    let criteria = agreement_block(agreement, "\n\n<acceptance_criteria>\n");
    let criteria = if criteria.is_empty() {
        String::new()
    } else {
        format!("{criteria}</acceptance_criteria>")
    };
    format!("<goal>\n{condition}\n</goal>{criteria}\n\n<transcript>\n{transcript}\n</transcript>")
}

/// The message that starts the first goal turn.
pub fn kickoff_prompt_with(condition: &str, agreement: Option<&Agreement>) -> String {
    let agreed = agreement_block(
        agreement,
        "\nLet us work to the goal agreement below. Its criteria are mandatory and the \
         agreement is not yours to change:\n",
    );
    format!(
        "Goal: {condition}\n{agreed}\n\
         Work toward this goal until it is met. After each of your turns a separate check \
         reads the conversation and decides whether the goal holds; if not, you will be asked \
         to continue. It sees only what the conversation shows, so run the checks that prove \
         progress (tests, builds, commands) and let their output speak."
    )
}

/// The message that starts each later goal turn.
pub fn continue_prompt_with(
    condition: &str,
    reason: &str,
    agreement: Option<&Agreement>,
) -> String {
    let agreed = agreement_block(agreement, "\n");
    format!("[goal not yet met] {reason}\n\nContinue working toward the goal: {condition}{agreed}")
}

pub fn retry_prompt(condition: &str, error: &str) -> String {
    format!(
        "[goal: the last turn failed with an error: {error}]\n\nContinue working toward the \
         goal: {condition}"
    )
}

/// Pull the verdict out of the evaluator's reply. Tolerates prose or a
/// code fence around the JSON, and Claude Code's Stop-hook shape
/// (`{"ok": bool, "impossible": bool, "reason": …}`).
pub fn parse_verdict(text: &str) -> Result<Evaluation, String> {
    let start = text.find('{');
    let end = text.rfind('}');
    let (Some(s), Some(e)) = (start, end) else {
        return Err(format!("evaluator reply has no JSON: {}", clip(text, 200)));
    };
    if e < s {
        return Err(format!("evaluator reply has no JSON: {}", clip(text, 200)));
    }
    let v: serde_json::Value = serde_json::from_str(&text[s..=e]).map_err(|err| {
        format!(
            "evaluator reply is not valid JSON ({err}): {}",
            clip(text, 200)
        )
    })?;
    let reason = v["reason"].as_str().unwrap_or("").trim().to_string();
    let verdict = if let Some(s) = v["verdict"].as_str() {
        match s
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '-'], "_")
            .as_str()
        {
            "met" | "achieved" | "done" | "yes" => Verdict::Met,
            "not_met" | "not_yet_met" | "notmet" | "no" | "continue" => Verdict::NotMet,
            "impossible" | "failed" => Verdict::Impossible,
            other => return Err(format!("unknown verdict `{other}`")),
        }
    } else if let Some(ok) = v["ok"].as_bool() {
        if v["impossible"].as_bool() == Some(true) {
            Verdict::Impossible
        } else if ok {
            Verdict::Met
        } else {
            Verdict::NotMet
        }
    } else {
        return Err(format!(
            "evaluator reply has no verdict: {}",
            clip(text, 200)
        ));
    };
    Ok(Evaluation { verdict, reason })
}

/// The conversation as the evaluator reads it: the tail that fits the
/// budget, tool results clipped, thinking left out. The message that
/// started the goal is always kept, even when it falls outside the
/// tail, so the evaluator sees any constraints written there.
pub fn transcript(ctx: &Context, goal_start: usize) -> String {
    let render = |m: &ContextMessage| -> String {
        let mut out = String::new();
        match m {
            ContextMessage::User { content } => {
                out.push_str("USER: ");
                for b in content {
                    match b {
                        ContentBlock::Text { text } => out.push_str(text),
                        ContentBlock::Image { .. } => out.push_str("[image]"),
                    }
                }
            }
            ContextMessage::Assistant { content } => {
                out.push_str("ASSISTANT: ");
                for b in content {
                    match b {
                        AssistantBlock::Text { text } => out.push_str(text),
                        AssistantBlock::Thinking { .. } => {}
                        AssistantBlock::ToolCall { call } => {
                            let args = call.arguments.to_string();
                            out.push_str(&format!(
                                "\n[tool_call {}({})]",
                                call.name,
                                clip(&args, 600)
                            ));
                        }
                    }
                }
            }
            ContextMessage::Tool {
                content, is_error, ..
            } => {
                out.push_str(if *is_error { "TOOL_ERROR: " } else { "TOOL: " });
                out.push_str(&clip_middle(content, TOOL_RESULT_CAP));
            }
        }
        out.push('\n');
        out
    };
    let rendered: Vec<String> = ctx.messages.iter().map(render).collect();
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 0;
    let mut first_kept = rendered.len();
    for (i, r) in rendered.iter().enumerate().rev() {
        if used + r.len() > TRANSCRIPT_BUDGET && !kept.is_empty() {
            break;
        }
        used += r.len();
        kept.push(r);
        first_kept = i;
    }
    kept.reverse();
    let mut out = String::new();
    if goal_start < first_kept {
        if let Some(r) = rendered.get(goal_start) {
            out.push_str(&clip_middle(r, 8_000));
            out.push_str("[… earlier turns omitted …]\n");
        }
    } else if first_kept > 0 {
        out.push_str("[… earlier turns omitted …]\n");
    }
    for r in kept {
        out.push_str(r);
    }
    out
}

/// Index of the message that started the goal (its kickoff prompt,
/// possibly after text the user sent along with it), or
/// `usize::MAX` when it is gone (compacted away, or the goal was set
/// mid-turn). For [`transcript`]'s pinning.
pub fn kickoff_index(ctx: &Context, condition: &str) -> usize {
    // The marker, not the whole prompt: the prompt carries the
    // agreement, and an inline `/goal` line puts text before it.
    let marker = format!("Goal: {condition}\n");
    ctx.messages
        .iter()
        .rposition(|m| match m {
            ContextMessage::User { content } => content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text } if text.contains(&marker))),
            _ => false,
        })
        .unwrap_or(usize::MAX)
}

/// A turn that asked the user something while unattended automation
/// ran, and was refused (`crate::tool::ask_user::UNATTENDED_MARKER` in a
/// tool result after `from`): it is blocked on a decision only the user
/// can make. Returns the assistant's last words, so the pause can say
/// what is missing instead of spinning until [`NO_PROGRESS_LIMIT`].
pub fn blocked_on_user(ctx: &Context, from: usize) -> Option<String> {
    let after = ctx.messages.iter().skip(from);
    let refused = after.clone().any(|m| match m {
        ContextMessage::Tool { content, .. } => {
            content.contains(crate::tool::ask_user::UNATTENDED_MARKER)
        }
        _ => false,
    });
    if !refused {
        return None;
    }
    let last = ctx.messages.iter().rev().find_map(|m| match m {
        ContextMessage::Assistant { content } => content.iter().rev().find_map(|b| match b {
            AssistantBlock::Text { text } if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        }),
        _ => None,
    })?;
    Some(clip(
        &last.split_whitespace().collect::<Vec<_>>().join(" "),
        400,
    ))
}

/// Tool calls made in messages from `from` on — the "did this turn do
/// any work" signal behind [`NO_PROGRESS_LIMIT`].
pub fn tool_calls_since(ctx: &Context, from: usize) -> usize {
    ctx.messages
        .iter()
        .skip(from)
        .map(|m| match m {
            ContextMessage::Assistant { content } => content
                .iter()
                .filter(|b| matches!(b, AssistantBlock::ToolCall { .. }))
                .count(),
            _ => 0,
        })
        .sum()
}

/// What a failed turn means for the goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Won't clear until the user fixes something: the goal is cleared.
    Fatal,
    /// Repeating it now would fail the same way: the goal pauses.
    Pause,
    /// Tends to clear on its own: retried after a wait.
    Transient,
}

pub fn classify_error(e: &str) -> ErrorKind {
    let e = crate::provider::health::without_recorded_failure(e);
    let l = e.to_ascii_lowercase();
    let any = |ws: &[&str]| ws.iter().any(|w| l.contains(w));
    if any(&[
        "401",
        "403",
        "unauthorized",
        "forbidden",
        "invalid api key",
        "invalid_api_key",
        "authentication",
        "insufficient_quota",
        "insufficient balance",
        "credit balance",
        "billing",
        "model_not_found",
        "model not found",
        "does not exist",
        "context_length_exceeded",
        "context length",
        "maximum context",
        "prompt is too long",
    ]) {
        ErrorKind::Fatal
    } else if any(&[
        "429",
        "rate limit",
        "rate_limit",
        "too many requests",
        "usage limit",
        "hook",
    ]) {
        ErrorKind::Pause
    } else {
        ErrorKind::Transient
    }
}

/// Wait before automatic retry `n` (1-based): 30 s, 60 s, 120 s.
pub fn retry_delay(n: u32) -> Duration {
    Duration::from_secs(30 * (1u64 << n.saturating_sub(1).min(4)))
}

/// The shared core of the two goal retry loops — `mode::print`'s
/// `run_goal` and the TUI's `goal::drive::after_goal_turn`: classify
/// the failed turn's error, and on a transient one spend one unit of
/// the retry budget and pick the delay for it.
///
/// Returns `None` when the error is not transient or the budget is
/// exhausted. Output, and the stop (print) vs pause (TUI) reaction to
/// that `None`, stay with each caller.
pub fn retry_decision(error: &str, retries: &mut u32) -> Option<Duration> {
    if classify_error(error) == ErrorKind::Transient && *retries < MAX_RETRIES {
        *retries += 1;
        return Some(retry_delay(*retries));
    }
    None
}

/// Run one evaluation. The error string is for the user.
pub async fn evaluate(
    provider: &dyn Provider,
    condition: &str,
    transcript: &str,
) -> Result<(Evaluation, Usage), String> {
    evaluate_with(provider, condition, None, transcript).await
}

/// One evaluation, with the confirmed agreement's criteria riding along
/// so a criterion whose evidence never showed cannot pass as met.
pub async fn evaluate_with(
    provider: &dyn Provider,
    condition: &str,
    agreement: Option<&Agreement>,
    transcript: &str,
) -> Result<(Evaluation, Usage), String> {
    let ctx = Context {
        system: Some(EVALUATOR_SYSTEM.into()),
        messages: vec![ContextMessage::User {
            content: vec![ContentBlock::Text {
                text: evaluator_request_with(condition, agreement, transcript),
            }],
        }],
        tools: vec![],
        thinking: None,
    };
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    let collect = tokio::spawn(async move {
        let mut text = String::new();
        let mut usage = Usage::default();
        while let Some(ev) = rx.recv().await {
            match ev {
                AgentEvent::TextDelta { text: t, .. } => text.push_str(&t),
                AgentEvent::Done { usage: u, .. } => usage = u,
                _ => {}
            }
        }
        (text, usage)
    });
    let streamed = provider.stream_turn(&ctx, tx).await;
    let (text, usage) = collect
        .await
        .map_err(|e| format!("evaluator task failed: {e}"))?;
    streamed.map_err(|e| format!("goal check failed: {e}"))?;
    let eval = parse_verdict(&text)?;
    Ok((eval, usage))
}

pub use crate::util::duration::format_duration;
use crate::util::text::clip;

/// Keep the start and the end; for command output the end (exit status,
/// test summary) usually matters most.
fn clip_middle(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let head = max / 3;
    let tail = max - head;
    let a: String = s.chars().take(head).collect();
    let b: String = s.chars().skip(n - tail).collect();
    format!("{a}\n[… {} chars omitted …]\n{b}", n - max)
}

// ── the preflight alignment interview ────────────────────────────────
//
// `/goal <condition>` reaches this before any turn runs. Nothing here
// touches the repository: [`scout`] only reads files (never a shell —
// `bash` is not read-only), and the only other actor is the user, via
// the `ask_user` overlay the TUI already owns. The interview asks about
// what the scouting could not settle, shows the agreement it built, and
// needs an explicit answer to its own confirmation question before the
// goal may start.

/// The answers one `ask_user` round came back with.
pub type Answers = BTreeMap<String, ask_user::Answer>;

/// What the TUI shows while the interview runs.
#[derive(Debug, Clone)]
pub enum InterviewEvent {
    /// Lines for the user: the scouting, then the agreement.
    Lines(Vec<String>),
    Done(InterviewOutcome),
}

#[derive(Debug, Clone)]
pub enum InterviewOutcome {
    /// The user answered the confirmation question with "start".
    Confirmed(Agreement),
    /// The user cancelled (Esc, `/goal clear`, the cancel option).
    Cancelled(String),
    /// No interactive UI to ask (a headless run): the caller must not
    /// wait for a dialog that cannot appear.
    Unavailable(String),
}

/// What the preflight knows before it asks anything: the facts it
/// shows the user (who can correct a wrong reading), and the two
/// ambiguities the conversation may already have settled — the check
/// that proves it done, and the area it applies to. A settled ambiguity
/// is not asked about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scout {
    /// Lines shown to the user before the first question.
    pub facts: Vec<String>,
    /// A check the conversation already names.
    pub check: Option<String>,
    /// A file or area the conversation is already about.
    pub area: Option<String>,
    /// The recent conversation itself (clipped): what the user already
    /// said — constraints included — is absorbed here instead of being
    /// asked back.
    pub conversation: String,
}

impl Scout {
    /// The whole scouting: the repository facts, then what the
    /// conversation added.
    pub fn merge(repo: Vec<String>, conversation: Scout) -> Scout {
        let mut facts = repo;
        facts.extend(conversation.facts);
        Scout {
            facts,
            check: conversation.check,
            area: conversation.area,
            conversation: conversation.conversation,
        }
    }

    #[cfg(test)]
    pub fn facts_only(facts: Vec<String>) -> Scout {
        Scout {
            facts,
            ..Default::default()
        }
    }

    #[cfg(test)]
    pub fn with_conversation(facts: Vec<String>, conversation: &str) -> Scout {
        Scout {
            facts,
            conversation: conversation.to_string(),
            ..Default::default()
        }
    }
}

/// Read-only scouting of the conversation, before any question: the
/// last turns are read for a check it already names and the area it is
/// already about, so the interview does not ask what is settled. No
/// side effects — text is only read and clipped.
pub fn scout_conversation(ctx: &Context, limit: usize) -> Scout {
    let mut texts: Vec<String> = Vec::new();
    for m in ctx.messages.iter().rev() {
        match m {
            ContextMessage::User { content } => {
                for b in content {
                    if let ContentBlock::Text { text } = b {
                        texts.push(text.clone());
                    }
                }
            }
            ContextMessage::Assistant { content } => {
                for b in content {
                    if let AssistantBlock::Text { text } = b {
                        texts.push(text.clone());
                    }
                }
            }
            _ => {}
        }
        if texts.len() >= limit {
            break;
        }
    }
    let conversation = texts.join("\n");
    if conversation.trim().is_empty() {
        return Scout::default();
    }
    let remembered = clip(&conversation, 4_000);
    let check = named_check(&conversation.to_ascii_lowercase());
    let area = mentioned_path(&conversation);
    let mut facts = Vec::new();
    match (&check, &area) {
        (Some(c), _) => facts.push(format!("the conversation already names the check `{c}`")),
        (None, Some(a)) => facts.push(format!("the conversation works on `{a}`")),
        (None, None) => {
            let one_line = |t: &str| clip(&t.split_whitespace().collect::<Vec<_>>().join(" "), 120);
            if let Some(first) = texts.iter().find(|t| !t.trim().is_empty()) {
                facts.push(format!("recent context: {}", one_line(first)));
            }
        }
    }
    if check.is_some() && area.is_some() {
        if let Some(a) = &area {
            facts.push(format!("the conversation works on `{a}`"));
        }
    }
    Scout {
        facts,
        check,
        area,
        conversation: remembered,
    }
}

/// The most recent file or path the text mentions, if any.
fn mentioned_path(text: &str) -> Option<String> {
    text.split(|c: char| {
        c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>')
    })
    .map(|t| t.trim_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | '*')))
    .find(|t| {
        t.len() >= 3
            && t.len() <= 120
            && !t.contains("://")
            && !t.eq_ignore_ascii_case("and/or")
            && names_an_area(t)
    })
    .map(str::to_string)
}

/// Read-only scouting of the repository, before any question: the few
/// facts that change what is worth asking, and that the user can
/// correct. Filesystem reads only — no shell, no writes, no turn.
pub fn scout(cwd: &Path) -> Vec<String> {
    let mut facts = Vec::new();
    facts.push(format!("working directory: {}", cwd.display()));
    if let Some(b) = git_branch(&cwd.join(".git")) {
        facts.push(format!("git branch: {b}"));
    }
    match std::fs::read_to_string(cwd.join("Cargo.toml")).ok().as_deref().and_then(package_name) {
        Some(name) => facts.push(format!(
            "Rust project `{name}`: `cargo test`, `cargo build` and `cargo clippy` are the natural checks"
        )),
        None => {
            if cwd.join("package.json").is_file() {
                facts.push("node project: its own test/build script is the natural check".into());
            }
        }
    }
    if cwd.join("docs").is_dir() {
        facts.push("a docs/ directory exists: the goal may need documentation".into());
    }
    facts.truncate(4);
    facts
}

/// The branch `.git/HEAD` points at, without running git.
fn git_branch(git_dir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(b) = head.strip_prefix("ref: refs/heads/") {
        return Some(b.to_string());
    }
    (!head.is_empty()).then(|| format!("detached at {}", &head[..head.len().min(8)]))
}

/// The `[package] name` of a `Cargo.toml`, without a TOML parser.
fn package_name(toml: &str) -> Option<String> {
    for line in toml.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("name") {
            let rest = rest.trim_start();
            if let Some(v) = rest.strip_prefix('=') {
                let v = v.trim().trim_matches('"').trim_matches('\'');
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// A check the condition names itself — a well-known invocation or a
/// backticked command. When there is one, "what proves it done" is not
/// an ambiguity and the interview does not ask about it.
pub fn named_check(condition: &str) -> Option<String> {
    const KNOWN: &[&str] = &[
        "cargo test",
        "cargo build",
        "cargo clippy",
        "cargo check",
        "cargo run",
        "npm test",
        "npm run build",
        "yarn test",
        "pnpm test",
        "pnpm build",
        "pytest",
        "python -m pytest",
        "go test",
        "go build",
        "make test",
        "make check",
        "ctest",
        "dotnet test",
        "mvn test",
        "gradle test",
        "ruff check",
        "tsc --noEmit",
    ];
    let lower = condition.to_ascii_lowercase();
    if let Some(k) = KNOWN.iter().find(|k| lower.contains(**k)) {
        return Some((*k).to_string());
    }
    let mut rest = condition;
    while let Some(i) = rest.find('`') {
        let after = &rest[i + 1..];
        let Some(j) = after.find('`') else { break };
        let span = after[..j].trim();
        if span.contains(char::is_whitespace) && span.split_whitespace().count() <= 8 {
            return Some(span.to_string());
        }
        rest = &after[j + 1..];
    }
    None
}

/// Whether the condition already names the place it applies to (a path
/// or a file with a known extension), which settles "how far".
pub fn names_an_area(condition: &str) -> bool {
    const EXTS: &[&str] = &[
        ".rs", ".md", ".toml", ".py", ".js", ".mjs", ".ts", ".tsx", ".jsx", ".go", ".java", ".css",
        ".html", ".json", ".yaml", ".yml", ".sh", ".sql",
    ];
    condition
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | ':'))
        .map(|t| t.trim_matches(|c: char| "\"'`*".contains(c)))
        .filter(|t| !t.is_empty() && !t.starts_with("http"))
        .any(|t| t.contains('/') || EXTS.iter().any(|e| t.to_ascii_lowercase().ends_with(e)))
}

fn option(id: &str, label: &str, description: &str) -> ask_user::AskOption {
    ask_user::AskOption {
        id: id.into(),
        label: label.into(),
        description: Some(description.into()),
        preview: None,
    }
}

/// Build the questions this goal actually needs: only what scouting
/// (repository and conversation), the condition and the conversation
/// leave open. When an LLM provider is available, it reads the
/// condition, the scouted facts and recent conversation and drafts the
/// questions (scope, expected behaviour, edges, tradeoffs, acceptance);
/// its drafts go through the same validation as a model's `ask_user`
/// arguments. Any fallback — no provider, a refused or malformed draft,
/// a provider error — lands on the static questions, which ask only
/// what the condition and the scouting leave open (never a fixed
/// rules/commit/dependencies questionnaire; those constraints are
/// inherited from project docs and prior instructions). Round two
/// onward marks what was answered before, so "adjust" is a real loop.
///
/// `provider`: one cheap LLM call (`None` in tests and when the caller
/// has no session provider).
pub async fn opening_questions(
    condition: &str,
    scout: &Scout,
    prior: Option<&Answers>,
    provider: Option<&dyn Provider>,
) -> Vec<ask_user::Question> {
    match provider {
        None => static_questions(condition, scout, prior),
        // A successful call that drafted nothing means the goal is
        // already clear: ask nothing this round (straight to the
        // summary). Only a failed/malformed call falls back to the
        // static set.
        Some(p) => clarify_questions(condition, scout, prior, p)
            .await
            .unwrap_or_else(|| static_questions(condition, scout, prior)),
    }
}

/// The static question set: only what the condition and the scouting
/// leave open — the proof, and the reach. There is no fixed
/// rules/commit/dependency questionnaire: such constraints are
/// inherited from project docs and prior instructions, and only a
/// tradeoff that genuinely affects delivery is asked about (by the
/// clarify call, when one exists). Round two onward re-asks the same
/// set with the previous answers marked, so "adjust" is a real loop.
pub fn questions(
    condition: &str,
    scout: &Scout,
    prior: Option<&Answers>,
) -> Vec<ask_user::Question> {
    static_questions(condition, scout, prior)
}

fn static_questions(
    condition: &str,
    scout: &Scout,
    prior: Option<&Answers>,
) -> Vec<ask_user::Question> {
    let prior_sel = |id: &str| -> Vec<String> {
        prior
            .and_then(|p| p.get(id))
            .map(|a| a.selected.clone())
            .unwrap_or_default()
    };
    // Settled already: the condition or the conversation named it, or
    // the user answered it in an earlier round (never re-ask).
    let check_known = scout.check.is_some()
        || named_check(condition).is_some()
        || prior.is_some_and(|p| p.contains_key("check"));
    let area_known = scout.area.is_some()
        || names_an_area(condition)
        || prior.is_some_and(|p| p.contains_key("scope"));
    let facts = &scout.facts;
    let mut out = Vec::new();

    if !check_known {
        let recommended = prior_sel("check");
        out.push(ask_user::Question {
            id: "check".into(),
            title: "Proof".into(),
            question: "The condition does not name a check, so I cannot tell what would prove it done. \
                       What should count as proof? (I am judged only by what the conversation shows.)"
                .into(),
            multi_select: false,
            options: vec![
                option("tests", "The project's tests", "the test command's output showing pass"),
                option("build", "A clean build", "build and linter output with no errors"),
                option("artifact", "A command or artifact", "some output that shows the outcome"),
            ],
            recommended: if recommended.is_empty() {
                vec![if facts.iter().any(|f| f.contains("cargo")) { "tests".into() } else { "artifact".into() }]
            } else {
                recommended
            },
            allow_other: true,
        });
    }

    if !area_known {
        let recommended = prior_sel("scope");
        out.push(ask_user::Question {
            id: "scope".into(),
            title: "Scope".into(),
            question: "The condition names no file or area. How far should this goal reach?".into(),
            multi_select: false,
            options: vec![
                option(
                    "minimal",
                    "The smallest change",
                    "touch nothing else: no refactors, no docs",
                ),
                option(
                    "own-area",
                    "One area of the code",
                    "the part it is about, plus its tests",
                ),
                option(
                    "thorough",
                    "Include tests and docs",
                    "leave the codebase consistent, not just working",
                ),
            ],
            recommended: if recommended.is_empty() {
                vec!["minimal".into()]
            } else {
                recommended
            },
            allow_other: true,
        });
    }

    out.truncate(ask_user::MAX_QUESTIONS);
    out
}

/// How the analyst call is asked to draft clarification questions.
pub const CLARIFY_SYSTEM: &str = "You prepare ONE ask_user round for a coding goal. You cannot run \
commands or read files; judge only from the goal, the known facts and the recent conversation. Draft 1-4 \
questions about UNSETTLED requirements that would change how the work is done or what counts as done: \
scope, expected behaviour, edge cases, tradeoffs, acceptance. Do not ask about routine development \
constraints (commits, dependencies, tests): those are inherited from the project's existing rules. Do \
not re-ask anything the conversation or the facts already settle. If the goal is already clear enough to \
execute, return an empty questions array. Reply with ONE JSON object and nothing else:\n\
{\"questions\": [{\"id\": \"snake_case_id\", \"title\": \"<=40 chars\", \"question\": \"the full question\", \
\"multi_select\": false, \"options\": [{\"id\": \"a\", \"label\": \"<=80 chars\", \"description\": \"what choosing it means\"}, \
...], \"recommended\": \"one option id or array for multi_select\"}]}\n\
2-8 options per question; every option's description states its consequence.";

/// The analyst call's request shape.
pub const CLARIFY_REQUEST: &str = "Draft the next clarification questions, or an empty array when \
nothing is left that would change the implementation or its acceptance.";

/// The context one clarify call runs in: no tools, one user message.
fn clarify_context(request: &str) -> Context {
    Context {
        system: Some(CLARIFY_SYSTEM.into()),
        messages: vec![ContextMessage::User {
            content: vec![ContentBlock::Text {
                text: request.to_string(),
            }],
        }],
        tools: vec![],
        thinking: None,
    }
}

/// The clarify prompt: the condition, the scouted facts, and — from
/// round two — what the user already answered, so the follow-ups
/// branch on their answers and nothing settled is re-asked.
fn clarify_request(
    condition: &str,
    scout: &Scout,
    prior: Option<&Answers>,
    round: usize,
) -> String {
    let mut s = String::new();
    s.push_str(CLARIFY_REQUEST);
    s.push_str("\n\n<goal_condition>\n");
    s.push_str(&clip(condition, 4_000));
    s.push_str("\n</goal_condition>\n");
    for f in &scout.facts {
        s.push_str(&format!("<fact>{}</fact>\n", clip(f, 500)));
    }
    let said = scout.conversation.trim();
    if !said.is_empty() {
        s.push_str("<the_user_already_said>\n");
        s.push_str(&clip(said, 4_000));
        s.push_str("\n</the_user_already_said>\n");
        s.push_str(
            "Anything settled above — constraints, scope, area, checks — is decided; do not ask about it again.\n",
        );
    }
    if round > 1 {
        s.push_str("<already_answered>\n");
        if let Some(p) = prior {
            for (id, a) in p {
                s.push_str(&format!("<answer question_id={id}>"));
                if !a.selected.is_empty() {
                    s.push_str(&format!("selected: {}", a.selected.join(", ")));
                }
                if let Some(o) = &a.other {
                    if !o.trim().is_empty() {
                        s.push_str(&format!(" (their own words: {})", clip(o, 500)));
                    }
                }
                s.push_str("</answer>\n");
            }
        }
        s.push_str("</already_answered>\n");
        s.push_str(
            "Ask follow-up questions that branch on these answers; do not re-ask anything above.\n",
        );
    }
    s
}

/// One analyst call: drafts the questions, validates each through the
/// same path a model's `ask_user` arguments take, and drops malformed
/// ones. `None` when the call failed or nothing usable survived — the
/// caller falls back to the static set.
async fn clarify_questions(
    condition: &str,
    scout: &Scout,
    prior: Option<&Answers>,
    provider: &dyn Provider,
) -> Option<Vec<ask_user::Question>> {
    // Round ≥ 2 carries the answers so far, so the drafted follow-ups
    // branch on what the user chose and never re-ask what is settled.
    let round = usize::from(prior.is_some_and(|p| !p.is_empty())) + 1;
    let request = clarify_request(condition, scout, prior, round);
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(16);
    let collect = tokio::spawn(async move {
        let mut text = String::new();
        while let Some(ev) = rx.recv().await {
            if let AgentEvent::TextDelta { text: t, .. } = ev {
                text.push_str(&t);
            }
        }
        text
    });
    provider
        .stream_turn(&clarify_context(&request), tx)
        .await
        .ok()?;
    let text = collect.await.ok()?;
    let drafts = parse_drafts(&text).ok()?;
    let mut out = Vec::new();
    for d in drafts {
        if let Some(q) = question_from_draft(d) {
            out.push(q);
            if out.len() >= ask_user::MAX_QUESTIONS {
                break;
            }
        }
    }
    // An empty draft is a real answer — "the goal is clear, ask
    // nothing" — so it returns `Some(vec![])` and the interview skips
    // the questions for this round. `None` is only for a failed call.
    Some(out)
}

/// One drafted question, as the analyst's JSON is parsed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftQuestion {
    pub id: String,
    #[serde(default)]
    pub title: String,
    pub question: String,
    #[serde(default)]
    pub multi_select: bool,
    pub options: Vec<DraftOption>,
    #[serde(default)]
    pub recommended: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftOption {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
}

/// Pull the drafted questions out of the analyst's reply. Tolerates
/// prose or a code fence around the JSON.
pub fn parse_drafts(text: &str) -> Result<Vec<DraftQuestion>, String> {
    let start = text.find('{');
    let end = text.rfind('}');
    let (Some(s), Some(e)) = (start, end) else {
        return Err(format!("clarifier reply has no JSON: {}", clip(text, 200)));
    };
    if e < s {
        return Err(format!("clarifier reply has no JSON: {}", clip(text, 200)));
    }
    let v: serde_json::Value = serde_json::from_str(&text[s..=e]).map_err(|err| {
        format!(
            "clarifier reply is not valid JSON ({err}): {}",
            clip(text, 200)
        )
    })?;
    let arr = v
        .get("questions")
        .and_then(|q| q.as_array())
        .ok_or_else(|| "clarifier reply has no questions array".to_string())?;
    serde_json::from_value::<Vec<DraftQuestion>>(serde_json::Value::Array(arr.clone()))
        .map_err(|e| format!("clarifier reply questions are malformed: {e}"))
}

/// A draft becomes a real question: `allow_other` is always on (the
/// user is never forced into preset options), the title falls back to
/// the id, and the result goes through the exact validation a model's
/// `ask_user` arguments get. `None` when the draft is malformed.
fn question_from_draft(d: DraftQuestion) -> Option<ask_user::Question> {
    let mut q = ask_user::Question {
        id: d.id,
        title: d.title,
        question: d.question,
        multi_select: d.multi_select,
        options: d
            .options
            .into_iter()
            .map(|o| ask_user::AskOption {
                id: o.id,
                label: o.label,
                description: o.description,
                preview: None,
            })
            .collect(),
        recommended: match d.recommended {
            None => Vec::new(),
            Some(serde_json::Value::String(s)) => vec![s],
            Some(serde_json::Value::Array(a)) => a
                .into_iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            Some(_) => Vec::new(),
        },
        allow_other: true,
    };
    if q.title.trim().is_empty() {
        q.title = q.id.clone();
    }
    ask_user::parse_questions(&serde_json::json!({"questions": [q.to_json()]}))
        .ok()
        .map(|mut qs| {
            qs.pop()
                .expect("parse_questions returns one question per input")
        })
}

/// The evidence a "done" claim needs, from the answers (or, when the
/// condition or the conversation named the check itself, from that).
fn evidence_for(condition: &str, scout: &Scout, answers: &Answers) -> String {
    if let Some(other) = answers.get("check").and_then(|a| a.other.clone()) {
        return other;
    }
    match answers
        .get("check")
        .and_then(|a| a.selected.first())
        .map(String::as_str)
    {
        Some("tests") => {
            "the test command's output in the transcript, ending in `test result: ok` / `0 failed`"
                .into()
        }
        Some("build") => {
            "`cargo build` (and `cargo clippy`) output with no errors from this work".into()
        }
        Some("artifact") => format!(
            "command output in the transcript that shows: {}",
            condition.trim()
        ),
        _ => match scout.check.clone().or_else(|| named_check(condition)) {
            Some(c) => format!("`{c}` output in the transcript, showing it passes"),
            None => format!(
                "command output in the transcript that shows: {}",
                condition.trim()
            ),
        },
    }
}

/// The agreement the answers add up to. Always at least one criterion,
/// each with evidence; the scope choice and any free-text "other"
/// answer become scope notes or extra rules, in the user's words.
pub fn agreement_from(condition: &str, scout: &Scout, answers: &Answers) -> Agreement {
    let mut a = Agreement {
        outcome: condition.trim().to_string(),
        confirmed: true,
        ..Default::default()
    };
    let selected = |id: &str| {
        answers
            .get(id)
            .map(|x| x.selected.clone())
            .unwrap_or_default()
    };
    let other = |id: &str| answers.get(id).and_then(|x| x.other.clone());

    match selected("scope").first().map(String::as_str) {
        Some("minimal") => a
            .out_of_scope
            .push("refactors, documentation and unrelated cleanup".into()),
        Some("own-area") => a
            .out_of_scope
            .push("anything outside the area the condition names".into()),
        Some("thorough") => a
            .assumptions
            .push("tests and docs may be updated where behaviour changes".into()),
        _ => {}
    }
    if let Some(o) = other("scope") {
        a.assumptions.push(format!("scope, in your words: {o}"));
    }
    // Every question that is not the proof or the scope rides along as
    // the user's own rule, whatever the question was about — the
    // clarify call drafts questions per goal, so the agreement must not
    // hard-code their ids.
    for (id, ans) in answers.iter() {
        if id == "check" || id == "scope" {
            continue;
        }
        if let Some(o) = &ans.other {
            if !o.trim().is_empty() {
                a.assumptions.push(format!("{id}, in your words: {o}"));
            }
        }
        for sel in &ans.selected {
            if let Some(label) = clarify_option_label(id, sel) {
                a.assumptions.push(format!("{id}: {label}"));
            }
        }
    }

    let evidence = evidence_for(condition, scout, answers);
    a.criteria.push(Criterion {
        requirement: condition.trim().to_string(),
        evidence: evidence.clone(),
    });
    a.assumptions.push("a criterion is met only when its evidence is in the transcript; saying it is done is not evidence".into());
    a
}

/// The label of an option chosen in a clarify question, looked up in
/// the round's drafted options. Always `None` for the two static
/// questions (`check`, `scope`), whose handling is hard-coded.
fn clarify_option_label(_id: &str, _sel: &str) -> Option<String> {
    None
}

/// The one question that may start the goal. Separate from the others
/// on purpose: a chat message, an interview answer or a "sounds good"
/// cannot start automation — only this answer can. The "ask more"
/// round option (another clarification round) is appended by the
/// interview, never by this function, so this answer set alone can
/// never extend the questioning.
pub fn confirm_question(a: &Agreement) -> ask_user::Question {
    let preview: String = a
        .render()
        .chars()
        .take(ask_user::MAX_PREVIEW.min(3_000))
        .collect();
    let mut start = option(
        "start",
        "Confirm and start",
        "begin the first turn with this agreement",
    );
    start.preview = Some(preview);
    ask_user::Question {
        id: "confirm".into(),
        title: "Confirm".into(),
        question:
            "Start the goal with the agreement shown above? Nothing has run yet, and nothing will \
                   until you pick Confirm."
                .into(),
        multi_select: false,
        options: vec![
            start,
            option(
                "adjust",
                "Adjust the answers",
                "ask the alignment questions again",
            ),
            option("cancel", "Cancel", "nothing runs and the goal is not set"),
        ],
        recommended: vec!["start".into()],
        allow_other: false,
    }
}

/// An agreement nothing asked about: derived from the condition alone,
/// for a run with nobody to answer (`-p`). `confirmed` stays false, so
/// every prompt the model and the evaluator read says it was assumed.
pub fn implicit_agreement(
    condition: &str,
    facts: &[String],
    criteria: Option<Vec<Criterion>>,
) -> Agreement {
    let mut a = Agreement {
        outcome: condition.trim().to_string(),
        confirmed: false,
        ..Default::default()
    };
    match criteria {
        Some(c) if !c.is_empty() => a.criteria = c,
        _ => {
            let evidence = named_check(condition)
                .map(|c| format!("`{c}` output in the transcript, showing it passes"))
                .unwrap_or_else(|| {
                    format!(
                        "command output in the transcript that shows: {}",
                        condition.trim()
                    )
                });
            a.criteria.push(Criterion {
                requirement: condition.trim().to_string(),
                evidence,
            });
            if facts.iter().any(|f| f.contains("`cargo")) {
                a.criteria.push(Criterion {
                    requirement: "nothing that worked before is broken".into(),
                    evidence: "`cargo test` output in the transcript showing 0 failures".into(),
                });
            }
        }
    }
    a.assumptions.push(
        "nobody was asked: a headless run cannot answer a question, so this agreement was derived from \
         the condition (set NANOPI_GOAL_CRITERIA to supply exact criteria)"
            .into(),
    );
    a
}

/// `NANOPI_GOAL_CRITERIA`: one criterion per line, `requirement => evidence`.
/// Blank lines and `#` comments are skipped; a malformed line is an
/// error rather than a silent drop, so a bad run stops instead of
/// judging against something nobody wrote.
pub fn parse_criteria(s: &str) -> Result<Vec<Criterion>, String> {
    let mut out = Vec::new();
    for (i, line) in s.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((req, ev)) = line.split_once("=>") else {
            return Err(format!(
                "NANOPI_GOAL_CRITERIA line {} is not `requirement => evidence`: {line}",
                i + 1
            ));
        };
        let (req, ev) = (req.trim(), ev.trim());
        if req.is_empty() || ev.is_empty() {
            return Err(format!(
                "NANOPI_GOAL_CRITERIA line {} has an empty side: {line}",
                i + 1
            ));
        }
        out.push(Criterion {
            requirement: req.to_string(),
            evidence: ev.to_string(),
        });
    }
    Ok(out)
}

/// `NANOPI_GOAL_REQUIRE_CRITERIA`: on for any non-empty value other than
/// `0`, `false`, `no` or `off` (case-insensitive, whitespace trimmed).
pub fn require_criteria_enabled(v: Option<&str>) -> bool {
    v.map(str::trim).is_some_and(|v| {
        !v.is_empty()
            && !["0", "false", "no", "off"]
                .iter()
                .any(|f| v.eq_ignore_ascii_case(f))
    })
}

/// The criteria a headless `-p "/goal ..."` run is judged against.
///
/// `criteria` is `NANOPI_GOAL_CRITERIA`, `require` is
/// `NANOPI_GOAL_REQUIRE_CRITERIA`. Without the switch this is the
/// long-standing behaviour: unset/blank → `None` (the agreement is derived
/// from the condition), malformed → error. With it, a run that has no
/// criteria of its own — unset, blank, or only comments — is refused
/// instead of derived, because nobody is there to confirm a derived one.
pub fn headless_criteria(
    criteria: Option<&str>,
    require: Option<&str>,
) -> Result<Option<Vec<Criterion>>, String> {
    let strict = require_criteria_enabled(require);
    let parsed = match criteria {
        Some(v) if !v.trim().is_empty() => Some(parse_criteria(v)?),
        _ => None,
    };
    if strict && parsed.as_ref().map_or(true, |c| c.is_empty()) {
        return Err(
            "NANOPI_GOAL_REQUIRE_CRITERIA is set but NANOPI_GOAL_CRITERIA supplies no criteria: \
             refusing to derive them from the condition. Set NANOPI_GOAL_CRITERIA \
             (one `requirement => evidence` per line) or unset NANOPI_GOAL_REQUIRE_CRITERIA"
                .into(),
        );
    }
    Ok(parsed)
}

async fn ask(
    tool: &ask_user::AskUserTool,
    qs: &[ask_user::Question],
) -> Result<Option<Answers>, String> {
    if qs.is_empty() {
        return Ok(Some(Answers::new()));
    }
    let args =
        serde_json::json!({ "questions": qs.iter().map(|q| q.to_json()).collect::<Vec<_>>() });
    match tool.ask(&args).await? {
        ask_user::AskUserReply::Cancelled => Ok(None),
        ask_user::AskUserReply::Answered(a) => Ok(Some(a)),
    }
}

/// The interview, as the user experiences it: scouting lines, the
/// clarification questions that are genuinely open, the agreement,
/// then a dedicated confirmation question. It reports through `tx` so
/// the TUI keeps drawing while it waits for a human to type.
///
/// `provider` enables the LLM clarify call that drafts per-goal
/// questions and follow-ups (`None` when there is no session provider:
/// the static set, which never includes the rules questionnaire).
///
/// Rounds: each round asks what is still open, then shows the
/// agreement and asks for confirmation. `ask more` or `adjust` starts
/// another round when there were questions to answer. If the answers
/// add nothing, the interview exits without starting. With no questions
/// left, the user goes straight to the summary and can start or cancel.
pub async fn run_interview(
    tool: ask_user::AskUserTool,
    condition: String,
    cwd: std::path::PathBuf,
    conversation: Scout,
    provider: Option<&dyn Provider>,
    tx: mpsc::UnboundedSender<InterviewEvent>,
) {
    let send = |e: InterviewEvent| {
        let _ = tx.send(e);
    };
    // Repository first, then what the conversation settled: both are
    // shown, so a wrong reading is corrected before a question is asked.
    let scouted = Scout::merge(scout(&cwd), conversation);
    let mut head = vec![format!(
        "◎ aligning the goal (read-only, nothing runs yet): {condition}"
    )];
    head.extend(scouted.facts.iter().map(|f| format!("  · {f}")));
    send(InterviewEvent::Lines(head));

    let mut settled = Answers::new();
    loop {
        // What is still open this round. The clarify call sees the
        // answers so far, so its follow-ups branch on them and never
        // re-ask what is settled; the static set simply runs out.
        let qs = opening_questions(&condition, &scouted, Some(&settled), provider).await;
        if !qs.is_empty() {
            let answers = match ask(&tool, &qs).await {
                Err(e) => return send(InterviewEvent::Done(InterviewOutcome::Unavailable(e))),
                Ok(None) => {
                    return send(InterviewEvent::Done(InterviewOutcome::Cancelled(
                        "the alignment questions were cancelled".into(),
                    )))
                }
                Ok(Some(a)) => a,
            };
            // Only answers this round did not already have move the
            // agreement forward: repeated rounds add nothing once the
            // user's answers stop changing.
            let mut fresh = false;
            for (id, a) in answers {
                let changed = settled.get(&id).map(|old| old != &a).unwrap_or(true);
                if changed
                    && (!a.selected.is_empty()
                        || a.other.as_deref().is_some_and(|o| !o.trim().is_empty()))
                {
                    fresh = true;
                }
                if changed {
                    settled.insert(id, a);
                }
            }
            if !fresh {
                return send(InterviewEvent::Done(InterviewOutcome::Cancelled(
                    "the clarification added no new answers: nothing ran".into(),
                )));
            }
        }

        // The summary + confirmation. With questions still open the
        // user may instead send the interview back for another round.
        let agreement = agreement_from(&condition, &scouted, &settled);
        send(InterviewEvent::Lines(agreement.lines()));
        let mut confirm = confirm_question(&agreement);
        if qs.is_empty() {
            confirm.options.retain(|o| o.id != "adjust");
        } else {
            confirm.options.push(option(
                "ask-more",
                "Not settled yet — ask more",
                "another round of questions, branching on your answers",
            ));
        }
        let choice = match ask(&tool, &[confirm]).await {
            Err(e) => return send(InterviewEvent::Done(InterviewOutcome::Unavailable(e))),
            Ok(None) => {
                return send(InterviewEvent::Done(InterviewOutcome::Cancelled(
                    "cancelled before confirming: nothing ran".into(),
                )))
            }
            Ok(Some(mut a)) => a.remove("confirm").map(|answer| answer.selected),
        };
        match choice.as_deref() {
            Some([id]) if id == "start" => {
                return send(InterviewEvent::Done(InterviewOutcome::Confirmed(agreement)))
            }
            Some([id]) if id == "cancel" => {
                return send(InterviewEvent::Done(InterviewOutcome::Cancelled(
                    "cancelled at the confirmation: nothing ran".into(),
                )))
            }
            Some([id]) if !qs.is_empty() && (id == "ask-more" || id == "adjust") => {}
            _ => {
                return send(InterviewEvent::Done(InterviewOutcome::Cancelled(
                    "no valid confirmation option was selected: nothing ran".into(),
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests;
