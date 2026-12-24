//! The Agent turn loop — the heart of nanopi.
//!
//! See `docs/v0.5-research.md` §2 for the state machine. v0.5 executes
//! tool calls sequentially (one tool at a time, in LLM-returned order).
//! v0.6 will add parallel tool execution (Pi parity).

use std::path::{Path, PathBuf};

use futures_util::future::join_all;
use serde_json::Value;
use thiserror::Error;
use tokio::sync::mpsc;

use crate::agent::context::Context;
use crate::agent::hook::{
    event_payload_json, run_hooks, run_session_hooks, HookConfig, HookEvent, HookOutcome,
};
use crate::agent::permission::PermissionGate;
use crate::event::{AgentEvent, FinishReason, SteerMessage, ToolCall, Usage};
use crate::mode::worker_pause::{resume_prompt, WorkerPause};
use crate::provider::openai::OpenAiProvider;
use crate::session::{self, SessionEntry};

/// Provider trait — abstracts the LLM backend so tests can inject fakes
/// without HTTP. `OpenAiProvider` implements it; v0.6 will add
/// `AnthropicProvider`.
#[async_trait::async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> &'static str;

    /// `Ok(None)` guarantees no request was sent. An error after opting
    /// in must not be retried by the caller. Wrappers must enforce all
    /// their normal request checks before delegating; default to no send.
    async fn stream_prefix_append(
        &self,
        _base: &Context,
        _instruction: &str,
        _tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Option<Usage>, String> {
        Ok(None)
    }

    async fn stream_turn(
        &self,
        ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String>;
}
use crate::tool::{ToolContext, ToolRegistry};
use crate::util::{time, uuid};

// `session.rs` is mounted as `session_impl`: a child module named `session`
// would collide with the `crate::session` import above.
mod compact;
pub(crate) mod compact_gate;
mod iterate;
mod prompt;
#[path = "loop_/session.rs"]
mod session_impl;
pub(crate) use session_impl::transcript_needs;
mod stream;
mod tools;
mod turn;

use self::stream::stream_one_round;
#[cfg(test)]
use self::tools::group_batch;
pub(crate) use self::tools::{
    run_one_tool, ToolCallOrigin, ToolCallOutcome, PLUGIN_BLOCKED_PREFIX,
};

/// Turn number of the `run_turn` currently running in this process, for the
/// provider adapters' timeline hooks (`0` when none). Only a worker writes
/// timeline lines at all, and a worker runs one turn at a time, so a plain
/// atomic is enough to carry the turn into `stream_turn` without widening the
/// `Provider` trait (design §5.2 shows `receiving req 18 (turn 9)`).
static TIMELINE_TURN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The timeline turn number in flight, or `0`.
pub(crate) fn timeline_turn() -> u32 {
    TIMELINE_TURN.load(std::sync::atomic::Ordering::Relaxed)
}

/// The provider request (`req`) whose response carried the tool batch now
/// executing (`0` = unknown). Set from [`worker_timeline::take_completed_request`]
/// right after the round that produced the calls and cleared after the
/// batch, so a tool span can name its request instead of a reader matching
/// them up by time. Same one-turn-at-a-time reasoning as `TIMELINE_TURN`.
///
/// [`worker_timeline::take_completed_request`]: crate::agent::worker_timeline::take_completed_request
static TIMELINE_BATCH_REQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("provider error: {0}")]
    Provider(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("session error: {0}")]
    Session(String),
    /// The context does not fit the target model's window and compaction
    /// cannot help. The caller refuses the turn — no request is sent.
    #[error("context ({chars} estimated characters) exceeds {model}'s token window ({window:?})")]
    OverWindow {
        model: String,
        chars: usize,
        window: Option<u32>,
    },
}

impl From<session::SessionError> for AgentError {
    fn from(e: session::SessionError) -> Self {
        AgentError::Session(e.to_string())
    }
}

/// One decision shared by the event collector and the TUI. A queued
/// provider event is not a commitment until the collector claims it.
#[derive(Debug, Clone, Default)]
pub(crate) struct ChatCommit {
    state: std::sync::Arc<std::sync::atomic::AtomicU8>,
    /// When the user sent the prompt (ISO-8601 UTC): the session entry
    /// and the TUI echo both use it, however late the first reply is.
    sent_at: Option<String>,
}

/// A prompt and when it was sent; `None` means "when it is recorded".
#[derive(Clone, Copy)]
struct Prompt<'a> {
    text: &'a str,
    sent_at: Option<&'a str>,
    /// Stored as the user entry's `origin`.
    origin: Option<&'static str>,
}

impl ChatCommit {
    const PENDING: u8 = 0;
    const COMMITTED: u8 = 1;
    const WITHDRAWN: u8 = 2;

    pub(crate) fn new(sent_at: String) -> Self {
        Self {
            sent_at: Some(sent_at),
            ..Self::default()
        }
    }

    pub(crate) fn sent_at(&self) -> Option<&str> {
        self.sent_at.as_deref()
    }

    fn claim(&self, state: u8) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        self.state
            .compare_exchange(Self::PENDING, state, Relaxed, Relaxed)
            .is_ok()
    }

    pub(crate) fn withdraw(&self) -> bool {
        self.claim(Self::WITHDRAWN)
    }

    fn committed(&self) -> bool {
        self.state.load(std::sync::atomic::Ordering::Relaxed) == Self::COMMITTED
    }

    fn withdrawn(&self) -> bool {
        self.state.load(std::sync::atomic::Ordering::Relaxed) == Self::WITHDRAWN
    }
}

struct ChatSubmission {
    gate: ChatCommit,
    path: PathBuf,
    entry: SessionEntry,
    skill: Option<(AgentEvent, SessionEntry)>,
}

/// Hook configuration for an Agent.
#[derive(Debug, Clone, Default)]
pub struct HooksConfig {
    pub tool_execution_start: Vec<HookConfig>,
    pub tool_execution_end: Vec<HookConfig>,
    pub input: Vec<HookConfig>,
    pub session_start: Vec<HookConfig>,
    pub session_shutdown: Vec<HookConfig>,
    /// NEW v0.11.0 lifecycle hooks (see docs/pi-vs-nanopi.md §4.3).
    /// BeforeAgentStart is the only new variant that supports Block /
    /// Transform; the other three are advisory only.
    pub before_agent_start: Vec<HookConfig>,
    pub turn_start: Vec<HookConfig>,
    pub turn_end: Vec<HookConfig>,
    pub message_end: Vec<HookConfig>,
    /// v0.11.0: compaction lifecycle hooks (mirrors Pi's
    /// `session_before_compact` / `session_compact`).
    pub session_before_compact: Vec<HookConfig>,
    pub session_compact: Vec<HookConfig>,
}

/// What to tell the user when a reply ends at the output-token limit.
pub(crate) fn output_limit_note(no_answer: bool) -> String {
    format!(
        "[the model hit its output-token limit (finish_reason = length){} — \
         the reply is incomplete. Say \"continue\" to resume]",
        if no_answer {
            " before writing any answer"
        } else {
            ""
        }
    )
}

/// Per-turn loop limits. `max_turns` caps LLM iterations within one
/// `run_turn` (default 50); `token_budget` caps cumulative
/// input+output tokens for the turn (default unlimited).
#[derive(Debug, Clone)]
pub struct TurnLimits {
    pub max_turns: u32,
    pub token_budget: Option<u64>,
    last_limit_hit: Option<&'static str>,
    /// When set, `max_turns` / `token_budget` bound the whole run
    /// (every `run_turn` call combined) instead of each call (CR-01).
    run_scoped: bool,
    /// Tokens used so far across `run_turn` calls (run-scoped mode).
    run_tokens: u64,
    /// LLM iterations used so far across `run_turn` calls (run-scoped mode).
    run_turns: u32,
}

impl Default for TurnLimits {
    fn default() -> Self {
        Self {
            max_turns: 50,
            token_budget: None,
            last_limit_hit: None,
            run_scoped: false,
            run_tokens: 0,
            run_turns: 0,
        }
    }
}

/// The agent — owns context, provider, tool registry, session, permissions.
pub struct Agent {
    pub context: Context,
    pub provider: Box<dyn Provider>,
    pub registry: ToolRegistry,
    pub session_path: PathBuf,
    /// Session identifier from the header. Free-form String, not a
    /// `Uuid`, because `--session-id` lets callers pick their own.
    pub session_id: String,
    pub cwd: PathBuf,
    pub permission: PermissionGate,
    pub hooks: HooksConfig,
    /// The model id string, cached here so status-line renderers can
    /// read it without going through the Provider trait (which has
    /// no `model()` method today).
    pub model: String,
    /// Base URL + api key stashed so slash-command handlers (`/model`)
    /// can rebuild `provider` with a different model without needing
    /// to plumb config through every callsite. Not sensitive — same
    /// values the user already put in config.toml or env vars.
    pub base_url: String,
    pub api_key: String,
    /// Cumulative provider usage since this Agent was built or loaded.
    /// Usage is not persisted in session JSONL, so both fresh and resumed
    /// agents start at zero regardless of the size of the replayed context.
    pub usage_total: Usage,
    /// The same per-request usage split by main endpoint (account/model),
    /// for the footer and `/usage`. Hosts select the endpoint; this never
    /// replaces `usage_total` for budgets, goals or reports.
    pub main_usage: crate::event::MainUsageLedger,
    /// Per-turn safety limits (turn cap, token budget) and the reason
    /// the last turn stopped on one, if it did.
    pub limits: TurnLimits,
    /// Turn counter, incremented at the start of every `run_turn`.
    pub turn_count: u32,
    /// Skills loaded at Agent build time (via `Agent::build_fresh` or
    /// `Agent::hydrate_resumed`). Consulted by `/skill:name` expansion
    /// in `run_turn`. Empty when discovery is disabled and no --skill
    /// paths were passed.
    pub skills: Vec<crate::resources::Skill>,
    /// v0.11.0: messages waiting to become their own turn. The TUI's
    /// turn-completed handler pops the front and auto-starts a turn
    /// with it (Pi's `getFollowUpMessages()` semantic).
    ///
    /// A queue rather than one slot: a `SteerMessage::FollowUp` can
    /// arrive more than once per turn, and cancelling a turn converts
    /// every still-pending steer into a follow-up at once. Keeping only
    /// the first silently dropped the rest.
    pub pending_follow_ups: std::collections::VecDeque<String>,
    /// v0.11.0: tool execution mode (parallel by default; user can
    /// configure sequential via `tool_exec_mode` in config.toml).
    /// Set at build time and reused on every turn.
    pub tool_exec_mode: crate::config::ToolExecMode,
    /// v0.12: per-tool `executionMode` overrides from
    /// `[tool_exec_overrides]`. Outranks the tool's own
    /// `Tool::execution_mode` in both directions, so a user who wants
    /// concurrent `bash` back can have it. Empty by default, in which
    /// case every tool's own declaration stands.
    pub tool_exec_overrides: std::collections::BTreeMap<String, crate::tool::ExecutionMode>,
    /// v0.11.0: slash commands registered by WASM plugins, already
    /// filtered for collisions. Held here for the same reason `skills`
    /// is: the TUI snapshots it after every rebuild rather than
    /// reaching into the plugin layer, which keeps `mode::tui` free of
    /// any `cfg(feature = "wasm")`. Empty in a build without the
    /// feature, and in print mode, which has no command palette.
    pub plugin_commands: Vec<crate::command::PluginCommand>,
    /// What each loaded plugin was granted, pre-rendered at load for
    /// `/tools`. Non-gated for the same reason as `plugin_commands`:
    /// the TUI reads it and must compile without the `wasm` feature,
    /// where it simply stays empty.
    pub plugin_grants: Vec<crate::plugin_grants::PluginGrants>,
    /// Lifecycle-event subscribers registered by WASM plugins — the
    /// granted ∩ requested intersection computed at load time. Held
    /// here for the same non-gated reason as `plugin_commands`: keeps
    /// `mode::tui` free of `cfg(feature = "wasm")`. Empty in a build
    /// without the feature.
    pub event_subscribers: crate::subscriber::EventSubscribers,
    /// When true, AGENTS.md / CLAUDE.md discovery is skipped entirely
    /// (CLI `--no-context-files` / `-nc`). Stashed here so `/reload` can
    /// rebuild the system prompt with the same policy. Mirrors PI's
    /// `noContextFiles`.
    pub no_context_files: bool,
    /// The `--system-prompt` / `--append-system-prompt` policy, stored
    /// UNRESOLVED (not the resolved text). `/reload` and the TUI's
    /// `/new`, `/fork`, `/model`, `/resume` rebuilds recompose the
    /// system prompt via `compose_system_prompt`, and reusing this same
    /// policy — rather than caching resolved text — is what lets
    /// `/reload` re-read an edited `SYSTEM.md` from disk, which is the
    /// whole point of `/reload`.
    pub prompt_overrides: crate::agent::prompt_override::PromptOverrides,
    /// v0.12: exactly what `compose_system_prompt` returned, held apart
    /// from `context.system`.
    ///
    /// `context.system` is a DERIVED value — this base plus
    /// `plugin_context::render_blocks()` — and nothing ever appends to
    /// it. That is the whole design, and the alternatives are both
    /// worse:
    ///
    /// Injecting inside `compose_system_prompt` captures nothing. It
    /// runs ONCE, at Agent construction; a plugin calls
    /// `host-set-context` LATER, while handling an event, when no
    /// plugin has contributed yet.
    ///
    /// Appending to `context.system` per turn stacks — turn ten would
    /// carry ten copies — and re-deriving the base by stripping the
    /// suffix back off is rejected outright: it breaks the moment a
    /// plugin's own text happens to contain the header, which makes
    /// correctness depend on a string search over attacker-controlled
    /// text. Keeping the base in its own field costs one `String` and
    /// removes the question.
    ///
    /// `compose_system_prompt` is deliberately NOT re-run per turn: it
    /// reads AGENTS.md / CLAUDE.md and the skills tree from disk, which
    /// is real I/O on the critical path of a tool whose whole point is
    /// running on constrained hardware. The per-turn cost here is one
    /// string concatenation and one lock over a small map.
    pub system_base: Option<String>,
    /// Unified compaction-eligibility state (ISSUE #3): one check per
    /// session version, before the first ordinary model request. Seeded
    /// by `hydrate_resumed` for `--continue`, armed by the TUI's real
    /// orchestrator model switch.
    pub compact_gate: crate::agent::loop_::compact_gate::CompactGate,
    /// Session work personality (`/personality`, todo-0.19.1 #7).
    /// `None` = unset: no strategy section in the prompt, no brief
    /// paragraph, no footer field — the pre-#7 behavior byte for byte.
    /// Set at build time from the session (resumed) or the user's
    /// choice (`/personality`); persisted via `PersonalityChange`.
    pub personality: Option<crate::personality::Personality>,
}

/// Give every replayed tool call a result, synthesizing one where the
/// session has none.
///
/// The session records a `tool_call` entry BEFORE running the tool
/// (`execute_one_call`), which is the right order — for `bash` the
/// record of what was about to run is worth more than the result, since
/// the side effects may have happened either way. But it leaves a
/// window: lose the process while a long command runs (Ctrl-C twice, a
/// closed terminal, OOM, a laptop lid) and the file ends with a
/// `tool_call` and no `tool_result`.
///
/// Replayed verbatim that becomes an assistant message carrying a
/// `tool_use` block with nothing answering it, which both wire
/// protocols reject. The session was then **permanently unresumable**:
/// every `--continue` and `/resume` failed with a provider 400 that
/// names none of this. And it happened at the likeliest possible
/// moment, since interrupting a long command is exactly when people
/// press Ctrl-C.
///
/// So synthesize a result that says the outcome is unknown, rather than
/// inventing a plausible one or dropping the call. PI states the same
/// rule as an invariant — "unsafe synthetic results explicitly state
/// that captured output is incomplete and the external outcome is
/// unknown" (`pi/packages/agent/docs/tool-durability.md`, invariant 9).
/// Claiming the command failed would be a lie in the case that matters
/// most: it may well have finished.
fn repair_orphaned_tool_calls(context: &mut Context) {
    use crate::agent::context::{AssistantBlock, ContextMessage};

    // Every id that already has an answer, anywhere in the context.
    // Answers sit in their own `Tool` messages, so a scan is simpler
    // and more robust than pairing by position.
    let answered: std::collections::HashSet<String> = context
        .messages
        .iter()
        .filter_map(|m| match m {
            ContextMessage::Tool { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();

    // Collect insertions first: mutating while walking would
    // invalidate the indices.
    let mut insertions: Vec<(usize, Vec<ContextMessage>)> = Vec::new();
    for (idx, msg) in context.messages.iter().enumerate() {
        let ContextMessage::Assistant { content } = msg else {
            continue;
        };
        let missing: Vec<String> = content
            .iter()
            .filter_map(|b| match b {
                AssistantBlock::ToolCall { call } if !answered.contains(&call.id) => {
                    Some(call.id.clone())
                }
                _ => None,
            })
            .collect();
        if missing.is_empty() {
            continue;
        }
        let synthetic = missing
            .into_iter()
            .map(|id| ContextMessage::Tool {
                tool_call_id: id,
                content: ORPHANED_TOOL_CALL_RESULT.to_string(),
                // `is_error` true: the call did not complete as far as
                // this session can prove, and the model should not
                // treat the text below as output. It is NOT a claim
                // that the command itself failed — the text says so.
                is_error: true,
                images: Vec::new(),
            })
            .collect();
        // Immediately after its assistant message: the Anthropic wire
        // requires the results to follow the `tool_use` that asked for
        // them, with nothing in between.
        insertions.push((idx + 1, synthetic));
    }

    if insertions.is_empty() {
        return;
    }
    let repaired: usize = insertions.iter().map(|(_, v)| v.len()).sum();
    // Back to front so earlier indices stay valid.
    for (at, msgs) in insertions.into_iter().rev() {
        for (offset, m) in msgs.into_iter().enumerate() {
            context.messages.insert(at + offset, m);
        }
    }
    crate::note!(
        "nanopi: this session had {repaired} tool call(s) with no recorded \
         result — nanopi most likely exited while they were running. \
         Synthesized unknown-outcome results so the session can be \
         resumed; the model is told the outcome is unknown rather than \
         being given a made-up one."
    );
}

/// Stand-in result for a tool call the session never recorded an answer
/// for. Addressed to the model, and deliberately does not claim the
/// call failed — the whole point is that nobody knows.
const ORPHANED_TOOL_CALL_RESULT: &str = "\
nanopi exited while this tool call was running, so its result was never \
recorded. The outcome is UNKNOWN: the command may have completed, \
partially completed, or not run at all, and any side effects it has \
already had are still in place. Do not assume it failed. If the answer \
matters, verify the current state before acting — and prefer a \
read-only check over re-running anything that writes.";

/// Flag a session that stopped with a completed tool result but no
/// assistant turn after it — the process died between the tool
/// finishing and the model producing its next reply, so the last thing
/// a resumed (or exported) transcript shows is raw tool output with no
/// wrap-up, no "here's what I found", nothing. `repair_orphaned_tool_calls`
/// only catches calls that never got an answer; this catches the
/// sibling case where the answer came back fine but the turn that
/// would have read it never ran. Surfaces a visible `note!` (not just a
/// log line) so the user isn't left staring at a dead end wondering
/// what happened, and nudges the model to summarize where things stood
/// before continuing.
fn note_if_session_ended_mid_turn(context: &Context) {
    if !session_ended_mid_turn(context) {
        return;
    }
    crate::note!(
        "nanopi: this session stopped right after a tool call returned, \
         before the model replied — nanopi most likely exited mid-turn. \
         Nothing summarized what that last tool call found; ask the \
         model to pick up from there if it's unclear."
    );
}

/// True when the context's last message is a tool result with nothing
/// after it — the shape a process leaves when it dies between the tool
/// answering and the model reading that answer. Split out from
/// `note_if_session_ended_mid_turn` so tests can check the detection
/// without touching the process-wide raw-tty notice queue.
fn session_ended_mid_turn(context: &Context) -> bool {
    matches!(
        context.messages.last(),
        Some(crate::agent::context::ContextMessage::Tool { .. })
    )
}

/// What the prompt-preparation phase of a turn produced.
enum PromptPlan {
    /// Submit this prompt: the hooks rewrote it and `/skill:` expanded it.
    Submit {
        effective_msg: String,
        /// Stashed for the chat submission instead of being emitted now.
        skill: Option<(AgentEvent, SessionEntry)>,
    },
    /// The turn ends here (a hook blocked it, or the chat was withdrawn);
    /// this is the text to finish with.
    Stop(String),
}

impl Agent {
    /// Set the composed system-prompt base and re-derive
    /// `context.system` from it.
    ///
    /// The single door through which a base is written, so the two
    /// fields cannot drift. Every caller that used to assign
    /// `context.system = Some(compose_system_prompt(…))` goes through
    /// here instead.
    /// Cap LLM iterations per turn (min 1).
    pub fn set_max_turns(&mut self, n: u32) {
        self.limits.max_turns = n.max(1);
    }

    /// Cap cumulative input+output tokens per turn; `None` = unlimited.
    pub fn set_token_budget(&mut self, budget: Option<u64>) {
        self.limits.token_budget = budget;
    }

    /// Make `max_turns` / `token_budget` apply to the whole run (all
    /// `run_turn` calls combined) rather than resetting per call. Used
    /// by `-p` child runs, whose brief self-check calls `run_turn`
    /// several times under one budget.
    pub fn set_run_scoped_limits(&mut self, on: bool) {
        self.limits.run_scoped = on;
    }

    /// Which limit ended the most recent turn: `"max_turns"`,
    /// `"token_budget"`, or `None` if it ended normally.
    pub fn last_limit_hit(&self) -> Option<&'static str> {
        self.limits.last_limit_hit
    }

    pub fn set_system_base(&mut self, base: String) {
        self.system_base = Some(base);
        self.refresh_system_prompt();
    }

    /// Re-derive `context.system` as base + plugin contributions.
    ///
    /// Unconditionally compiled, no `cfg`: without the `wasm` feature
    /// `render_blocks()` returns `""` and this is a clone of the base,
    /// so a build without plugins produces a byte-identical prompt.
    /// That `""` contract is exactly what makes the `cfg` unnecessary.
    ///
    /// Assignment, never append — see the `system_base` doc comment for
    /// why the base lives in its own field.
    pub fn refresh_system_prompt(&mut self) {
        if let Some(base) = &self.system_base {
            let blocks = crate::plugin_context::render_blocks();
            self.context.system = Some(if blocks.is_empty() {
                base.clone()
            } else {
                format!("{base}{blocks}")
            });
        }
    }

    /// Publish everything `host-call-tool` needs to drive
    /// `run_one_tool` (`crate::plugin_tools`).
    ///
    /// Unconditionally compiled, no `cfg`, for the same reason
    /// `refresh_system_prompt` is: without the `wasm` feature nothing
    /// ever calls the dispatch, so installing one is a few clones and
    /// no behaviour.
    ///
    /// Called at Agent construction AND once per `run_turn`. The
    /// per-turn refresh is the load-bearing half: `session_id` and
    /// `session_path` change under `/new`, `/resume` and `/fork`, and a
    /// dispatch that bound one at startup would hand every
    /// `tool_execution_start` hook a stale session id for the rest of
    /// the process — `docs/claims-and-races.md` §3's session-identity
    /// row. It is also why the dispatch carries the id rather than
    /// looking one up.
    pub fn install_plugin_dispatch(&self) {
        crate::plugin_tools::install(crate::plugin_tools::Dispatch {
            registry: self.registry.clone(),
            cwd: self.cwd.clone(),
            permission: self.permission.clone(),
            hooks: self.hooks.clone(),
            subscribers: self.event_subscribers.clone(),
            session_path: self.session_path.clone(),
            session_id: self.session_id.clone(),
        });
    }
}

/// [`run_hooks`] behind a `Box::pin`.
///
/// `run_hooks` is a generic-free `async fn`, so each call site inlines
/// its whole state machine — arguments, the hook loop, the per-hook
/// `spawn_blocking` join — into the caller's frame. The turn loop has
/// five such sites, every one of them live across an `.await`, and
/// they were the largest terms left in `run_turn_inner`'s ~150 KB
/// prologue. The box moves all five to the heap; the caller holds a
/// pointer. Same for [`crate::subscriber::EventSubscribers::deliver_with`]
/// below.
#[allow(clippy::too_many_arguments)]
fn run_hooks_boxed<'a>(
    hooks: &'a [HookConfig],
    event: HookEvent,
    tool_name: &'a str,
    tool_call_id: Option<&'a str>,
    arguments: Value,
    cwd: &'a Path,
    session_id: Option<&'a str>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = (HookOutcome, Option<Value>)> + Send + 'a>>
{
    Box::pin(run_hooks(
        hooks,
        event,
        tool_name,
        tool_call_id,
        arguments,
        cwd,
        session_id,
    ))
}

/// [`crate::subscriber::EventSubscribers::deliver_with`] behind a `Box::pin`
/// (see [`run_hooks_boxed`]).
fn deliver_boxed<'a, F>(
    subscribers: &'a crate::subscriber::EventSubscribers,
    event: HookEvent,
    build_payload: F,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
where
    F: FnOnce() -> String + Send + 'a,
{
    Box::pin(subscribers.deliver_with(event, build_payload))
}

#[cfg(test)]
mod tests;
