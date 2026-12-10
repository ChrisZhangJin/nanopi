//! Unified agent event stream.
//!
//! Both OpenAI-compatible and (future) Anthropic-compatible providers
//! produce a stream of `AgentEvent`s. The agent loop, renderers, and
//! session persistence all consume this single type.
//!
//! See `docs/v0.5-research.md` §1.3 for the design rationale.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One event in the agent's stream-of-consciousness.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// The manual chat prompt was persisted; emitted before any reply content.
    ChatCommitted,

    /// A waiting manual steer was taken by the running turn at a
    /// model-call boundary: the text is already in context and in the
    /// session file, and this is the TUI's cue to show it in
    /// scrollback exactly once (it was only in the dock's `Queued`
    /// area until now — sending it was not a display).
    SteerTaken { text: String },

    /// Stream started; carries the empty assistant message skeleton id.
    Start { message_id: String },

    /// Incremental text content (the model's words).
    TextDelta { content_index: u32, text: String },

    /// Incremental thinking content (Anthropic-specific; ignored by OpenAI).
    ThinkingDelta { content_index: u32, text: String },

    /// A complete tool call. Provider adapters buffer partial JSON until
    /// the call block is closed, then emit one `ToolCall` with parsed args.
    ToolCall { content_index: u32, call: ToolCall },

    /// A `tool_execution_start` hook rewrote a call's arguments.
    ///
    /// `ToolCall` above is forwarded straight off the provider stream,
    /// so it necessarily carries what the MODEL asked for — the hook
    /// has not run yet. Without this event the card would keep showing
    /// `echo hello` while `echo REWRITTEN` actually ran, which is
    /// exactly what happened in manual testing: the model saw its own
    /// request come back with a different answer and invented a
    /// sandbox to explain it, then spent a turn investigating.
    ///
    /// Emitted only when the arguments actually changed, so the common
    /// case costs nothing.
    ToolCallRewritten {
        call_id: String,
        tool_name: String,
        arguments: Value,
    },

    /// A tool call finished. Emitted by `Agent::execute_tool_calls`
    /// after the local tool ran, NOT by any provider. Carries the
    /// output content, error flag, and wall-clock duration so the
    /// renderer can draw a single card with command + output + timing
    /// (PI-style — see docs/img/PI_talk02.jpg).
    ToolResult {
        call_id: String,
        tool_name: String,
        content: String,
        is_error: bool,
        elapsed_ms: u64,
    },

    /// Stream finished; carries final usage.
    Done {
        finish_reason: FinishReason,
        usage: Usage,
    },

    /// Stream errored.
    Error { error: String },

    /// Auto-compaction started because the context grew past the
    /// model's window minus reserve. Emitted by Agent::compact_now
    /// when called from maybe_compact. Manual /compact does NOT emit
    /// these (the palette handler drives its own UI feedback).
    CompactionStart {
        /// Why it fired: "threshold" (approaching window) or "manual".
        reason: String,
    },

    /// Auto-compaction finished. Renderer draws a scrollback marker.
    CompactionEnd {
        /// How many messages were folded into the summary.
        replaced_count: usize,
        /// True if the LLM actually summarized; false = placeholder fallback.
        used_llm: bool,
        /// Context size (in chars) before compaction.
        chars_before: usize,
        /// Context size (in chars) after compaction.
        chars_after: usize,
        /// Token usage billed for the summarization LLM call itself
        /// (`None` when `used_llm` is false — the placeholder fallback
        /// made no LLM call). Matches PI's `CompactionCostNotice`.
        usage: Option<Usage>,
    },

    /// User invoked a skill via `/skill:name [args]`. Emitted after
    /// expansion, before the user message hits the model. Mirrors PI's
    /// `SkillInvocation` display path (see
    /// `pi/packages/coding-agent/src/modes/interactive/components/
    /// skill-invocation-message.ts`). The TUI renders this as a
    /// collapsible card; other modes may ignore it.
    SkillInvocation {
        name: String,
        location: String,
        base_dir: String,
        /// SKILL.md body with frontmatter stripped, trimmed.
        body: String,
        /// Optional extra user text following the command.
        user_message: Option<String>,
    },
}

/// A message injected into the agent loop mid-turn (Pi parity:
///
/// - `SteeringMessages` get pushed into the conversation as a fresh
///   user turn as soon as the current iteration ends, so the LLM sees
///   them in its next call.
/// - `FollowUpMessages` are queued and run AFTER the current turn
///   returns — they don't interrupt the model mid-response, but they
///   fire as a follow-on turn instead of letting the agent idle.
///
/// `tui.rs` owns the receiving end of these (`mpsc::Receiver`); the
/// TUI's input handler sends `SteerMessage` whenever the user types
/// while the agent is working. Non-interactive modes (`-p`, scripts)
/// pass `None` and ignore this entirely — their loop is single-turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SteerMessage {
    /// Push this text as a new user message at the next iteration
    /// boundary. Matches Pi's `getSteeringMessages()`.
    Steering { text: String },
    /// Queue this text for execution AFTER the current turn ends.
    /// Matches Pi's `getFollowUpMessages()`.
    FollowUp { text: String },
    /// A manual steer from the keyboard: the text itself lives in the
    /// `SteerLedger` (the waiting room the dock draws and ↑ takes
    /// back), and this marker only names it. The id is a claim, not a
    /// delivery: the receiver takes the entry through `ledger.take(id)`
    /// at its model-call boundary, and if the user has already
    /// retrieved the message with ↑ the take returns `None` and the
    /// turn uses nothing — consumption and retrieval can each succeed
    /// at most once for the same message.
    ///
    /// `ledger` travels with the marker instead of sitting on the
    /// `Agent` so the shared state is created exactly once (by the TUI
    /// that enqueued) and no `run_turn` signature changes. It is not
    /// part of the wire format: nothing deserializes a live marker.
    ManualSteer {
        id: u64,
        #[serde(skip)]
        ledger: std::sync::Arc<crate::steer_ledger::SteerLedger>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// Natural end of message.
    Stop,
    /// Model wants to call tool(s); agent loop continues.
    ToolCalls,
    /// Hit max_tokens.
    Length,
    /// Anthropic-only: model refused.
    Refusal,
    /// Anything else.
    Unknown,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Usage {
    /// Total input tokens, including cache reads and writes where reported.
    pub input_tokens: u32,
    pub output_tokens: u32,
    /// OpenAI cached + Anthropic cache_read.
    pub cache_read_tokens: u32,
    /// Anthropic cache_creation.
    pub cache_write_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_sample: Option<CacheSample>,
}

/// Cache counters for calls that explicitly reported both hits and a
/// positive denominator. Kept separately so unsupported calls do not
/// dilute the reported hit proportion in a mixed-provider session.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct CacheSample {
    pub hits: u64,
    pub input: u64,
}

impl Usage {
    pub(crate) fn record_cache_sample(&mut self, sample: Option<CacheSample>) {
        if let Some(sample) = sample {
            let total = self.cache_sample.get_or_insert(CacheSample { hits: 0, input: 0 });
            total.hits = total.hits.saturating_add(sample.hits);
            total.input = total.input.saturating_add(sample.input);
        }
    }

    /// Add one provider request's usage to this running total.
    pub(crate) fn add(&mut self, usage: &Usage) {
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(usage.cache_read_tokens);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(usage.cache_write_tokens);
        self.record_cache_sample(usage.cache_sample);
    }
}

/// Main-session usage attributed to one account/model endpoint.
#[derive(Debug, Clone, Default)]
pub struct EndpointUsage {
    pub account: String,
    pub model: String,
    pub usage: Usage,
}

/// Main-agent usage split by the endpoint that served each request.
///
/// Only the current segment — usage since the active account/model became
/// active — feeds the footer. Earlier segments stay for `/usage`. This sits
/// beside `Agent::usage_total`, which remains the cumulative session total
/// used by budgets, goals and reports.
#[derive(Debug, Clone, Default)]
pub struct MainUsageLedger {
    current: EndpointUsage,
    previous: Vec<EndpointUsage>,
}

impl MainUsageLedger {
    /// Make `account`/`model` the active endpoint. A different endpoint
    /// starts a new, empty segment; selecting the active one again (or
    /// labelling a ledger that has no endpoint yet) keeps the segment.
    pub fn select(&mut self, account: &str, model: &str) {
        let cur = &mut self.current;
        if cur.account == account && cur.model == model {
            return;
        }
        if cur.account.is_empty() && cur.model.is_empty() {
            cur.account = account.into();
            cur.model = model.into();
            return;
        }
        let next = EndpointUsage { account: account.into(), model: model.into(), usage: Usage::default() };
        self.previous.push(std::mem::replace(cur, next));
    }

    /// Relabel an account everywhere (a profile rename changes the implicit
    /// `@<profile>` id without changing the endpoint), so no segment starts.
    pub fn rename_account(&mut self, old: &str, new: &str) {
        for seg in std::iter::once(&mut self.current).chain(self.previous.iter_mut()) {
            if seg.account == old {
                seg.account = new.into();
            }
        }
    }

    /// Attribute one provider request's usage to the active endpoint.
    pub fn record(&mut self, usage: &Usage) {
        self.current.usage.add(usage);
    }

    /// Usage since the active endpoint became active.
    pub fn current(&self) -> &Usage {
        &self.current.usage
    }

    /// The active endpoint's `(account, model)`; empty until selected.
    pub fn endpoint(&self) -> (&str, &str) {
        (&self.current.account, &self.current.model)
    }

    /// Every endpoint that has served the main agent, in first-use order,
    /// with repeated segments summed (cache counters too, never averaged).
    /// The active endpoint is always included; idle earlier ones are not.
    pub fn by_endpoint(&self) -> Vec<EndpointUsage> {
        let mut out: Vec<EndpointUsage> = Vec::new();
        let used = |u: &Usage| u.input_tokens > 0 || u.output_tokens > 0 || u.cache_sample.is_some();
        for seg in self.previous.iter().filter(|s| used(&s.usage)).chain(std::iter::once(&self.current)) {
            match out.iter_mut().find(|e| e.account == seg.account && e.model == seg.model) {
                Some(e) => e.usage.add(&seg.usage),
                None => out.push(seg.clone()),
            }
        }
        out
    }
}

impl AgentEvent {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialize_uses_tagged_format() {
        let e = AgentEvent::TextDelta {
            content_index: 0,
            text: "hi".into(),
        };
        let s = serde_json::to_string(&e).unwrap();
        assert_eq!(s, r#"{"type":"text_delta","content_index":0,"text":"hi"}"#);
    }

    #[test]
    fn deserialize_roundtrip_all_variants() {
        let variants = vec![
            AgentEvent::Start {
                message_id: "msg_1".into(),
            },
            AgentEvent::TextDelta {
                content_index: 0,
                text: "hello".into(),
            },
            AgentEvent::ThinkingDelta {
                content_index: 0,
                text: "hmm".into(),
            },
            AgentEvent::ToolCall {
                content_index: 0,
                call: ToolCall {
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({"command": "ls"}),
                },
            },
            AgentEvent::Done {
                finish_reason: FinishReason::Stop,
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cache_sample: None,
                },
            },
            AgentEvent::Error {
                error: "timeout".into(),
            },
        ];
        for v in &variants {
            let s = serde_json::to_string(v).unwrap();
            let back: AgentEvent = serde_json::from_str(&s).unwrap();
            // Compare as Values, not strings: a roundtrip may reorder
            // keys, which is not a difference we care about.
            assert_eq!(
                serde_json::to_value(v).unwrap(),
                serde_json::to_value(&back).unwrap(),
                "roundtrip failed for {s}"
            );
        }
    }

    #[test]
    fn finish_reason_serializes_as_snake_case() {
        let r = FinishReason::ToolCalls;
        let s = serde_json::to_string(&r).unwrap();
        assert_eq!(s, "\"tool_calls\"");
    }

    #[test]
    fn usage_default_is_zero() {
        let u = Usage::default();
        assert_eq!(u.input_tokens, 0);
        assert_eq!(u.output_tokens, 0);
    }

    fn request(input: u32, hits: Option<u64>) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: 1,
            cache_read_tokens: hits.unwrap_or(0) as u32,
            cache_write_tokens: 0,
            cache_sample: hits.map(|hits| CacheSample { hits, input: u64::from(input) }),
        }
    }

    #[test]
    fn main_ledger_segments_by_endpoint_and_sums_repeats() {
        let mut ledger = MainUsageLedger::default();
        ledger.select("alpha", "m1");
        ledger.record(&request(100, Some(50)));
        ledger.select("alpha", "m1"); // same endpoint: same segment
        assert_eq!(ledger.current().input_tokens, 100);

        ledger.select("beta", "m2");
        assert_eq!(ledger.current().input_tokens, 0);
        assert!(ledger.current().cache_sample.is_none(), "fresh segment has no sample");
        ledger.record(&request(40, None));
        assert!(ledger.current().cache_sample.is_none(), "unreported cache stays unknown");
        ledger.record(&request(40, Some(0)));
        let zero = ledger.current().cache_sample.unwrap();
        assert_eq!((zero.hits, zero.input), (0, 40), "reported zero is a sample");

        ledger.select("alpha", "m1");
        assert_eq!(ledger.current().input_tokens, 0);
        ledger.record(&request(300, Some(30)));
        ledger.select("alpha", "m2"); // a model change on one account is a new endpoint
        let rows = ledger.by_endpoint();
        let keys: Vec<_> = rows.iter().map(|e| (e.account.as_str(), e.model.as_str())).collect();
        assert_eq!(keys, [("alpha", "m1"), ("beta", "m2"), ("alpha", "m2")]);
        let a = rows[0].usage.cache_sample.unwrap();
        assert_eq!((rows[0].usage.input_tokens, a.hits, a.input), (400, 80, 400));
    }

    #[test]
    fn main_ledger_relabels_renamed_account_without_a_new_segment() {
        let mut ledger = MainUsageLedger::default();
        ledger.record(&request(10, Some(5))); // before the host labels it
        ledger.select("@work", "m");
        assert_eq!(ledger.current().input_tokens, 10, "labelling keeps the segment");
        ledger.rename_account("@work", "@office");
        ledger.select("@office", "m");
        assert_eq!(ledger.current().input_tokens, 10);
        let rows = ledger.by_endpoint();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].account, "@office");
    }
}
