//! Anthropic-compatible provider adapter.
//!
//! Speaks the Anthropic Messages API: `POST {base_url}/v1/messages` with
//! Anthropic's SSE event choreography:
//!
//! - `message_start`    — initial message with id + model
//! - `content_block_start` — begins a text or tool_use block
//! - `content_block_delta`  — incremental text or tool input
//! - `content_block_stop`   — end of a content block
//! - `message_delta`    — final usage + stop_reason
//! - `message_stop`     — end of message
//!
//! We translate these to the unified `AgentEvent` stream so the agent
//! loop doesn't care which provider is in use.
//!
//! See `docs/v0.5-research.md` §1 for the wire-format comparison.

use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::agent::context::Context;
use crate::event::{AgentEvent, FinishReason, ToolCall, Usage};
use crate::provider::sse::SseStream;

/// Provider identifier constant.
pub const ANTHROPIC_ID: &str = "anthropic";

const DEFAULT_MAX_TOKENS: u32 = 4096;

/// The Anthropic provider.
pub struct AnthropicProvider {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub client: reqwest::Client,
    /// Retry policy; the default except where a test needs no retries.
    pub(crate) retry: crate::provider::retry::RetryConfig,
    /// How long to wait for response headers before a send timeout.
    pub(crate) header_timeout: std::time::Duration,
    /// Longest silence between body chunks (data or SSE heartbeats) once
    /// headers arrived; `None` waits forever. See `sse::with_idle_timeout`.
    pub(crate) idle_timeout: Option<std::time::Duration>,
    /// Optional vendor for request caps and thinking-block emission. If `None`,
    /// falls back to the legacy in-`build_request` thinking logic.
    pub vendor: Option<Box<dyn crate::vendor::Vendor>>,
    /// Account override for Claude prompt-cache breakpoints; `None` =
    /// by model (`provider::prompt_cache_enabled`).
    pub prompt_cache: Option<bool>,
    observed_prefix: crate::agent::provider_prefix::ObservedPrefix,
}

impl AnthropicProvider {
    /// The full serialized request body for `ctx` — exactly what
    /// [`request_body`] builds and [`stream_turn`] POSTs. Exposed for
    /// offline prefix comparison (agent::provider_prefix): the compact path
    /// snapshots this before appending a same-prefix checkpoint block and
    /// asserts the base is unchanged. NOT sent anywhere by this method.
    pub fn wire_body(&self, ctx: &Context) -> serde_json::Value {
        self.request_body(ctx)
    }

    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            client: crate::net::client_builder()
                .build()
                .expect("build reqwest client"),
            retry: Default::default(),
            header_timeout: crate::provider::HEADER_TIMEOUT,
            idle_timeout: crate::provider::sse::stream_idle_timeout(),
            vendor: None,
            prompt_cache: None,
            observed_prefix: Default::default(),
        }
    }

    pub(crate) fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = client;
        self
    }

    /// Account override for prompt-cache breakpoints (`None` = by model).
    pub fn with_prompt_cache(mut self, prompt_cache: Option<bool>) -> Self {
        self.prompt_cache = prompt_cache;
        self
    }

    /// Attach a vendor for request caps and thinking-block emission.
    pub fn with_vendor(mut self, vendor: Box<dyn crate::vendor::Vendor>) -> Self {
        self.vendor = Some(vendor);
        self
    }

    /// Final JSON sent to the Messages endpoint.
    pub(crate) fn request_body(&self, ctx: &Context) -> Value {
        let cache = crate::provider::prompt_cache_enabled(&self.model, self.prompt_cache);
        let mut body = build_request(ctx, &self.model, cache);
        let Some(vendor) = self.vendor.as_deref() else {
            return body;
        };
        let vendor_max_tokens = vendor.anthropic_max_tokens(&self.model);
        if let Some(max_tokens) = vendor_max_tokens {
            body["max_tokens"] = serde_json::json!(max_tokens);
        }
        // Vendors that handle thinking differently must not inherit the
        // Claude thinking budget. Use the vendor cap (or legacy default)
        // unless the vendor supplies its own cap in the thinking override.
        if let Some(level) = ctx.thinking {
            if vendor.id() != "anthropic" && vendor.supports_thinking(&self.model) {
                if let Some(m) = body.as_object_mut() {
                    m.remove("thinking");
                    m.remove("max_tokens");
                }
                vendor.write_anthropic_thinking(&mut body, level, &self.model);
                if body.get("max_tokens").is_none() {
                    body["max_tokens"] =
                        serde_json::json!(vendor_max_tokens.unwrap_or(DEFAULT_MAX_TOKENS));
                }
            }
        }
        body
    }
}

/// Translate a `Context` to the Anthropic `/v1/messages` wire format.
///
/// `cache` adds the three Claude prompt-cache breakpoints
/// (docs/design/claude-prompt-cache.md §4.1): the last tool, the system
/// prompt (sent as one text block), and the last block of the last
/// message. With `cache` off the body is unchanged.
pub fn build_request<'a>(ctx: &'a Context, model: &'a str, cache: bool) -> serde_json::Value {
    use serde_json::json;

    let mut messages: Vec<serde_json::Value> = Vec::new();
    for m in &ctx.messages {
        match m {
            crate::agent::context::ContextMessage::User { content } => {
                let text: String = content
                    .iter()
                    .filter_map(|b| match b {
                        crate::agent::context::ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                messages.push(json!({"role": "user", "content": text}));
            }
            crate::agent::context::ContextMessage::Assistant { content } => {
                // Anthropic assistant content is an array of content blocks.
                let blocks: Vec<serde_json::Value> = content
                    .iter()
                    .map(|b| match b {
                        crate::agent::context::AssistantBlock::Text { text } => {
                            json!({"type": "text", "text": text})
                        }
                        crate::agent::context::AssistantBlock::Thinking { text } => {
                            json!({"type": "thinking", "thinking": text})
                        }
                        crate::agent::context::AssistantBlock::ToolCall { call } => {
                            json!({
                                "type": "tool_use",
                                "id": call.id,
                                "name": call.name,
                                "input": call.arguments
                            })
                        }
                    })
                    .collect();
                if blocks.is_empty() {
                    messages.push(json!({"role": "assistant", "content": ""}));
                } else {
                    messages.push(json!({"role": "assistant", "content": blocks}));
                }
            }
            crate::agent::context::ContextMessage::Tool {
                tool_call_id,
                content,
                is_error,
                images,
            } => {
                // Anthropic tool results go inside a `user` message with a
                // `tool_result` content block. Text-only results use the
                // string-content form (compact wire); multimodal results
                // switch to the content-array form with text + image
                // blocks so vision models see the picture. See
                // packages/ai/src/api/anthropic-messages.ts:137-151 for
                // the source shape.
                let vision_ok = crate::agent::thinking::supports_vision(model);
                let has_images = !images.is_empty();
                let tool_result_content: serde_json::Value = if !has_images {
                    // Text-only path — cheapest wire.
                    serde_json::Value::String(content.clone())
                } else if vision_ok {
                    let mut blocks: Vec<serde_json::Value> = Vec::new();
                    if !content.is_empty() {
                        blocks.push(json!({ "type": "text", "text": content }));
                    }
                    for img in images {
                        blocks.push(json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": img.media_type,
                                "data": img.data_base64,
                            }
                        }));
                    }
                    serde_json::Value::Array(blocks)
                } else {
                    // Model doesn't do vision — leave a placeholder so
                    // the model at least knows an image WAS returned.
                    let n = images.len();
                    let note = if content.is_empty() {
                        format!("(image omitted — {n} image(s), model does not support vision)")
                    } else {
                        format!(
                            "{}\n\n(image omitted — {n} image(s), model does not support vision)",
                            content
                        )
                    };
                    serde_json::Value::String(note)
                };
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": tool_call_id,
                    "content": tool_result_content,
                    "is_error": is_error,
                });
                // Every `tool_result` answering the SAME assistant turn
                // must ride in ONE user message. Anthropic's shape is
                // one user message whose content array holds a block per
                // tool_use in the batch; emitting a separate user
                // message per result instead makes the API merge the
                // consecutive user turns and then reject the merge with
                //
                //   messages.N.content.M: each tool_use must have a
                //   single result. Found multiple `tool_result` blocks
                //   with id: toolu_...
                //
                // which killed EVERY parallel tool batch — the cards
                // rendered and the tools ran, then the turn died before
                // the model ever saw the results. A single tool call per
                // turn never tripped it, so it only shows up once two
                // tools land in one batch.
                match messages.last_mut() {
                    Some(prev)
                        if prev["role"] == "user"
                            && prev["content"].is_array()
                            && prev["content"][0]["type"] == "tool_result" =>
                    {
                        prev["content"]
                            .as_array_mut()
                            .expect("checked is_array above")
                            .push(block);
                    }
                    _ => messages.push(json!({"role": "user", "content": [block]})),
                }
            }
        }
    }

    let tools: Vec<serde_json::Value> = ctx
        .tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.parameters,
            })
        })
        .collect();

    let mut body = json!({
        "model": model,
        "messages": messages,
        "max_tokens": DEFAULT_MAX_TOKENS,
        "stream": true,
    });
    if let Some(sys) = &ctx.system {
        body["system"] = if cache {
            json!([{"type": "text", "text": sys, "cache_control": crate::provider::cache_marker()}])
        } else {
            json!(sys)
        };
    }
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    if cache {
        if let Some(last) = body["tools"].as_array_mut().and_then(|t| t.last_mut()) {
            last["cache_control"] = crate::provider::cache_marker();
        }
        if let Some(last) = body["messages"].as_array_mut().and_then(|m| m.last_mut()) {
            mark_last_message(last);
        }
    }
    // Claude 5 / 4.6-4.8 think adaptively even with no level set, and
    // the thinking counts against max_tokens: 4096 cut long replies off.
    if crate::agent::thinking::uses_effort(model) {
        body["max_tokens"] = json!(crate::agent::thinking::ADAPTIVE_MAX_TOKENS);
    }
    // Thinking depth: only when the user picked a level. Effort models
    // get `thinking: adaptive` + `output_config.effort`; older ones a
    // `budget_tokens`; models without thinking nothing (the field would
    // 400). See `agent::thinking::wire`.
    if let Some(level) = ctx.thinking {
        crate::agent::thinking::write_anthropic(&mut body, level, model);
    }
    body
}

/// Rolling breakpoint on the last message: its last content block (a
/// `tool_result` too); string content becomes one text block to carry
/// it. An empty string or empty array gets none (an empty text block is
/// rejected).
fn mark_last_message(m: &mut serde_json::Value) {
    let marker = crate::provider::cache_marker();
    match &mut m["content"] {
        serde_json::Value::Array(blocks) => {
            if let Some(last) = blocks.last_mut() {
                last["cache_control"] = marker;
            }
        }
        serde_json::Value::String(text) if !text.is_empty() => {
            let text = std::mem::take(text);
            m["content"] =
                serde_json::json!([{"type": "text", "text": text, "cache_control": marker}]);
        }
        _ => {}
    }
}

// ─────── Wire-format types ───────

#[derive(Debug, Deserialize)]
struct WireEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    index: u32,
    #[serde(default)]
    delta: Option<WireDelta>,
    #[serde(default)]
    content_block: Option<WireContentBlock>,
    #[serde(default)]
    message: Option<WireMessage>,
    #[serde(default)]
    usage: Option<WireUsage>,
    #[serde(default)]
    error: Option<WireError>,
}

#[derive(Debug, Deserialize)]
struct WireDelta {
    #[serde(default)]
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    partial_json: Option<String>,
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WireContentBlock {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WireMessage {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Debug, Deserialize, Default)]
struct WireUsage {
    #[serde(default)]
    input_tokens: Option<u32>,
    #[serde(default)]
    output_tokens: Option<u32>,
    #[serde(default)]
    cache_read_input_tokens: Option<u32>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u32>,
}

impl WireUsage {
    // Anthropic streams cumulative values, often omitting input/cache
    // from message_delta. Merge components before deriving the total.
    fn merge(&mut self, next: Self) {
        self.input_tokens = self.input_tokens.max(next.input_tokens);
        self.output_tokens = self.output_tokens.max(next.output_tokens);
        self.cache_read_input_tokens = self
            .cache_read_input_tokens
            .max(next.cache_read_input_tokens);
        self.cache_creation_input_tokens = self
            .cache_creation_input_tokens
            .max(next.cache_creation_input_tokens);
    }

    fn normalized(&self) -> Usage {
        let read = self.cache_read_input_tokens.unwrap_or_default();
        let write = self.cache_creation_input_tokens.unwrap_or_default();
        let input =
            u64::from(self.input_tokens.unwrap_or_default()) + u64::from(read) + u64::from(write);
        Usage {
            input_tokens: input.min(u64::from(u32::MAX)) as u32,
            output_tokens: self.output_tokens.unwrap_or_default(),
            cache_read_tokens: read,
            cache_write_tokens: write,
            cache_sample: self
                .cache_read_input_tokens
                .zip(self.input_tokens)
                .filter(|_| input > 0)
                .map(|(hits, _)| crate::event::CacheSample {
                    hits: hits.into(),
                    input,
                }),
        }
    }
}

#[derive(Debug, Deserialize)]
struct WireError {
    message: String,
}

use crate::provider::extract_gateway_error;

#[async_trait::async_trait]
impl crate::agent::loop_::Provider for AnthropicProvider {
    fn id(&self) -> &'static str {
        ANTHROPIC_ID
    }

    async fn stream_prefix_append(
        &self,
        base: &Context,
        instruction: &str,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Option<Usage>, String> {
        let Some(body) = self.observed_prefix.checked_append(
            (&self.base_url, &self.api_key),
            base,
            instruction,
            |ctx| self.wire_body(ctx),
        ) else {
            return Ok(None);
        };
        self.stream_body(body, tx, true).await.map(Some)
    }

    async fn stream_turn(
        &self,
        ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        self.stream_body(self.wire_body(ctx), tx, false).await
    }
}

impl AnthropicProvider {
    async fn stream_body(
        &self,
        body: Value,
        tx: mpsc::Sender<AgentEvent>,
        append: bool,
    ) -> Result<Usage, String> {
        use futures_util::StreamExt;

        let url = format!("{}/v1/messages", self.base_url.trim_end_matches('/'));

        // ── Retry envelope: shared with openai.rs via `provider::stream_retry`.
        // Covers the HTTP open (429 / 5xx / transient network / send-timeout
        // on hung gateways) AND mid-stream errors that arrive before we've
        // emitted anything to `tx`. Once Start is sent, retrying would
        // duplicate content — we stop.
        use crate::provider::retry::{is_retryable_message, is_transient_message, truncate};
        use crate::provider::stream_retry::{
            read_status_failure, Envelope, Plan, TryHeaders, What,
        };
        use std::collections::HashMap;
        // Diagnostics: Error unless the success path below marks it Ok.
        let mut diagnostics_request = crate::diagnostics::Span::new(
            crate::diagnostics::Metric::ProviderRequest,
            crate::diagnostics::Label::Anthropic,
        );
        diagnostics_request.finish(false);
        diagnostics_request.detail(|| crate::diagnostics::Detail::default().model(&self.model));
        // Timeline: one `request` container per logical request, one `headers`
        // span per physical try (design §1.2). A no-op outside a worker.
        use crate::agent::worker_timeline::{self as tl, Ids, Phase};
        let mut retry = self.retry.clone();
        if append {
            retry.max_attempts = 0;
            retry.transient_max_attempts = 0;
        }
        let mut env = Envelope::new(crate::diagnostics::Label::Anthropic, retry);
        let tl_turn = crate::agent::loop_::timeline_turn();
        let tl_request_span = tl::span(
            Phase::Request,
            env.tl_request.with(Ids::new().with_turn(tl_turn)),
        );
        let final_usage;

        'retry: loop {
            // Reqwest has no default send timeout — a gateway that
            // accepts the TCP connection but never sends response
            // headers would hang forever. Cap the header-wait (60s base, longer on
            // retries: `header_timeout_for`);
            // the body afterwards gets an idle deadline (`idle_timeout`).
            let send_fut = self
                .client
                .post(&url)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", "2023-06-01")
                .header("content-type", "application/json")
                .json(&body)
                .send();
            // Header wait for THIS try: grows per retry (60 s → 120 s → 180 s),
            // so a gateway queueing past the base is not cut at the same
            // deadline every time. The span keeps `attempt` + duration; a
            // timed-out try also names its timeout (fixed text, digits only).
            let try_timeout = env.try_timeout(self.header_timeout);
            let tl_attempt_ids = env.tl_request.with(Ids::new().with_turn(tl_turn));
            let mut headers = TryHeaders::begin(
                &diagnostics_request,
                crate::diagnostics::Label::Anthropic,
                env.attempt(),
                tl_attempt_ids,
            );
            let send_res = match tokio::time::timeout(try_timeout, send_fut).await {
                Ok(res) => res,
                Err(_elapsed) => {
                    headers.on_timeout(try_timeout);
                    // The next try waits longer; counted whether or not
                    // the budget allows that next try.
                    env.note_header_timeout();
                    let text = crate::provider::no_headers_text(try_timeout);
                    if env
                        .schedule(
                            &diagnostics_request,
                            tl_attempt_ids,
                            Plan {
                                retryable: true,
                                transient: true,
                                hint: None,
                                what: What::SendTimeout(text.clone()),
                                category: text,
                                diag: crate::provider::Diagnostic {
                                    status: None,
                                    cause: Some(crate::provider::Cause::NoHeaders),
                                },
                            },
                        )
                        .await
                        .is_some()
                    {
                        continue 'retry;
                    }
                    return Err(format!(
                        "provider transport failed: send timeout: {}",
                        crate::provider::no_headers_text(try_timeout)
                    ));
                }
            };
            // Both header spans close here: the diagnostics one records the
            // status and, on a retry, which try got headers under which
            // timeout; the timeline one by the send's outcome.
            headers.finish(
                &send_res,
                try_timeout,
                env.attempt(),
                &self.api_key,
                &self.base_url,
            );
            // The body span opens where the body reader takes over (below);
            // it reports bytes as progress from inside the stream.
            let resp = match send_res {
                Ok(resp) if resp.status().is_success() => resp,
                Ok(resp) => {
                    let f = read_status_failure(
                        resp,
                        super::ERROR_BODY_CAP,
                        &self.api_key,
                        &self.base_url,
                        |raw| raw.to_string(),
                    )
                    .await;
                    if env
                        .schedule(
                            &diagnostics_request,
                            tl_attempt_ids,
                            Plan {
                                retryable: f.retryable,
                                transient: f.transient,
                                hint: f.hint,
                                what: What::Status {
                                    status: f.status,
                                    body: crate::provider::retry::flatten_error_body(&f.clean, 100),
                                },
                                category: crate::provider::retry::status_category(f.status).into(),
                                diag: crate::provider::Diagnostic::from_status(f.status),
                            },
                        )
                        .await
                        .is_some()
                    {
                        continue 'retry;
                    }
                    // `retryable` above saw the full body; only the
                    // user-facing string gets flattened.
                    return Err(format!(
                        "HTTP {}: {}",
                        f.status,
                        super::http_diagnostic(f.status, &f.raw, &f.clean)
                    ));
                }
                Err(e) => {
                    let msg =
                        super::redact_diagnostic(&e.to_string(), &self.api_key, &self.base_url);
                    let transient = is_transient_message(&msg) || e.is_connect() || e.is_timeout();
                    if env
                        .schedule(
                            &diagnostics_request,
                            tl_attempt_ids,
                            Plan {
                                retryable: is_retryable_message(&msg),
                                transient,
                                hint: None,
                                what: What::Message(truncate(&msg, 100)),
                                category: "transport error".into(),
                                diag: crate::provider::Diagnostic::from_transport(
                                    &crate::provider::request_error_detail(
                                        &e,
                                        &self.api_key,
                                        &self.base_url,
                                    ),
                                ),
                            },
                        )
                        .await
                        .is_some()
                    {
                        continue 'retry;
                    }
                    let msg = super::request_error_detail(&e, &self.api_key, &self.base_url);
                    return Err(if e.is_builder() {
                        format!("invalid provider request: {msg}")
                    } else if e.is_connect() && !e.is_timeout() {
                        format!("provider connection failed: {msg}")
                    } else {
                        format!("provider transport failed: {msg}")
                    });
                }
            };

            // Headers arrived; the body gets an idle deadline between raw
            // chunks instead (heartbeats count): replies last minutes.
            let (byte_stream, tl_body) = crate::provider::sse::timeline_body(
                crate::provider::sse::with_idle_timeout(
                    futures_util::TryStreamExt::map_err(
                        crate::provider::sse::observed_bytes(
                            resp.bytes_stream(),
                            crate::diagnostics::Label::Anthropic,
                            diagnostics_request.id(),
                        ),
                        |e| e.without_url(),
                    ),
                    self.idle_timeout,
                ),
                crate::provider::sse::body_span(tl_attempt_ids),
            );
            let mut sse =
                SseStream::with_max_event(byte_stream, crate::provider::sse::MAX_EVENT_BYTES);

            // Per-block state for accumulating tool_use partial_json. Fresh per attempt.
            let mut pending: HashMap<u32, PendingAnthropicTool> = HashMap::new();
            let mut emitted_call_ids: std::collections::HashSet<String> = Default::default();
            let mut started = false;
            // `stop_reason` or `message_stop` arrived: the reply is whole.
            let mut finished = false;
            // Set at `stop_reason`: wait at most FINISH_GRACE more for
            // `message_stop` / EOF.
            let mut finish_deadline: Option<tokio::time::Instant> = None;
            let mut wire_usage = WireUsage::default();

            loop {
                let next = match finish_deadline {
                    Some(deadline) => match tokio::time::timeout_at(deadline, sse.next()).await {
                        Ok(next) => next,
                        Err(_) => {
                            crate::diagnostics::emit(
                                crate::diagnostics::Metric::FinishGraceExpired,
                                crate::diagnostics::Label::Anthropic,
                                Default::default(),
                            );
                            break;
                        }
                    },
                    None => sse.next().await,
                };
                let Some(ev) = next else { break };
                let ev = match ev {
                    Ok(ev) => ev,
                    // The reply is already complete: a late stream error
                    // or idle gateway cannot fail it.
                    Err(_) if finished => break,
                    Err(e) => {
                        let msg =
                            super::redact_diagnostic(&e.to_string(), &self.api_key, &self.base_url);
                        let t = is_transient_message(&msg);
                        if !started
                            && env
                                .schedule(
                                    &diagnostics_request,
                                    tl_attempt_ids,
                                    Plan {
                                        retryable: is_retryable_message(&msg),
                                        transient: t,
                                        hint: None,
                                        what: What::Message(truncate(&msg, 100)),
                                        category: "transport error".into(),
                                        diag: crate::provider::Diagnostic::from_transport(&msg),
                                    },
                                )
                                .await
                                .is_some()
                        {
                            tl_body.fail();
                            continue 'retry;
                        }
                        tl_body.fail();
                        return Err(match e {
                            crate::provider::sse::SseError::Stream(_) => format!(
                                "provider transport failed: {}",
                                super::scrub_error_text(&msg)
                            ),
                            _ => msg,
                        });
                    }
                };
                let chunk: WireEvent = match serde_json::from_str(&ev.data) {
                    Ok(c) => c,
                    Err(_) => {
                        // Non-Anthropic-shape payload. Before dropping
                        // it, check for a gateway-wrapped error —
                        // several proxies (e.g. corporate LiteLLM
                        // setups) return HTTP 200 with an SSE
                        // `event: error` whose data uses a schema
                        // Anthropic never emits, like
                        //   {"error":"...","status":401,"details":"..."}
                        // Without this catch, the whole stream ends
                        // silently — the user saw nothing printed.
                        if let Ok(v) = serde_json::from_str::<Value>(&ev.data) {
                            if let Some(msg) = extract_gateway_error(&v) {
                                let msg =
                                    super::redact_diagnostic(&msg, &self.api_key, &self.base_url);
                                let t = is_transient_message(&msg);
                                if !started
                                    && env
                                        .schedule(
                                            &diagnostics_request,
                                            tl_attempt_ids,
                                            Plan {
                                                retryable: is_retryable_message(&msg),
                                                transient: t,
                                                hint: None,
                                                what: What::Message(truncate(&msg, 100)),
                                                category: "transport error".into(),
                                                diag: crate::provider::Diagnostic::default(),
                                            },
                                        )
                                        .await
                                        .is_some()
                                {
                                    tl_body.fail();
                                    continue 'retry;
                                }
                                tl_body.fail();
                                return Err(format!("gateway: {msg}"));
                            }
                        }
                        continue;
                    }
                };
                if let Some(err) = chunk.error {
                    let msg = super::redact_diagnostic(&err.message, &self.api_key, &self.base_url);
                    let t = is_transient_message(&msg);
                    if !started
                        && env
                            .schedule(
                                &diagnostics_request,
                                tl_attempt_ids,
                                Plan {
                                    retryable: is_retryable_message(&msg),
                                    transient: t,
                                    hint: None,
                                    what: What::Message(truncate(&msg, 100)),
                                    category: "transport error".into(),
                                    diag: crate::provider::Diagnostic::default(),
                                },
                            )
                            .await
                            .is_some()
                    {
                        tl_body.fail();
                        continue 'retry;
                    }
                    tl_body.fail();
                    return Err(format!("api: {msg}"));
                }
                if !started {
                    if let Some(msg) = chunk.message {
                        started = true;
                        if let Some(u) = msg.usage {
                            wire_usage.merge(u);
                        }
                        let id = msg.id.unwrap_or_else(|| "msg".into());
                        let _ = tx.send(AgentEvent::Start { message_id: id }).await;
                    } else {
                        started = true;
                        let _ = tx
                            .send(AgentEvent::Start {
                                message_id: "msg".into(),
                            })
                            .await;
                    }
                }
                match chunk.kind.as_str() {
                    "content_block_start" => {
                        if let Some(cb) = chunk.content_block {
                            if cb.kind == "tool_use" {
                                let entry = pending.entry(chunk.index).or_insert_with(|| {
                                    PendingAnthropicTool {
                                        id: cb.id.clone(),
                                        name: cb.name.clone(),
                                        args_buf: String::new(),
                                    }
                                });
                                entry.id = cb.id.or(entry.id.clone());
                                entry.name = cb.name.or(entry.name.clone());
                            }
                        }
                    }
                    "content_block_delta" => {
                        if let Some(delta) = chunk.delta {
                            match delta.kind.as_deref() {
                                Some("text_delta") => {
                                    if let Some(t) = delta.text {
                                        let _ = tx
                                            .send(AgentEvent::TextDelta {
                                                content_index: chunk.index,
                                                text: t,
                                            })
                                            .await;
                                    }
                                }
                                Some("thinking_delta") => {
                                    if let Some(t) = delta.text {
                                        let _ = tx
                                            .send(AgentEvent::ThinkingDelta {
                                                content_index: chunk.index,
                                                text: t,
                                            })
                                            .await;
                                    }
                                }
                                Some("input_json_delta") => {
                                    if let Some(p) = delta.partial_json {
                                        if let Some(entry) = pending.get_mut(&chunk.index) {
                                            entry.args_buf.push_str(&p);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    "content_block_stop" => {
                        if let Some(entry) = pending.remove(&chunk.index) {
                            // Same rules as the OpenAI adapter's
                            // `flush_pending_tool_calls`: a block without an id
                            // gets `call_{index}` instead of vanishing, a
                            // missing/empty name surfaces as `unknown`, and
                            // gateway-mangled names (`Bash_tool`) are
                            // normalized at the source.
                            let id = entry.id.unwrap_or_else(|| format!("call_{}", chunk.index));
                            if !emitted_call_ids.contains(&id) {
                                emitted_call_ids.insert(id.clone());
                                let raw = entry
                                    .name
                                    .filter(|n| !n.is_empty())
                                    .unwrap_or_else(|| "unknown".into());
                                let name = super::openai::normalize_mangled_tool_name(&raw);
                                let args: serde_json::Value = if entry.args_buf.is_empty() {
                                    serde_json::json!({})
                                } else {
                                    serde_json::from_str(&entry.args_buf)
                                        .unwrap_or_else(|_| serde_json::json!({}))
                                };
                                let _ = tx
                                    .send(AgentEvent::ToolCall {
                                        content_index: chunk.index,
                                        call: ToolCall {
                                            id,
                                            name,
                                            arguments: args,
                                        },
                                    })
                                    .await;
                            }
                        }
                    }
                    "message_delta" => {
                        if let Some(u) = chunk.usage {
                            wire_usage.merge(u);
                        }
                        if let Some(delta) = chunk.delta {
                            if let Some(sr) = delta.stop_reason {
                                finished = true;
                                tl_body.complete();
                                finish_deadline.get_or_insert_with(|| {
                                    tokio::time::Instant::now() + crate::provider::sse::FINISH_GRACE
                                });
                                let finish = match sr.as_str() {
                                    "end_turn" | "stop_sequence" => FinishReason::Stop,
                                    "tool_use" => FinishReason::ToolCalls,
                                    "max_tokens" => FinishReason::Length,
                                    _ => FinishReason::Unknown,
                                };
                                let _ = tx
                                    .send(AgentEvent::Done {
                                        finish_reason: finish,
                                        usage: wire_usage.normalized(),
                                    })
                                    .await;
                            }
                        }
                    }
                    "message_stop" => {
                        // Already emitted Done via message_delta. This is the
                        // protocol's last event: stop reading instead of
                        // waiting for the server to close the connection.
                        finished = true;
                        tl_body.complete();
                        break;
                    }
                    _ => {}
                }
            }
            // The read loop is over: `message_stop`, the grace after
            // `stop_reason`, `[DONE]` or EOF. Close the body span by the
            // same completeness rule as below (dropping the stream alone
            // would record `cancelled`).
            tl_body.finish(finished || sse.saw_done());
            // Same rule as the OpenAI provider: a stream that just stops,
            // with no stop_reason / message_stop / [DONE], was cut off.
            if !finished && !sse.saw_done() {
                if !started
                    && env
                        .schedule(
                            &diagnostics_request,
                            tl_attempt_ids,
                            Plan {
                                retryable: true,
                                transient: true,
                                hint: None,
                                what: What::StreamClosed,
                                category: "transport error".into(),
                                diag: crate::provider::Diagnostic {
                                    status: None,
                                    cause: Some(crate::provider::Cause::StreamClosed),
                                },
                            },
                        )
                        .await
                        .is_some()
                {
                    continue 'retry;
                }
                return Err(crate::provider::cut_off_error(env.elapsed()));
            }
            final_usage = wire_usage.normalized();
            break 'retry;
        }
        // The request completed: clear its retry marker immediately when a
        // retried try finally succeeded (design §2.2 rule 3) and close the
        // container span.
        env.finish_ok(&mut diagnostics_request);
        tl_request_span.end(tl::Outcome::Ok, tl::Fields::usage(&final_usage));
        if !append {
            self.observed_prefix
                .record((&self.base_url, &self.api_key), &body);
        }
        Ok(final_usage)
    }
}

#[derive(Default)]
struct PendingAnthropicTool {
    id: Option<String>,
    name: Option<String>,
    args_buf: String,
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod cache_usage_tests;
