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
use crate::event::{AgentEvent, Usage};
use crate::agent::loop_::Provider;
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
        out.push("  acceptance criteria — each needs its evidence shown before the goal counts as met:".into());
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
        s.push_str(&format!("Goal agreement ({}):\n", if self.confirmed { "confirmed by the user" } else { "assumed, nobody could be asked" }));
        s.push_str(&format!("Outcome: {}\n", self.outcome.trim()));
        s.push_str(&format!("Out of scope: {}\n", self.out_of_scope_text()));
        if !self.assumptions.is_empty() {
            s.push_str(&format!("Assumptions: {}\n", self.assumptions.join("; ")));
        }
        s.push_str("Mandatory acceptance criteria — each is met only when its evidence is in the transcript:\n");
        for (i, c) in self.criteria.iter().enumerate() {
            s.push_str(&format!("{}. {}\n   evidence: {}\n", i + 1, c.requirement.trim(), c.evidence.trim()));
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
pub fn evaluator_request(condition: &str, transcript: &str) -> String {
    evaluator_request_with(condition, None, transcript)
}

pub fn evaluator_request_with(condition: &str, agreement: Option<&Agreement>, transcript: &str) -> String {
    let criteria = agreement_block(agreement, "\n\n<acceptance_criteria>\n");
    let criteria = if criteria.is_empty() { String::new() } else { format!("{criteria}</acceptance_criteria>") };
    format!("<goal>\n{condition}\n</goal>{criteria}\n\n<transcript>\n{transcript}\n</transcript>")
}

/// The message that starts the first goal turn.
pub fn kickoff_prompt(condition: &str) -> String {
    kickoff_prompt_with(condition, None)
}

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
pub fn continue_prompt(condition: &str, reason: &str) -> String {
    continue_prompt_with(condition, reason, None)
}

pub fn continue_prompt_with(condition: &str, reason: &str, agreement: Option<&Agreement>) -> String {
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
    let v: serde_json::Value = serde_json::from_str(&text[s..=e])
        .map_err(|err| format!("evaluator reply is not valid JSON ({err}): {}", clip(text, 200)))?;
    let reason = v["reason"].as_str().unwrap_or("").trim().to_string();
    let verdict = if let Some(s) = v["verdict"].as_str() {
        match s.trim().to_ascii_lowercase().replace([' ', '-'], "_").as_str() {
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
        return Err(format!("evaluator reply has no verdict: {}", clip(text, 200)));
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
                            out.push_str(&format!("\n[tool_call {}({})]", call.name, clip(&args, 600)));
                        }
                    }
                }
            }
            ContextMessage::Tool { content, is_error, .. } => {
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
        ContextMessage::Tool { content, .. } => content.contains(crate::tool::ask_user::UNATTENDED_MARKER),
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
    Some(clip(&last.split_whitespace().collect::<Vec<_>>().join(" "), 400))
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
    } else if any(&["429", "rate limit", "rate_limit", "too many requests", "usage limit", "hook"]) {
        ErrorKind::Pause
    } else {
        ErrorKind::Transient
    }
}

/// Wait before automatic retry `n` (1-based): 30 s, 60 s, 120 s.
pub fn retry_delay(n: u32) -> Duration {
    Duration::from_secs(30 * (1u64 << n.saturating_sub(1).min(4)))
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
            content: vec![ContentBlock::Text { text: evaluator_request_with(condition, agreement, transcript) }],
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
    let (text, usage) = collect.await.map_err(|e| format!("evaluator task failed: {e}"))?;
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

/// Refine → confirm rounds before the interview gives up and nothing
/// starts.
pub const MAX_INTERVIEW_ROUNDS: usize = 4;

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
}

impl Scout {
    /// The whole scouting: the repository facts, then what the
    /// conversation added.
    pub fn merge(repo: Vec<String>, conversation: Scout) -> Scout {
        let mut facts = repo;
        facts.extend(conversation.facts);
        Scout { facts, check: conversation.check, area: conversation.area }
    }

    pub fn facts_only(facts: Vec<String>) -> Scout {
        Scout { facts, ..Default::default() }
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
    Scout { facts, check, area }
}

/// The most recent file or path the text mentions, if any.
fn mentioned_path(text: &str) -> Option<String> {
    text.split(|c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>'))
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
        "cargo test", "cargo build", "cargo clippy", "cargo check", "cargo run",
        "npm test", "npm run build", "yarn test", "pnpm test", "pnpm build",
        "pytest", "python -m pytest", "go test", "go build", "make test", "make check",
        "ctest", "dotnet test", "mvn test", "gradle test", "ruff check", "tsc --noEmit",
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
        ".rs", ".md", ".toml", ".py", ".js", ".mjs", ".ts", ".tsx", ".jsx", ".go", ".java",
        ".css", ".html", ".json", ".yaml", ".yml", ".sh", ".sql",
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

/// The questions this goal actually needs: only what the scouting
/// (repository and conversation) and the condition leave open. Round
/// two onward re-asks the same set with the previous answers marked, so
/// "adjust" is a real loop.
pub fn questions(condition: &str, scout: &Scout, prior: Option<&Answers>) -> Vec<ask_user::Question> {
    let prior_sel = |id: &str| -> Vec<String> {
        prior
            .and_then(|p| p.get(id))
            .map(|a| a.selected.clone())
            .unwrap_or_default()
    };
    // Settled already: the condition or the conversation named it.
    let check_known = scout.check.is_some() || named_check(condition).is_some();
    let area_known = scout.area.is_some() || names_an_area(condition);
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
                option("minimal", "The smallest change", "touch nothing else: no refactors, no docs"),
                option("own-area", "One area of the code", "the part it is about, plus its tests"),
                option("thorough", "Include tests and docs", "leave the codebase consistent, not just working"),
            ],
            recommended: if recommended.is_empty() { vec!["minimal".into()] } else { recommended },
            allow_other: true,
        });
    }

    let recommended = prior_sel("constraints");
    out.push(ask_user::Question {
        id: "constraints".into(),
        title: "Rules".into(),
        question: "Which constraints apply while it works? Pick any that do.".into(),
        multi_select: true,
        options: vec![
            option("no-commit", "No commits or pushes", "leave everything uncommitted in the work tree"),
            option("no-deps", "No new dependencies", "solve it with what the project already has"),
            option("keep-green", "Keep the suite green", "nothing that worked before may break"),
            option("ask-before-risky", "Stop before anything destructive", "report and wait instead of deleting or rewriting"),
        ],
        recommended: if recommended.is_empty() {
            vec!["no-commit".into(), "keep-green".into()]
        } else {
            recommended
        },
        allow_other: true,
    });

    out.truncate(ask_user::MAX_QUESTIONS);
    out
}

/// The evidence a "done" claim needs, from the answers (or, when the
/// condition or the conversation named the check itself, from that).
fn evidence_for(condition: &str, scout: &Scout, answers: &Answers) -> String {
    if let Some(other) = answers.get("check").and_then(|a| a.other.clone()) {
        return other;
    }
    match answers.get("check").and_then(|a| a.selected.first()).map(String::as_str) {
        Some("tests") => "the test command's output in the transcript, ending in `test result: ok` / `0 failed`".into(),
        Some("build") => "`cargo build` (and `cargo clippy`) output with no errors from this work".into(),
        Some("artifact") => format!("command output in the transcript that shows: {}", condition.trim()),
        _ => match scout.check.clone().or_else(|| named_check(condition)) {
            Some(c) => format!("`{c}` output in the transcript, showing it passes"),
            None => format!("command output in the transcript that shows: {}", condition.trim()),
        },
    }
}

/// The agreement the answers add up to. Always at least one criterion,
/// each with evidence; every constraint becomes something the goal must
/// not do or must show.
pub fn agreement_from(condition: &str, scout: &Scout, answers: &Answers) -> Agreement {
    let mut a = Agreement {
        outcome: condition.trim().to_string(),
        confirmed: true,
        ..Default::default()
    };
    let selected = |id: &str| answers.get(id).map(|x| x.selected.clone()).unwrap_or_default();
    let other = |id: &str| answers.get(id).and_then(|x| x.other.clone());

    match selected("scope").first().map(String::as_str) {
        Some("minimal") => a.out_of_scope.push("refactors, documentation and unrelated cleanup".into()),
        Some("own-area") => a.out_of_scope.push("anything outside the area the condition names".into()),
        Some("thorough") => a.assumptions.push("tests and docs may be updated where behaviour changes".into()),
        _ => {}
    }
    if let Some(o) = other("scope") {
        a.assumptions.push(format!("scope, in your words: {o}"));
    }

    let rules = selected("constraints");
    if rules.iter().any(|r| r == "no-commit") {
        a.out_of_scope.push("commits and pushes (nothing is stashed, reverted or committed)".into());
    }
    if rules.iter().any(|r| r == "no-deps") {
        a.out_of_scope.push("new dependencies".into());
    }
    if rules.iter().any(|r| r == "ask-before-risky") {
        a.assumptions.push("stop and report before anything destructive".into());
    }
    if let Some(o) = other("constraints") {
        a.assumptions.push(format!("extra rule, in your words: {o}"));
    }

    let evidence = evidence_for(condition, scout, answers);
    a.criteria.push(Criterion { requirement: condition.trim().to_string(), evidence: evidence.clone() });
    let tests_are_the_proof = evidence.contains("test result") || evidence.contains("cargo test");
    if rules.iter().any(|r| r == "keep-green") && !tests_are_the_proof {
        let suite = scout
            .check
            .clone()
            .or_else(|| named_check(condition))
            .filter(|c| c.contains("test"))
            .unwrap_or_else(|| {
                if scout.facts.iter().any(|f| f.contains("`cargo")) {
                    "cargo test".into()
                } else {
                    "the project's test command".into()
                }
            });
        a.criteria.push(Criterion {
            requirement: "nothing that worked before is broken".into(),
            evidence: format!("`{suite}` output in the transcript showing 0 failures"),
        });
    }
    a.assumptions.push("a criterion is met only when its evidence is in the transcript; saying it is done is not evidence".into());
    a
}

/// The one question that may start the goal. Separate from the others
/// on purpose: a chat message, an interview answer or a "sounds good"
/// cannot start automation — only this answer can.
pub fn confirm_question(a: &Agreement) -> ask_user::Question {
    let preview: String = a.render().chars().take(ask_user::MAX_PREVIEW.min(3_000)).collect();
    let mut start = option("start", "Confirm and start", "begin the first turn with this agreement");
    start.preview = Some(preview);
    ask_user::Question {
        id: "confirm".into(),
        title: "Confirm".into(),
        question: "Start the goal with the agreement shown above? Nothing has run yet, and nothing will \
                   until you pick Confirm."
            .into(),
        multi_select: false,
        options: vec![
            start,
            option("adjust", "Adjust the answers", "ask the alignment questions again"),
            option("cancel", "Cancel", "nothing runs and the goal is not set"),
        ],
        recommended: vec!["start".into()],
        allow_other: false,
    }
}

/// An agreement nothing asked about: derived from the condition alone,
/// for a run with nobody to answer (`-p`). `confirmed` stays false, so
/// every prompt the model and the evaluator read says it was assumed.
pub fn implicit_agreement(condition: &str, facts: &[String], criteria: Option<Vec<Criterion>>) -> Agreement {
    let mut a = Agreement { outcome: condition.trim().to_string(), confirmed: false, ..Default::default() };
    match criteria {
        Some(c) if !c.is_empty() => a.criteria = c,
        _ => {
            let evidence = named_check(condition)
                .map(|c| format!("`{c}` output in the transcript, showing it passes"))
                .unwrap_or_else(|| format!("command output in the transcript that shows: {}", condition.trim()));
            a.criteria.push(Criterion { requirement: condition.trim().to_string(), evidence });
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
            return Err(format!("NANOPI_GOAL_CRITERIA line {} has an empty side: {line}", i + 1));
        }
        out.push(Criterion { requirement: req.to_string(), evidence: ev.to_string() });
    }
    Ok(out)
}

/// `NANOPI_GOAL_REQUIRE_CRITERIA`: on for any non-empty value other than
/// `0`, `false`, `no` or `off` (case-insensitive, whitespace trimmed).
pub fn require_criteria_enabled(v: Option<&str>) -> bool {
    v.map(str::trim).is_some_and(|v| {
        !v.is_empty() && !["0", "false", "no", "off"].iter().any(|f| v.eq_ignore_ascii_case(f))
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

async fn ask(tool: &ask_user::AskUserTool, qs: &[ask_user::Question]) -> Result<Option<Answers>, String> {
    if qs.is_empty() {
        return Ok(Some(Answers::new()));
    }
    let args = serde_json::json!({ "questions": qs.iter().map(|q| q.to_json()).collect::<Vec<_>>() });
    match tool.ask(&args).await? {
        ask_user::AskUserReply::Cancelled => Ok(None),
        ask_user::AskUserReply::Answered(a) => Ok(Some(a)),
    }
}

/// The interview, as the user experiences it: scouting lines, the
/// questions that are genuinely open, the agreement, then a dedicated
/// confirmation question. It reports through `tx` so the TUI keeps
/// drawing while it waits for a human to type.
pub async fn run_interview(
    tool: ask_user::AskUserTool,
    condition: String,
    cwd: std::path::PathBuf,
    conversation: Scout,
    tx: mpsc::UnboundedSender<InterviewEvent>,
) {
    let send = |e: InterviewEvent| {
        let _ = tx.send(e);
    };
    // Repository first, then what the conversation settled: both are
    // shown, so a wrong reading is corrected before a question is asked.
    let scouted = Scout::merge(scout(&cwd), conversation);
    let mut head = vec![format!("◎ aligning the goal (read-only, nothing runs yet): {condition}")];
    head.extend(scouted.facts.iter().map(|f| format!("  · {f}")));
    send(InterviewEvent::Lines(head));

    let mut prior: Option<Answers> = None;
    for _ in 0..MAX_INTERVIEW_ROUNDS {
        let qs = questions(&condition, &scouted, prior.as_ref());
        let answers = match ask(&tool, &qs).await {
            Err(e) => return send(InterviewEvent::Done(InterviewOutcome::Unavailable(e))),
            Ok(None) => {
                return send(InterviewEvent::Done(InterviewOutcome::Cancelled(
                    "the alignment questions were cancelled".into(),
                )))
            }
            Ok(Some(a)) => a,
        };
        let agreement = agreement_from(&condition, &scouted, &answers);
        send(InterviewEvent::Lines(agreement.lines()));
        let choice = match ask(&tool, &[confirm_question(&agreement)]).await {
            Err(e) => return send(InterviewEvent::Done(InterviewOutcome::Unavailable(e))),
            Ok(None) => {
                return send(InterviewEvent::Done(InterviewOutcome::Cancelled(
                    "cancelled before confirming: nothing ran".into(),
                )))
            }
            Ok(Some(a)) => a.get("confirm").and_then(|x| x.selected.first().cloned()).unwrap_or_default(),
        };
        match choice.as_str() {
            "start" => return send(InterviewEvent::Done(InterviewOutcome::Confirmed(agreement))),
            "cancel" => {
                return send(InterviewEvent::Done(InterviewOutcome::Cancelled(
                    "cancelled at the confirmation: nothing ran".into(),
                )))
            }
            // "adjust" (or no answer): ask again, previous answers marked.
            _ => prior = Some(answers),
        }
    }
    send(InterviewEvent::Done(InterviewOutcome::Cancelled(format!(
        "the agreement was not confirmed in {MAX_INTERVIEW_ROUNDS} rounds: nothing ran"
    ))));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::context::ToolCallBlock;

    #[test]
    fn args() {
        assert_eq!(parse_args(""), Ok(GoalCmd::Status));
        assert_eq!(parse_args("  "), Ok(GoalCmd::Status));
        for a in ["clear", "stop", "OFF", "reset", "none", "cancel"] {
            assert_eq!(parse_args(a), Ok(GoalCmd::Clear), "{a}");
        }
        assert_eq!(
            parse_args(" all tests pass "),
            Ok(GoalCmd::Set("all tests pass".into()))
        );
        assert!(parse_args(&"x".repeat(MAX_CONDITION_CHARS)).is_ok());
        assert!(parse_args(&"x".repeat(MAX_CONDITION_CHARS + 1)).is_err());
    }

    #[test]
    fn verdicts() {
        let e = parse_verdict(r#"{"verdict":"met","reason":"tests pass"}"#).unwrap();
        assert_eq!(e, Evaluation { verdict: Verdict::Met, reason: "tests pass".into() });
        let e = parse_verdict("Sure.\n```json\n{\"verdict\": \"not_met\", \"reason\": \"2 tests fail\"}\n```").unwrap();
        assert_eq!(e.verdict, Verdict::NotMet);
        assert_eq!(e.reason, "2 tests fail");
        assert_eq!(parse_verdict(r#"{"verdict":"Not met"}"#).unwrap().verdict, Verdict::NotMet);
        assert_eq!(parse_verdict(r#"{"verdict":"impossible","reason":"x"}"#).unwrap().verdict, Verdict::Impossible);
        // Claude Code's Stop-hook shape.
        assert_eq!(parse_verdict(r#"{"ok":true}"#).unwrap().verdict, Verdict::Met);
        assert_eq!(parse_verdict(r#"{"ok":false,"reason":"r"}"#).unwrap().verdict, Verdict::NotMet);
        assert_eq!(parse_verdict(r#"{"ok":false,"impossible":true}"#).unwrap().verdict, Verdict::Impossible);
        assert!(parse_verdict("the goal is met").is_err());
        assert!(parse_verdict(r#"{"verdict":"maybe"}"#).is_err());
        assert!(parse_verdict("} {").is_err());
    }

    fn ctx_with(msgs: Vec<ContextMessage>) -> Context {
        Context { system: None, messages: msgs, tools: vec![], thinking: None }
    }

    fn user(t: &str) -> ContextMessage {
        ContextMessage::User { content: vec![ContentBlock::Text { text: t.into() }] }
    }

    fn call(name: &str) -> ContextMessage {
        ContextMessage::Assistant {
            content: vec![
                AssistantBlock::Thinking { text: "secret thoughts".into() },
                AssistantBlock::ToolCall {
                    call: ToolCallBlock { id: "1".into(), name: name.into(), arguments: serde_json::json!({"command": "cargo test"}) },
                },
            ],
        }
    }

    fn tool(t: &str) -> ContextMessage {
        ContextMessage::Tool { tool_call_id: "1".into(), content: t.into(), is_error: false, images: vec![] }
    }

    #[test]
    fn transcript_shows_work_not_thinking() {
        let c = ctx_with(vec![user("Goal: tests pass"), call("bash"), tool("test result: ok")]);
        let t = transcript(&c, 0);
        assert!(t.contains("USER: Goal: tests pass"));
        assert!(t.contains("[tool_call bash("));
        assert!(t.contains("TOOL: test result: ok"));
        assert!(!t.contains("secret thoughts"));
        assert!(!t.contains("omitted"));
    }

    #[test]
    fn transcript_keeps_the_tail_and_the_goal_message() {
        let mut msgs = vec![user("old chatter"), user("Goal: the special constraint")];
        for i in 0..200 {
            msgs.push(user(&format!("filler {i} {}", "y".repeat(1000))));
        }
        msgs.push(tool(&format!("{}FINAL SUMMARY", "z".repeat(10_000))));
        let t = transcript(&ctx_with(msgs), 1);
        assert!(t.len() < TRANSCRIPT_BUDGET + 10_000, "{}", t.len());
        assert!(t.starts_with("USER: Goal: the special constraint"));
        assert!(!t.contains("old chatter"));
        assert!(t.contains("filler 199"));
        assert!(!t.contains("filler 0 "));
        // A long tool result keeps its end.
        assert!(t.contains("FINAL SUMMARY"));
        assert!(t.contains("chars omitted"));
    }

    #[test]
    fn a_turn_that_was_refused_a_question_is_blocked_on_the_user() {
        let c = ctx_with(vec![user("Goal: c"), call("read"), tool("some file")]);
        assert_eq!(blocked_on_user(&c, 0), None, "no refusal: not blocked");
        // The refusal is a tool result; the last assistant text says what
        // the turn needs, and the pause note repeats it.
        let refusal = format!("ask_user: {}", crate::tool::ask_user::UNATTENDED_MESSAGE);
        let c = ctx_with(vec![
            user("Goal: c"),
            call("read"),
            ContextMessage::Tool {
                tool_call_id: "1".into(),
                content: refusal,
                is_error: true,
                images: vec![],
            },
            ContextMessage::Assistant {
                content: vec![AssistantBlock::Text {
                    text: "I need you to choose which database to use.\nNothing else is left.".into(),
                }],
            },
        ]);
        let what = blocked_on_user(&c, 0).expect("refused question is a blocker");
        assert!(what.contains("which database"), "{what}");
        assert!(!what.contains('\n'), "one line for the pause note: {what}");
        // A refusal from before the goal started does not count.
        assert_eq!(blocked_on_user(&c, 3), None);
        // Nothing said yet: nothing to report.
        let c = ctx_with(vec![user("Goal: c"), ContextMessage::Tool {
            tool_call_id: "1".into(),
            content: crate::tool::ask_user::UNATTENDED_MESSAGE.into(),
            is_error: true,
            images: vec![],
        }]);
        assert_eq!(blocked_on_user(&c, 0), None);
    }

    #[test]
    fn counts_tool_calls_since_a_point() {
        let c = ctx_with(vec![call("bash"), user("x"), call("read"), call("edit")]);
        assert_eq!(tool_calls_since(&c, 0), 3);
        assert_eq!(tool_calls_since(&c, 1), 2);
        assert_eq!(tool_calls_since(&c, 4), 0);
    }

    #[test]
    fn error_classes() {
        assert_eq!(classify_error("API error 401: invalid api key"), ErrorKind::Fatal);
        assert_eq!(classify_error("model_not_found"), ErrorKind::Fatal);
        assert_eq!(classify_error("context_length_exceeded"), ErrorKind::Fatal);
        assert_eq!(classify_error("HTTP 429 Too Many Requests"), ErrorKind::Pause);
        assert_eq!(classify_error("error sending request: connection reset"), ErrorKind::Transient);
        assert_eq!(classify_error("the response stream was closed after 300s"), ErrorKind::Transient);
        assert_eq!(retry_delay(1), Duration::from_secs(30));
        assert_eq!(retry_delay(2), Duration::from_secs(60));
        assert_eq!(retry_delay(3), Duration::from_secs(120));
    }

    #[test]
    fn prompts_carry_the_condition() {
        assert!(kickoff_prompt("C1").contains("Goal: C1"));
        let p = continue_prompt("C2", "R");
        assert!(p.contains("C2") && p.contains("R"));
        assert!(evaluator_request("C3", "T").contains("<goal>\nC3\n</goal>"));
    }

    #[test]
    fn spent_counts_turns_and_evaluator() {
        let mut g = Goal::new("c".into(), 100, 1);
        g.eval_tokens = 5;
        assert_eq!(g.spent(150), 55);
        g.paused = Some("x".into());
        g.no_progress = 2;
        g.resume_on_user_prompt();
        assert!(g.paused.is_none());
        assert_eq!(g.no_progress, 0);
    }

    #[test]
    fn durations() {
        assert_eq!(format_duration(Duration::from_secs(5)), "5s");
        assert_eq!(format_duration(Duration::from_secs(125)), "2m05s");
        assert_eq!(format_duration(Duration::from_secs(3725)), "1h02m");
    }

    // ── the preflight alignment agreement ───────────────────────────

    fn sample_agreement() -> Agreement {
        Agreement {
            outcome: "make the build fast".into(),
            out_of_scope: vec!["commits and pushes".into()],
            assumptions: vec!["tests may be updated".into()],
            criteria: vec![
                Criterion { requirement: "make the build fast".into(), evidence: "`cargo build` under 10s".into() },
                Criterion { requirement: "nothing broken".into(), evidence: "`cargo test`: 0 failed".into() },
            ],
            confirmed: true,
        }
    }

    #[test]
    fn the_same_criteria_reach_the_model_and_the_evaluator() {
        let a = sample_agreement();
        assert!(a.is_complete());
        for text in [
            kickoff_prompt_with("make the build fast", Some(&a)),
            continue_prompt_with("make the build fast", "still slow", Some(&a)),
            evaluator_request_with("make the build fast", Some(&a), "TRANSCRIPT"),
        ] {
            for c in &a.criteria {
                assert!(text.contains(&c.requirement), "missing requirement in {text}");
                assert!(text.contains(&c.evidence), "missing evidence in {text}");
            }
            assert!(text.contains("commits and pushes"), "out of scope must ride along: {text}");
        }
        let eval = evaluator_request_with("c", Some(&a), "T");
        assert!(eval.contains("<acceptance_criteria>") && eval.contains("</acceptance_criteria>"));
        assert!(eval.contains("T"));
        // No agreement: the old prompt shape, with no empty sections.
        assert!(!kickoff_prompt("c").contains("Goal agreement"));
        assert!(!evaluator_request("c", "T").contains("acceptance_criteria"));
    }

    #[test]
    fn an_incomplete_agreement_is_never_used() {
        let mut a = sample_agreement();
        a.criteria.clear();
        assert!(!a.is_complete());
        assert!(!kickoff_prompt_with("c", Some(&a)).contains("Goal agreement"));
        a.criteria.push(Criterion { requirement: "x".into(), evidence: "  ".into() });
        assert!(!a.is_complete());
    }

    #[test]
    fn questions_ask_only_what_the_condition_leaves_open() {
        // A named check settles "what proves it"; a named file settles
        // "how far".
        let no_scout = Scout::default();
        let qs = questions("fix the flaky retry test in src/provider/retry.rs", &no_scout, None);
        let ids: Vec<&str> = qs.iter().map(|q| q.id.as_str()).collect();
        assert_eq!(ids, vec!["check", "constraints"], "the area is named, the check is not: {ids:?}");
        let ids: Vec<String> = questions("make `cargo test provider::retry` pass for src/provider/retry.rs", &no_scout, None)
            .iter()
            .map(|q| q.id.clone())
            .collect();
        assert_eq!(ids, vec!["constraints"], "both settled: only the rules remain");
        // Nothing settled: the check is asked (with the scouting fact as
        // the recommendation) and the scope is asked.
        let scouted = Scout::facts_only(vec!["Rust project `nanopi`: `cargo test`, `cargo build`".to_string()]);
        let qs = questions("make the build fast", &scouted, None);
        let ids: Vec<&str> = qs.iter().map(|q| q.id.as_str()).collect();
        assert_eq!(ids, vec!["check", "scope", "constraints"]);
        assert_eq!(qs[0].recommended, vec!["tests"]);
        assert!(qs[0].allow_other);
        assert!(qs[2].multi_select);
        // Round two marks what was answered before.
        let mut prior = Answers::new();
        prior.insert("scope".into(), ask_user::Answer { selected: vec!["thorough".into()], other: None });
        let again = questions("make the build fast", &scouted, Some(&prior));
        assert_eq!(again[1].recommended, vec!["thorough"]);
        assert!(named_check("all cargo test cases pass").is_some());
        assert!(named_check("fix `cargo test --lib`").is_some());
        assert!(named_check("make it nicer").is_none());
        assert!(names_an_area("update docs/design/x.md"));
        assert!(!names_an_area("make the build fast"));
    }

    #[test]
    fn answers_become_criteria_with_evidence_and_limits() {
        let mut a = Answers::new();
        a.insert("check".into(), ask_user::Answer { selected: vec!["tests".into()], other: None });
        a.insert("scope".into(), ask_user::Answer { selected: vec!["minimal".into()], other: None });
        a.insert(
            "constraints".into(),
            ask_user::Answer { selected: vec!["no-commit".into(), "keep-green".into()], other: None },
        );
        let ag = agreement_from("make the build fast", &Scout::default(), &a);
        assert!(ag.is_complete());
        assert!(ag.confirmed);
        assert_eq!(ag.outcome, "make the build fast");
        assert!(ag.criteria[0].evidence.contains("test result"), "{:?}", ag.criteria);
        assert!(ag.out_of_scope.iter().any(|s| s.contains("commits")));
        assert!(ag.out_of_scope.iter().any(|s| s.contains("refactors")));
        assert!(ag.assumptions.iter().any(|s| s.contains("transcript")));
        // Free text anywhere is kept, and never silently dropped.
        let mut a = Answers::new();
        a.insert("check".into(), ask_user::Answer { selected: vec![], other: Some("the API returns under 50ms".into()) });
        a.insert("constraints".into(), ask_user::Answer { selected: vec![], other: Some("keep the public API".into()) });
        let ag = agreement_from("make it fast", &Scout::default(), &a);
        assert!(ag.criteria[0].evidence.contains("under 50ms"));
        assert!(ag.assumptions.iter().any(|s| s.contains("keep the public API")));
        // The confirmation question may start the goal, and only it.
        let q = confirm_question(&ag);
        assert_eq!(q.id, "confirm");
        let ids: Vec<&str> = q.options.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, vec!["start", "adjust", "cancel"]);
        assert_eq!(q.recommended, vec!["start"]);
        assert!(!q.allow_other);
        assert!(q.options[0].preview.as_deref().unwrap().contains("evidence:"));
        // What the overlay will draw: the questions must pass the same
        // validation as a model's arguments.
        for q in questions("make it nicer", &Scout::default(), None).iter().chain([confirm_question(&ag)].iter()) {
            ask_user::parse_questions(&serde_json::json!({"questions": [q.to_json()]})).unwrap();
        }
    }

    #[test]
    fn a_headless_agreement_is_derived_complete_and_marked_assumed() {
        let facts = vec!["Rust project `nanopi`: `cargo test`, `cargo build`".to_string()];
        let a = implicit_agreement("make the build fast", &facts, None);
        assert!(a.is_complete());
        assert!(!a.confirmed);
        assert!(a.lines().join("\n").contains("derived from the condition"));
        assert!(a.criteria.len() >= 2, "{:?}", a.criteria);
        let supplied = parse_criteria("# what counts\nfast => `cargo build` under 10s\n\n").unwrap();
        let a = implicit_agreement("make the build fast", &facts, Some(supplied));
        assert_eq!(a.criteria.len(), 1);
        assert_eq!(a.criteria[0].evidence, "`cargo build` under 10s");
        assert!(parse_criteria("no arrow here").unwrap_err().contains("requirement => evidence"));
        assert!(parse_criteria(" => ev").unwrap_err().contains("empty side"));
    }

    #[test]
    fn strict_mode_refuses_to_derive_criteria() {
        let good = "fast => `cargo build` under 10s";
        // Off (unset, empty, falsy words): behaviour is exactly as before.
        for off in [None, Some(""), Some("  "), Some("0"), Some("false"), Some("No"), Some("OFF")] {
            assert!(!require_criteria_enabled(off), "{off:?}");
            assert_eq!(headless_criteria(None, off), Ok(None), "{off:?} + no criteria derives as before");
            assert_eq!(headless_criteria(Some("  \n"), off), Ok(None));
            assert_eq!(headless_criteria(Some(good), off).unwrap().unwrap().len(), 1);
            assert!(headless_criteria(Some("no arrow"), off).unwrap_err().contains("requirement => evidence"));
        }
        // On: refused without criteria, including comment-only ones.
        for on in ["1", "true", "yes", "on", "anything"] {
            let on = Some(on);
            assert!(require_criteria_enabled(on));
            for none in [None, Some(""), Some("   "), Some("# just a comment\n\n")] {
                let e = headless_criteria(none, on).unwrap_err();
                assert!(e.contains("NANOPI_GOAL_REQUIRE_CRITERIA") && e.contains("NANOPI_GOAL_CRITERIA"), "{e}");
            }
            // Supplied criteria pass through unchanged; a malformed line still errors as before.
            assert_eq!(headless_criteria(Some(good), on).unwrap().unwrap().len(), 1);
            assert!(headless_criteria(Some("no arrow"), on).unwrap_err().contains("requirement => evidence"));
        }
    }

    #[test]
    fn scouting_reads_a_cargo_project_without_a_shell() {
        let dir = std::env::temp_dir().join(format!("nanopi-scout-{}-{}", std::process::id(), Instant::now().elapsed().as_nanos()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/feat/x\n").unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n").unwrap();
        let facts = scout(&dir);
        let text = facts.join("\n");
        assert!(text.contains("feat/x"), "{text}");
        assert!(text.contains("`demo`"), "{text}");
        assert!(text.contains("cargo test"), "{text}");
        assert!(facts.len() <= 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn conversation_scouting_settles_what_it_already_names() {
        // A conversation that names a check and a file: neither is asked
        // about, and the check is what the evidence will demand.
        let c = ctx_with(vec![
            user("please fix the retry test"),
            ContextMessage::Assistant {
                content: vec![AssistantBlock::Text {
                    text: "I will run `cargo test provider::retry` and then look at src/provider/retry.rs".into(),
                }],
            },
        ]);
        let scouted = scout_conversation(&c, 12);
        assert_eq!(scouted.check.as_deref(), Some("cargo test"));
        assert_eq!(scouted.area.as_deref(), Some("src/provider/retry.rs"));
        let shown = scouted.facts.join("\n");
        assert!(shown.contains("already names the check `cargo test`"), "{shown}");
        assert!(shown.contains("works on `src/provider/retry.rs`"), "{shown}");
        let ids: Vec<String> = questions("make the retry test pass", &scouted, None)
            .iter()
            .map(|q| q.id.clone())
            .collect();
        assert_eq!(ids, vec!["constraints"], "both settled by the conversation: {ids:?}");
        // The agreement's evidence comes from the conversation's check,
        // not a vague "output that shows".
        let ag = agreement_from("make the retry test pass", &scouted, &Answers::new());
        assert!(ag.criteria[0].evidence.contains("`cargo test`"), "{:?}", ag.criteria);

        // A conversation that settles nothing adds context, and still
        // leaves the questions open.
        let c = ctx_with(vec![user("hi, can you make the build faster?")]);
        let scouted = scout_conversation(&c, 12);
        assert!(scouted.check.is_none() && scouted.area.is_none());
        assert!(scouted.facts[0].starts_with("recent context: hi, can you"), "{:?}", scouted.facts);
        assert_eq!(questions("make the build fast", &scouted, None).len(), 3);
        // Only the recent turns are read.
        let c = ctx_with(vec![user("`cargo clippy` matters here"), user("something else entirely")]);
        assert!(scout_conversation(&c, 1).check.is_none());
        assert_eq!(scout_conversation(&c, 2).check.as_deref(), Some("cargo clippy"));
        // Nothing said at all: nothing claimed.
        let c = ctx_with(vec![]);
        assert_eq!(scout_conversation(&c, 12), Scout::default());
    }

    #[tokio::test]
    async fn the_interview_shows_repository_and_conversation_scouting() {
        let (tool, mut rx) = ask_user::channel();
        let (tx, mut events) = mpsc::unbounded_channel();
        let conversation = Scout {
            facts: vec!["the conversation already names the check `cargo test`".into()],
            check: Some("cargo test".into()),
            area: None,
        };
        let task = tokio::spawn(run_interview(
            tool,
            "make the build fast".into(),
            std::path::PathBuf::from("/tmp"),
            conversation,
            tx,
        ));
        while let Some(req) = rx.recv().await {
            let mut m = BTreeMap::new();
            for q in &req.questions {
                let sel = if q.recommended.is_empty() { vec![q.options[0].id.clone()] } else { q.recommended.clone() };
                m.insert(q.id.clone(), ask_user::Answer { selected: sel, other: None });
            }
            // What was asked: with the check settled by the conversation,
            // the "Proof" question must not appear.
            if req.questions.iter().all(|q| q.id != "confirm") {
                assert!(req.questions.iter().all(|q| q.id != "check"), "settled checks are not re-asked");
            }
            req.answer(ask_user::AskUserReply::Answered(m));
        }
        task.await.unwrap();
        let mut lines = Vec::new();
        while let Ok(ev) = events.try_recv() {
            if let InterviewEvent::Lines(ls) = ev {
                lines.extend(ls);
            }
        }
        let shown = lines.join("\n");
        assert!(shown.contains("aligning the goal"), "{shown}");
        assert!(shown.contains("the conversation already names the check `cargo test`"), "{shown}");
        assert!(shown.contains("working directory: /tmp"), "repository scouting too: {shown}");
    }

    #[tokio::test]
    async fn the_interview_confirms_only_after_an_explicit_start() {
        let (tool, mut rx) = ask_user::channel();
        let (tx, mut events) = mpsc::unbounded_channel();
        let cwd = std::path::PathBuf::from("/tmp");
        let task = tokio::spawn(run_interview(tool, "make the build fast".into(), cwd, Scout::default(), tx));
        let mut confirms = 0;
        while let Some(req) = rx.recv().await {
            if req.questions.iter().any(|q| q.id == "confirm") {
                confirms += 1;
                let pick = if confirms == 1 { "adjust" } else { "start" };
                req.answer(ask_user::AskUserReply::Answered(BTreeMap::from([(
                    "confirm".into(),
                    ask_user::Answer { selected: vec![pick.into()], other: None },
                )])));
            } else {
                let mut m = BTreeMap::new();
                for q in &req.questions {
                    let sel = if q.recommended.is_empty() { vec![q.options[0].id.clone()] } else { q.recommended.clone() };
                    m.insert(q.id.clone(), ask_user::Answer { selected: sel, other: None });
                }
                req.answer(ask_user::AskUserReply::Answered(m));
            }
        }
        task.await.unwrap();
        assert_eq!(confirms, 2, "an 'adjust' round must come back to the questions and the confirmation");
        let mut lines = Vec::new();
        let mut outcome = None;
        while let Ok(ev) = events.try_recv() {
            match ev {
                InterviewEvent::Lines(ls) => lines.extend(ls),
                InterviewEvent::Done(o) => outcome = Some(o),
            }
        }
        let Some(InterviewOutcome::Confirmed(a)) = outcome else { panic!("expected a confirmed agreement, got {outcome:?}") };
        assert!(a.confirmed && a.is_complete());
        let shown = lines.join("\n");
        assert!(shown.contains("aligning the goal"), "{shown}");
        assert!(shown.contains("evidence:"), "{shown}");
        assert!(shown.contains("confirmed by you"), "{shown}");
    }

    #[tokio::test]
    async fn cancelling_the_interview_starts_nothing() {
        let (tool, mut rx) = ask_user::channel();
        let (tx, mut events) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_interview(tool, "make the build fast".into(), std::path::PathBuf::from("/tmp"), Scout::default(), tx));
        let req = rx.recv().await.unwrap();
        req.answer(ask_user::AskUserReply::Cancelled);
        task.await.unwrap();
        let mut outcome = None;
        while let Ok(ev) = events.try_recv() {
            if let InterviewEvent::Done(o) = ev {
                outcome = Some(o);
            }
        }
        match outcome {
            Some(InterviewOutcome::Cancelled(why)) => assert!(why.contains("cancelled"), "{why}"),
            other => panic!("expected a cancellation, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_unattended_interview_reports_unavailable_instead_of_waiting() {
        let (tool, mut rx) = ask_user::channel();
        tool.set_unattended(true);
        let (tx, mut events) = mpsc::unbounded_channel();
        run_interview(tool, "make the build fast".into(), std::path::PathBuf::from("/tmp"), Scout::default(), tx).await;
        assert!(rx.try_recv().is_err(), "nothing may reach the UI");
        let mut outcome = None;
        while let Ok(ev) = events.try_recv() {
            if let InterviewEvent::Done(o) = ev {
                outcome = Some(o);
            }
        }
        assert!(matches!(outcome, Some(InterviewOutcome::Unavailable(_))), "{outcome:?}");
    }

    #[test]
    fn an_agreement_survives_serde() {
        let a = sample_agreement();
        let json = serde_json::to_string(&a).unwrap();
        assert_eq!(serde_json::from_str::<Agreement>(&json).unwrap(), a);
        // Old agreements (before a field existed) still load.
        let old: Agreement = serde_json::from_str(r#"{"outcome":"x"}"#).unwrap();
        assert_eq!(old.outcome, "x");
        assert!(old.criteria.is_empty() && !old.confirmed);
    }

    /// A provider that answers with a fixed reply.
    struct Canned(&'static str);

    #[async_trait::async_trait]
    impl Provider for Canned {
        fn id(&self) -> &'static str {
            "canned"
        }
        async fn stream_turn(&self, _ctx: &Context, tx: mpsc::Sender<AgentEvent>) -> Result<Usage, String> {
            let _ = tx.send(AgentEvent::TextDelta { content_index: 0, text: self.0.into() }).await;
            let usage = Usage { input_tokens: 7, output_tokens: 3, ..Usage::default() };
            let _ = tx
                .send(AgentEvent::Done { finish_reason: crate::event::FinishReason::Stop, usage: usage.clone() })
                .await;
            Ok(usage)
        }
    }

    #[tokio::test]
    async fn evaluate_end_to_end_with_a_canned_provider() {
        let (e, u) = evaluate(&Canned(r#"{"verdict":"met","reason":"ok"}"#), "c", "t").await.unwrap();
        assert_eq!(e.verdict, Verdict::Met);
        assert_eq!(u.input_tokens + u.output_tokens, 10);
        assert!(evaluate(&Canned("no idea"), "c", "t").await.is_err());
    }
}
