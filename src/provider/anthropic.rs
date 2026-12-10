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
}

impl AnthropicProvider {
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
        }
    }

    pub(crate) fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = client;
        self
    }

    /// Attach a vendor for request caps and thinking-block emission.
    pub fn with_vendor(mut self, vendor: Box<dyn crate::vendor::Vendor>) -> Self {
        self.vendor = Some(vendor);
        self
    }

    /// Final JSON sent to the Messages endpoint.
    fn request_body(&self, ctx: &Context) -> Value {
        let mut body = build_request(ctx, &self.model);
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
pub fn build_request<'a>(ctx: &'a Context, model: &'a str) -> serde_json::Value {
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
        body["system"] = json!(sys);
    }
    if !tools.is_empty() {
        body["tools"] = json!(tools);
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
        self.cache_read_input_tokens = self.cache_read_input_tokens.max(next.cache_read_input_tokens);
        self.cache_creation_input_tokens = self.cache_creation_input_tokens.max(next.cache_creation_input_tokens);
    }

    fn normalized(&self) -> Usage {
        let read = self.cache_read_input_tokens.unwrap_or_default();
        let write = self.cache_creation_input_tokens.unwrap_or_default();
        let input = u64::from(self.input_tokens.unwrap_or_default()) + u64::from(read) + u64::from(write);
        Usage {
            input_tokens: input.min(u64::from(u32::MAX)) as u32,
            output_tokens: self.output_tokens.unwrap_or_default(),
            cache_read_tokens: read,
            cache_write_tokens: write,
            cache_sample: self.cache_read_input_tokens.zip(self.input_tokens).filter(|_| input > 0)
                .map(|(hits, _)| crate::event::CacheSample { hits: hits.into(), input }),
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

    async fn stream_turn(
        &self,
        ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        use futures_util::StreamExt;

        let url = format!("{}/v1/messages", self.base_url.trim_end_matches('/'));
        let body = self.request_body(ctx);

        // ── Retry envelope: mirrors openai.rs. Covers the HTTP open
        // (429 / 5xx / transient network / send-timeout on hung
        // gateways) AND mid-stream errors that arrive before we've
        // emitted anything to `tx`. Once Start is sent, retrying would
        // duplicate content — we stop.
        use crate::provider::retry::{
            is_retryable_message, is_retryable_status, is_transient_message, is_transient_status,
            parse_retry_after, rand01, truncate,
        };
        use std::collections::HashMap;
        let retry = self.retry.clone();
        let mut attempt: u32 = 0;
        let started_at = std::time::Instant::now();
        // Diagnostics: Error unless the success path below marks it Ok.
        let mut diagnostics_request = crate::diagnostics::Span::new(crate::diagnostics::Metric::ProviderRequest, crate::diagnostics::Label::Anthropic);
        diagnostics_request.finish(false);
        diagnostics_request.detail(|| crate::diagnostics::Detail::default().model(&self.model));
        // Timeline: one `request` container per logical request, one `headers`
        // span per physical try (design §1.2). A no-op outside a worker.
        use crate::agent::worker_timeline::{self as tl, Fields, Ids, Outcome, Phase};
        let mut tl_request = tl::RequestIds::next();
        let tl_turn = crate::agent::loop_::timeline_turn();
        let tl_request_span = tl::span(Phase::Request, tl_request.with(Ids::new().with_turn(tl_turn)));
        let final_usage;

        // Header timeouts so far in this request: only these lengthen the
        // next try's header wait (`header_timeout_for`); 429/5xx retries do not.
        let mut header_timeouts: u32 = 0;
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
            let mut diagnostics_headers =
                diagnostics_request.child(crate::diagnostics::Metric::HttpHeaders, crate::diagnostics::Label::Anthropic);
            diagnostics_headers.numbers().attempt = Some(u64::from(attempt));
            // Header wait for THIS try: grows per retry (60 s → 120 s → 180 s),
            // so a gateway queueing past the base is not cut at the same
            // deadline every time. The span keeps `attempt` + duration; a
            // timed-out try also names its timeout (fixed text, digits only).
            let try_timeout = crate::provider::header_timeout_for(self.header_timeout, header_timeouts);
            let tl_attempt_ids = tl_request.with(Ids::new().with_turn(tl_turn));
            let mut tl_headers = Some(tl::span(Phase::Headers, tl_attempt_ids));
            let mut end_headers = |outcome: Outcome, fields: Fields| {
                if let Some(span) = tl_headers.take() {
                    span.end(outcome, fields);
                }
            };
            let send_res =
                match tokio::time::timeout(try_timeout, send_fut).await {
                    Ok(res) => res,
                    Err(_elapsed) => {
                        end_headers(Outcome::Timeout, Fields::failure(None, Some(crate::provider::Cause::NoHeaders)));
                        diagnostics_headers.detail(|| crate::diagnostics::Detail::default().reason(&crate::provider::no_headers_text(try_timeout)));
                        header_timeouts += 1;
                        let delay = retry.delay_for(attempt, true, None, rand01());
                        if !retry.should_retry(attempt, true, started_at.elapsed(), delay) {
                            return Err(format!("provider transport failed: send timeout: {}", crate::provider::no_headers_text(try_timeout)));
                        }
                        crate::note!(
                            "[retrying ({}/{}) after {:.1}s: send timeout: {}]",
                            attempt + 1,
                            retry.budget(true),
                            delay.as_secs_f64(),
                            crate::provider::no_headers_text(try_timeout),
                        );
                        crate::agent::worker_events::record_retry_wait(&crate::provider::no_headers_text(try_timeout), crate::provider::Diagnostic{ status: None, cause: Some(crate::provider::Cause::NoHeaders) }, delay.as_secs(), attempt + 1);
                        crate::provider::timeline::retry_wait(
                            crate::diagnostics::Label::Anthropic,
                            diagnostics_request.id(),
                            tl_attempt_ids,
                            delay,
                            crate::provider::Diagnostic{ status: None, cause: Some(crate::provider::Cause::NoHeaders) },
                        )
                        .await;
                        tl_request.retry();
                        attempt += 1;
                        continue 'retry;
                    }
                };

            diagnostics_headers.finish(send_res.is_ok());
            if let Ok(response) = &send_res {
                diagnostics_headers.numbers().status = Some(response.status().as_u16());
                if attempt > 0 {
                    // A retry got headers: which try, under which timeout.
                    diagnostics_headers.detail(|| crate::diagnostics::Detail::default()
                        .reason(&format!("headers on try {attempt} (timeout {})", crate::provider::no_headers_text(try_timeout).trim_start_matches(crate::provider::NO_HEADERS_PREFIX))));
                }
            }
            drop(diagnostics_headers);
            match &send_res {
                Ok(response) => end_headers(
                    Outcome::Ok,
                    Fields { status: Some(response.status().as_u16()), ..Fields::default() },
                ),
                Err(e) => end_headers(
                    Outcome::Error,
                    crate::provider::timeline::failure_fields(
                        None,
                        crate::provider::Diagnostic::from_transport(&crate::provider::request_error_detail(e, &self.api_key, &self.base_url)),
                    ),
                ),
            }
            // The body span opens where the body reader takes over (below);
            // it reports bytes as progress from inside the stream.
            let resp = match send_res {
                Ok(resp) if resp.status().is_success() => resp,
                Ok(resp) => {
                    let status = resp.status();
                    let hint = parse_retry_after(resp.headers());
                    let raw = super::read_error_body(resp, super::ERROR_BODY_CAP).await;
                    let body_text = super::redact_diagnostic(&raw, &self.api_key, &self.base_url);
                    let retryable =
                        is_retryable_status(status.as_u16()) || is_retryable_message(&body_text);
                    let transient = is_transient_status(status.as_u16())
                        || is_transient_message(&body_text);
                    let delay = retry.delay_for(attempt, transient, hint, rand01());
                    if !retryable
                        || !retry.should_retry(attempt, transient, started_at.elapsed(), delay)
                    {
                        // `retryable` above saw the full body; only the
                        // user-facing string gets flattened.
                        return Err(format!(
                            "HTTP {}: {}",
                            status.as_u16(),
                            super::http_diagnostic(status.as_u16(), &raw, &body_text)
                        ));
                    }
                    crate::note!(
                        "[retrying ({}/{}) after {:.1}s: HTTP {} {}]",
                        attempt + 1,
                        retry.budget(transient),
                        delay.as_secs_f64(),
                        status.as_u16(),
                        crate::provider::retry::flatten_error_body(&body_text, 100),
                    );
                    crate::agent::worker_events::record_retry_wait(crate::provider::retry::status_category(status.as_u16()), crate::provider::Diagnostic::from_status(status.as_u16()), delay.as_secs(), attempt + 1);
                    crate::provider::timeline::retry_wait(
                        crate::diagnostics::Label::Anthropic,
                        diagnostics_request.id(),
                        tl_attempt_ids,
                        delay,
                        crate::provider::Diagnostic::from_status(status.as_u16()),
                    )
                    .await;
                    tl_request.retry();
                    attempt += 1;
                    continue 'retry;
                }
                Err(e) => {
                    let msg = super::redact_diagnostic(&e.to_string(), &self.api_key, &self.base_url);
                    let retryable = is_retryable_message(&msg);
                    let transient = is_transient_message(&msg) || e.is_connect() || e.is_timeout();
                    let delay = retry.delay_for(attempt, transient, None, rand01());
                    if !retryable
                        || !retry.should_retry(attempt, transient, started_at.elapsed(), delay)
                    {
                        let msg = super::request_error_detail(&e, &self.api_key, &self.base_url);
                        return Err(if e.is_builder() { format!("invalid provider request: {msg}") }
                            else if e.is_connect() && !e.is_timeout() { format!("provider connection failed: {msg}") }
                            else { format!("provider transport failed: {msg}") });
                    }
                    crate::note!(
                        "[retrying ({}/{}) after {:.1}s: {}]",
                        attempt + 1,
                        retry.budget(transient),
                        delay.as_secs_f64(),
                        truncate(&msg, 100),
                    );
                    crate::agent::worker_events::record_retry_wait("transport error", crate::provider::Diagnostic::from_transport(&crate::provider::request_error_detail(&e, &self.api_key, &self.base_url)), delay.as_secs(), attempt + 1);
                    crate::provider::timeline::retry_wait(
                        crate::diagnostics::Label::Anthropic,
                        diagnostics_request.id(),
                        tl_attempt_ids,
                        delay,
                        crate::provider::Diagnostic::from_transport(&crate::provider::request_error_detail(&e, &self.api_key, &self.base_url)),
                    )
                    .await;
                    tl_request.retry();
                    attempt += 1;
                    continue 'retry;
                }
            };

            // Headers arrived; the body gets an idle deadline between raw
            // chunks instead (heartbeats count): replies last minutes.
            let (byte_stream, tl_body) =
                crate::provider::sse::timeline_body(
                    crate::provider::sse::with_idle_timeout(
                        futures_util::TryStreamExt::map_err(
                            crate::provider::sse::observed_bytes(resp.bytes_stream(), crate::diagnostics::Label::Anthropic, diagnostics_request.id()),
                            |e| e.without_url(),
                        ),
                        self.idle_timeout,
                    ),
                    crate::provider::sse::body_span(tl_attempt_ids),
                );
            let mut sse = SseStream::with_max_event(byte_stream, crate::provider::sse::MAX_EVENT_BYTES);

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
                            crate::diagnostics::emit(crate::diagnostics::Metric::FinishGraceExpired, crate::diagnostics::Label::Anthropic, Default::default());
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
                        let msg = super::redact_diagnostic(&e.to_string(), &self.api_key, &self.base_url);
                        let t = is_transient_message(&msg);
                        if let (false, true, Some(delay)) = (
                            started,
                            is_retryable_message(&msg),
                            retry.next_delay(attempt, t, None, started_at.elapsed()),
                        ) {
                            crate::note!(
                                "[retrying ({}/{}) after {:.1}s: {}]",
                                attempt + 1,
                                retry.budget(t),
                                delay.as_secs_f64(),
                                truncate(&msg, 100),
                            );
                            crate::agent::worker_events::record_retry_wait("transport error", crate::provider::Diagnostic::from_transport(&msg), delay.as_secs(), attempt + 1);
                            crate::provider::timeline::retry_wait(
                                crate::diagnostics::Label::Anthropic,
                                diagnostics_request.id(),
                                tl_attempt_ids,
                                delay,
                                crate::provider::Diagnostic::from_transport(&msg),
                            )
                            .await;
                            tl_request.retry();
                            attempt += 1;
                            tl_body.fail();
                            continue 'retry;
                        }
                        tl_body.fail();
                        return Err(match e {
                            crate::provider::sse::SseError::Stream(_) => format!("provider transport failed: {}", super::scrub_error_text(&msg)),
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
                                let msg = super::redact_diagnostic(&msg, &self.api_key, &self.base_url);
                                let t = is_transient_message(&msg);
                        if let (false, true, Some(delay)) = (
                            started,
                            is_retryable_message(&msg),
                            retry.next_delay(attempt, t, None, started_at.elapsed()),
                        ) {
                                    crate::note!(
                                        "[retrying ({}/{}) after {:.1}s: {}]",
                                        attempt + 1,
                                        retry.budget(t),
                                        delay.as_secs_f64(),
                                        truncate(&msg, 100),
                                    );
                                    crate::agent::worker_events::record_retry_wait("transport error", crate::provider::Diagnostic::default(), delay.as_secs(), attempt + 1);
                                    crate::provider::timeline::retry_wait(
                                        crate::diagnostics::Label::Anthropic,
                                        diagnostics_request.id(),
                                        tl_attempt_ids,
                                        delay,
                                        crate::provider::Diagnostic::default(),
                                    )
                                    .await;
                                    tl_request.retry();
                                    attempt += 1;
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
                        if let (false, true, Some(delay)) = (
                            started,
                            is_retryable_message(&msg),
                            retry.next_delay(attempt, t, None, started_at.elapsed()),
                        ) {
                        crate::note!(
                            "[retrying ({}/{}) after {:.1}s: {}]",
                            attempt + 1,
                            retry.budget(t),
                            delay.as_secs_f64(),
                            truncate(&msg, 100),
                        );
                        crate::agent::worker_events::record_retry_wait("transport error", crate::provider::Diagnostic::default(), delay.as_secs(), attempt + 1);
                        crate::provider::timeline::retry_wait(
                            crate::diagnostics::Label::Anthropic,
                            diagnostics_request.id(),
                            tl_attempt_ids,
                            delay,
                            crate::provider::Diagnostic::default(),
                        )
                        .await;
                        tl_request.retry();
                        attempt += 1;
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
                    if let Some(u) = chunk.usage { wire_usage.merge(u); }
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
                let delay = retry.delay_for(attempt, true, None, rand01());
                if !started && retry.should_retry(attempt, true, started_at.elapsed(), delay) {
                    crate::note!(
                        "[retrying ({}/{}) after {:.1}s: stream closed before any data]",
                        attempt + 1,
                        retry.budget(true),
                        delay.as_secs_f64(),
                    );
                    crate::agent::worker_events::record_retry_wait("transport error", crate::provider::Diagnostic{ status: None, cause: Some(crate::provider::Cause::StreamClosed) }, delay.as_secs(), attempt + 1);
                    crate::provider::timeline::retry_wait(
                        crate::diagnostics::Label::Anthropic,
                        diagnostics_request.id(),
                        tl_attempt_ids,
                        delay,
                        crate::provider::Diagnostic{ status: None, cause: Some(crate::provider::Cause::StreamClosed) },
                    )
                    .await;
                    tl_request.retry();
                    attempt += 1;
                    continue 'retry;
                }
                return Err(crate::provider::cut_off_error(started_at.elapsed()));
            }
            final_usage = wire_usage.normalized();
            break 'retry;
        }
        diagnostics_request.finish(true);
        // The request completed: clear its retry marker immediately when a
        // retried try finally succeeded (design §2.2 rule 3) and close the
        // container span.
        if tl_request.try_ > 0 {
            tl::recovered(tl_request.req, tl_request.try_);
        }
        tl::request_completed(tl_request.req);
        tl_request_span.ok();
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
mod tests {
    use super::*;
    use crate::agent::context::ToolSpec;
    use crate::agent::loop_::Provider as _;
    use serde_json::json;

    fn tmp() -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("nanopi-anthropic-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn new_provider_has_id_anthropic() {
        let p = AnthropicProvider::new("http://x", "k", "claude-3");
        assert_eq!(p.id(), "anthropic");
    }

    /// Regression: a corporate LiteLLM-style gateway returned HTTP 200
    /// with an SSE `event: error` payload
    ///   {"error":"Claude API error","status":401,"details":"..."}
    /// The Anthropic parser silently skipped it (schema didn't match
    /// Anthropic's own `{"type":"error","error":{"message":"..."}}`),
    /// so the stream ended with no content and no Done — the user saw
    /// nothing printed at all. Fix: `extract_gateway_error` catches
    /// this shape and turns it into a real error the caller propagates.
    #[test]
    fn extract_gateway_error_recognizes_litellm_shape() {
        let v: Value =
            serde_json::from_str(r#"{"error":"Claude API error","status":401,"details":"nope"}"#)
                .unwrap();
        let msg = extract_gateway_error(&v).expect("should extract");
        assert!(msg.contains("Claude API error"));
        assert!(msg.contains("401"));
        assert!(msg.contains("nope"));
    }

    /// Same gateway shape but `details` is a JSON-encoded string
    /// carrying the real Anthropic error underneath (the actual case
    /// observed on 10.0.3.248 during smoke-testing). The extractor
    /// should peel one layer of JSON and surface the underlying
    /// message so the user sees "OAuth access token has expired"
    /// instead of a raw JSON blob.
    #[test]
    fn extract_gateway_error_unwraps_nested_details() {
        let v: Value = serde_json::from_str(r#"{
            "error":"Claude API error",
            "status":401,
            "details":"{\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"OAuth access token has expired.\"},\"request_id\":null}"
        }"#).unwrap();
        let msg = extract_gateway_error(&v).expect("should extract");
        assert!(
            msg.contains("OAuth access token has expired"),
            "expected inner Anthropic message to be surfaced: {msg}"
        );
    }

    /// Anthropic's own error shape must still work — this is the
    /// non-gateway happy path where the object under `error` has a
    /// `message`. Extractor should just pass it through.
    #[test]
    fn extract_gateway_error_handles_anthropic_native_shape() {
        let v: Value =
            serde_json::from_str(r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#)
                .unwrap();
        assert_eq!(extract_gateway_error(&v).as_deref(), Some("slow down"));
    }

    /// Non-error events (heartbeats, unknown types) must not trip a
    /// false positive — otherwise every unknown SSE event turns into
    /// a spurious error.
    #[test]
    fn extract_gateway_error_ignores_non_error_events() {
        let v: Value = serde_json::from_str(r#"{"type":"ping","time":123}"#).unwrap();
        assert_eq!(extract_gateway_error(&v), None);
        let v: Value = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(extract_gateway_error(&v), None);
    }

    #[test]
    fn build_request_serializes_system_messages_and_tools() {
        let mut ctx = Context::default();
        ctx.system = Some("be helpful".into());
        ctx.push_user_text("hi");
        ctx.tools.push(ToolSpec {
            name: "bash".into(),
            description: "shell".into(),
            parameters: json!({"type":"object"}),
        });
        let v = build_request(&ctx, "claude-3");
        assert_eq!(v["model"], "claude-3");
        assert_eq!(v["system"], "be helpful");
        assert_eq!(v["stream"], true);
        assert!(v["messages"].as_array().unwrap().len() == 1);
        assert_eq!(v["tools"][0]["name"], "bash");
    }

    #[test]
    fn xiaomi_flash_wire_cap_survives_thinking_override() {
        use crate::agent::thinking::ThinkingLevel;

        let base = "https://token-plan-cn.xiaomimimo.com/anthropic";
        let model = "mimo-v2.6-flash";
        let vendor = crate::vendor::pick_vendor(None, Some(base), model);
        assert_eq!(vendor.transport_for(base), crate::provider::ApiKind::Anthropic);
        let provider = AnthropicProvider::new(base, "unused", model).with_vendor(vendor);
        let mut ctx = Context::default();
        ctx.push_user_text("hi");

        let body = provider.request_body(&ctx);
        assert_eq!(body["max_tokens"], 32_768);
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("thinking").is_none());

        ctx.thinking = Some(ThinkingLevel::High);
        let body = provider.request_body(&ctx);
        assert_eq!(body["max_tokens"], 32_768);
        assert_eq!(body["reasoning_effort"], "high");
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn anthropic_wire_caps_keep_other_vendors_and_models_unchanged() {
        use crate::agent::thinking::ThinkingLevel;
        use crate::vendor::{AnthropicVendor, MinimaxVendor, XiaomiVendor};

        let mut ctx = Context::default();
        let anthropic = |model| {
            AnthropicProvider::new("http://x", "unused", model)
                .with_vendor(Box::new(AnthropicVendor))
        };
        let claude_budget = anthropic("claude-opus-4-5");
        let claude_adaptive = anthropic("claude-opus-4-7");
        let other_mimo = AnthropicProvider::new("http://x", "unused", "mimo-v2.5-pro")
            .with_vendor(Box::new(XiaomiVendor));
        let no_vendor = AnthropicProvider::new("http://x", "unused", "mimo-v2.6-flash");
        assert_eq!(claude_budget.request_body(&ctx)["max_tokens"], 4096);
        assert_eq!(claude_adaptive.request_body(&ctx)["max_tokens"], 64_000);
        assert_eq!(other_mimo.request_body(&ctx)["max_tokens"], 4096);
        assert_eq!(no_vendor.request_body(&ctx)["max_tokens"], 4096);

        ctx.thinking = Some(ThinkingLevel::Medium);
        let body = claude_budget.request_body(&ctx);
        assert_eq!(body["thinking"]["budget_tokens"], 8192);
        assert_eq!(body["max_tokens"], 8192 + 4096);
        let body = claude_adaptive.request_body(&ctx);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["max_tokens"], 64_000);
        assert_eq!(other_mimo.request_body(&ctx)["max_tokens"], 4096);

        let minimax = AnthropicProvider::new("http://x", "unused", "MiniMax-M2.7")
            .with_vendor(Box::new(MinimaxVendor));
        let body = minimax.request_body(&ctx);
        assert_eq!(body["thinking"]["budget_tokens"], 8192);
        assert_eq!(body["max_tokens"], 4096);
    }

    #[test]
    fn minimax_m3_wire_uses_model_specific_adaptive_controls_and_cap() {
        use crate::agent::thinking::ThinkingLevel;

        let base = "https://api.minimaxi.com/anthropic";
        let m3 = "MiniMax-M3";
        let flash = "minimax-m3.1-flash";
        for model in [m3, flash] {
            let vendor = crate::vendor::pick_vendor(None, Some(base), model);
            assert_eq!(vendor.transport_for(base), crate::provider::ApiKind::Anthropic);
            let provider = AnthropicProvider::new(base, "unused", model).with_vendor(vendor);
            let mut ctx = Context::default();
            let body = provider.request_body(&ctx);
            assert_eq!(body["max_tokens"], 32_768);
            assert!(body.get("thinking").is_none());
            assert!(body.get("output_config").is_none());

            for (level, effort) in [(ThinkingLevel::Medium, "medium"), (ThinkingLevel::Xhigh, "xhigh")] {
                ctx.thinking = Some(level);
                let body = provider.request_body(&ctx);
                assert_eq!(body["max_tokens"], 32_768);
                assert_eq!(body["thinking"], json!({"type": "adaptive"}));
                if model == flash {
                    assert_eq!(body["output_config"], json!({"effort": effort}));
                } else {
                    assert!(body.get("output_config").is_none());
                }
            }
        }
    }

    #[test]
    fn wire_message_start_extracts_message_id() {
        let json = r#"{"type":"message_start","message":{"id":"msg_abc","model":"claude-3"}}"#;
        let ev: WireEvent = serde_json::from_str(json).unwrap();
        assert_eq!(ev.kind, "message_start");
        assert_eq!(ev.message.unwrap().id.unwrap(), "msg_abc");
    }

    #[test]
    fn wire_text_delta_extracted() {
        let json = r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}"#;
        let ev: WireEvent = serde_json::from_str(json).unwrap();
        let delta = ev.delta.unwrap();
        assert_eq!(delta.kind.as_deref(), Some("text_delta"));
        assert_eq!(delta.text.as_deref(), Some("hello"));
    }

    #[test]
    fn wire_input_json_delta_accumulates() {
        let json = r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"command\":"}}"#;
        let ev: WireEvent = serde_json::from_str(json).unwrap();
        let delta = ev.delta.unwrap();
        assert_eq!(delta.kind.as_deref(), Some("input_json_delta"));
        assert!(delta.partial_json.unwrap().contains("command"));
    }

    #[test]
    fn build_request_omits_thinking_block_when_off() {
        let ctx = Context::default();
        let v = build_request(&ctx, "claude-opus-4-7");
        assert!(v.get("thinking").is_none());
    }

    #[test]
    fn build_request_includes_thinking_when_set_and_model_supports() {
        let mut ctx = Context::default();
        ctx.thinking = Some(crate::agent::thinking::ThinkingLevel::Medium);
        // An older model: a token budget.
        let v = build_request(&ctx, "claude-opus-4-5");
        let t = v.get("thinking").expect("thinking block should be present");
        assert_eq!(t["type"], "enabled");
        assert_eq!(t["budget_tokens"], 8192); // medium
                                              // max_tokens must exceed the budget or Anthropic will reject.
        assert!(v["max_tokens"].as_u64().unwrap() > 8192);
        // A current one: adaptive thinking + effort, never budget_tokens.
        let v = build_request(&ctx, "claude-opus-5-5");
        assert_eq!(v["thinking"], serde_json::json!({"type": "adaptive"}));
        assert_eq!(v["output_config"]["effort"], "medium");
        assert_eq!(v["max_tokens"], crate::agent::thinking::ADAPTIVE_MAX_TOKENS);
    }

    /// No level set: nothing about thinking is sent, but an adaptive
    /// model still gets room to think and answer.
    #[test]
    fn effort_model_without_a_level_gets_room_but_no_thinking_fields() {
        let ctx = Context::default();
        let v = build_request(&ctx, "claude-opus-5-5");
        assert!(v.get("thinking").is_none());
        assert!(v.get("output_config").is_none());
        assert_eq!(v["max_tokens"], crate::agent::thinking::ADAPTIVE_MAX_TOKENS);
        let v = build_request(&ctx, "claude-opus-4-5");
        assert_eq!(v["max_tokens"], 4096, "older models unchanged");
    }

    #[test]
    fn build_request_skips_thinking_for_unsupported_model() {
        let mut ctx = Context::default();
        ctx.thinking = Some(crate::agent::thinking::ThinkingLevel::High);
        let v = build_request(&ctx, "claude-haiku-4-5");
        // Haiku doesn't support extended thinking → block must not be sent.
        assert!(v.get("thinking").is_none());
    }

    #[test]
    fn tool_result_with_images_on_vision_model_emits_content_array() {
        let mut ctx = Context::default();
        ctx.push_tool_result_with_images(
            "call_1",
            "Read image file [image/png]",
            false,
            vec![crate::tool::ImageAttachment {
                media_type: "image/png".into(),
                data_base64: "AAAA".into(),
            }],
        );
        let v = build_request(&ctx, "claude-opus-4-7");
        let msgs = v["messages"].as_array().unwrap();
        let tr = msgs
            .iter()
            .flat_map(|m| m["content"].as_array())
            .flatten()
            .find(|b| b["type"] == "tool_result")
            .expect("tool_result block present");
        let inner = tr["content"]
            .as_array()
            .expect("content array on multimodal");
        assert_eq!(inner[0]["type"], "text");
        assert_eq!(inner[0]["text"], "Read image file [image/png]");
        assert_eq!(inner[1]["type"], "image");
        assert_eq!(inner[1]["source"]["type"], "base64");
        assert_eq!(inner[1]["source"]["media_type"], "image/png");
        assert_eq!(inner[1]["source"]["data"], "AAAA");
    }

    #[test]
    fn tool_result_with_images_on_text_model_downgrades_to_placeholder() {
        let mut ctx = Context::default();
        ctx.push_tool_result_with_images(
            "call_1",
            "Read image file [image/png]",
            false,
            vec![crate::tool::ImageAttachment {
                media_type: "image/png".into(),
                data_base64: "AAAA".into(),
            }],
        );
        // Made-up id nobody supports — supports_vision returns false.
        let v = build_request(&ctx, "some-text-only-model-2100");
        let msgs = v["messages"].as_array().unwrap();
        let tr = msgs
            .iter()
            .flat_map(|m| m["content"].as_array())
            .flatten()
            .find(|b| b["type"] == "tool_result")
            .unwrap();
        let text = tr["content"].as_str().expect("downgraded to string");
        assert!(text.contains("image omitted"), "got {text:?}");
        // Original text preserved for context.
        assert!(text.contains("image/png"), "got {text:?}");
    }

    #[test]
    fn tool_result_without_images_still_emits_string_content() {
        let mut ctx = Context::default();
        ctx.push_tool_result("call_1", "ok", false);
        let v = build_request(&ctx, "claude-opus-4-7");
        let msgs = v["messages"].as_array().unwrap();
        let tr = msgs
            .iter()
            .flat_map(|m| m["content"].as_array())
            .flatten()
            .find(|b| b["type"] == "tool_result")
            .unwrap();
        // Compact string form — no unnecessary array wrapping.
        assert_eq!(tr["content"], "ok");
    }

    #[test]
    fn tool_result_block_serializes_with_is_error() {
        let mut ctx = Context::default();
        ctx.push_tool_result("call_1", "ok", false);
        ctx.push_tool_result("call_2", "err", true);
        let v = build_request(&ctx, "claude-3");
        let msgs = v["messages"].as_array().unwrap();
        // Both tool results land in user messages with tool_result blocks.
        let tool_blocks: Vec<_> = msgs
            .iter()
            .filter(|m| m["role"] == "user")
            .filter_map(|m| m["content"].as_array())
            .flatten()
            .filter(|b| b["type"] == "tool_result")
            .collect();
        assert_eq!(tool_blocks.len(), 2);
        assert_eq!(tool_blocks[0]["tool_use_id"], "call_1");
        assert_eq!(tool_blocks[0]["is_error"], false);
        assert_eq!(tool_blocks[1]["tool_use_id"], "call_2");
        assert_eq!(tool_blocks[1]["is_error"], true);
        let _ = std::fs::remove_dir_all(&tmp()); // silence unused warning
    }

    /// A parallel batch's results must arrive as ONE user message
    /// holding one `tool_result` block per call.
    ///
    /// The test above flattens content across every user message, so it
    /// is satisfied by either shape and could not see this. Emitting a
    /// user message per result made Anthropic merge the consecutive user
    /// turns and then reject the merge —
    /// "each tool_use must have a single result. Found multiple
    /// `tool_result` blocks with id: ..." — so every batch of two or
    /// more tools failed after the tools had already run. Assert the
    /// message COUNT and the per-message block count, which is the part
    /// that distinguishes the two shapes.
    #[test]
    fn a_parallel_batch_of_tool_results_rides_in_one_user_message() {
        let mut ctx = Context::default();
        ctx.push_tool_result("call_1", "first", false);
        ctx.push_tool_result("call_2", "second", false);
        let v = build_request(&ctx, "claude-3");
        let msgs = v["messages"].as_array().unwrap();

        let user_msgs: Vec<_> = msgs.iter().filter(|m| m["role"] == "user").collect();
        assert_eq!(
            user_msgs.len(),
            1,
            "two results answering one turn must not become two user messages: {msgs:?}"
        );
        let blocks = user_msgs[0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2, "both results belong in one array: {blocks:?}");
        assert_eq!(blocks[0]["tool_use_id"], "call_1");
        assert_eq!(blocks[1]["tool_use_id"], "call_2");
    }

    /// The coalescing must not glue a tool result onto an ordinary user
    /// message. Only a run of tool results merges; a real user turn
    /// stays its own message, or the model loses the turn boundary.
    #[test]
    fn a_tool_result_does_not_merge_into_a_plain_user_message() {
        let mut ctx = Context::default();
        ctx.push_user_text("hello");
        ctx.push_tool_result("call_1", "ok", false);
        let v = build_request(&ctx, "claude-3");
        let msgs = v["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2, "user text and tool result stay separate: {msgs:?}");
        assert_eq!(msgs[0]["content"], "hello");
        assert_eq!(msgs[1]["content"][0]["type"], "tool_result");
    }
}

#[cfg(test)]
mod cache_usage_tests {
    use super::*;

    #[test]
    fn cumulative_usage_preserves_uncached_input_and_excludes_writes_from_hits() {
        let parse = |body| serde_json::from_str::<WireUsage>(body).unwrap();
        let mut w = parse(r#"{"input_tokens":60,"cache_read_input_tokens":0,"cache_creation_input_tokens":20}"#);
        assert_eq!(w.normalized().cache_sample.unwrap().hits, 0);
        w.merge(parse(r#"{"output_tokens":5,"cache_read_input_tokens":20}"#));
        w.merge(parse(r#"{"output_tokens":12}"#));
        let u = w.normalized();
        assert_eq!((u.input_tokens, u.output_tokens, u.cache_write_tokens), (100, 12, 20));
        let sample = u.cache_sample.unwrap();
        assert_eq!((sample.hits, sample.input), (20, 100));
        assert!(parse(r#"{"input_tokens":100,"cache_creation_input_tokens":5}"#).normalized().cache_sample.is_none());
    }

    /// A refused connection must say WHY it failed (the reqwest source
    /// chain), not just "error sending request".
    #[tokio::test]
    async fn connect_failure_reports_underlying_cause() {
        use crate::provider::Provider;
        let p = AnthropicProvider::new("http://127.0.0.1:1", "sk-secret-fixture", "m")
            .with_client(reqwest::Client::builder().no_proxy().build().unwrap());
        let (tx, _rx) = mpsc::channel(8);
        let err = Provider::stream_turn(&p, &Context::default(), tx).await.unwrap_err();
        assert!(err.starts_with("provider connection failed: "), "{err}");
        assert!(err.to_ascii_lowercase().contains("refused"), "missing cause: {err}");
        assert!(!err.contains("sk-secret-fixture"), "{err}");
    }

    // Body span outcomes over a loopback gateway: the timeline must record
    // a reply that ended on the protocol's terms as `ok`, not `cancelled`.
    use crate::agent::worker_timeline::Outcome;
    use crate::provider::sse::{test_body_ends as body_ends, test_serve_sse as serve};
    use crate::provider::Provider;

    const START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":3}}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n";
    const STOP_REASON: &str = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n";
    const MESSAGE_STOP: &str = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    fn leak(parts: &[&str]) -> &'static str {
        Box::leak(parts.concat().into_boxed_str())
    }

    fn provider(base: &str) -> AnthropicProvider {
        let mut p = AnthropicProvider::new(base, "k", "m")
            .with_client(reqwest::Client::builder().no_proxy().build().unwrap());
        p.retry = crate::provider::retry::RetryConfig { max_attempts: 0, transient_max_attempts: 0, ..Default::default() };
        p
    }

    async fn turn(p: &AnthropicProvider) -> Result<Usage, String> {
        let (tx, _rx) = mpsc::channel(64);
        Provider::stream_turn(p, &Context::default(), tx).await
    }

    /// `message_stop` with the connection still open: the adapter stops
    /// reading and the body span ends `ok` with the bytes received.
    #[tokio::test]
    async fn body_span_message_stop_ends_body_ok() {
        let body = leak(&[START, STOP_REASON, MESSAGE_STOP]);
        let p = provider(&serve(body, true).await);
        let (res, ends) = body_ends(tokio::time::timeout(std::time::Duration::from_secs(10), turn(&p))).await;
        res.expect("returns at message_stop").expect("reply ok");
        assert_eq!(ends, vec![(Outcome::Ok, Some(body.len() as u64))]);
    }

    /// `stop_reason`, then a gateway that never closes: the grace runs
    /// out and the reply (and its body span) is complete.
    #[tokio::test]
    async fn body_span_stop_reason_then_grace_ends_body_ok() {
        let body = leak(&[START, STOP_REASON]);
        let p = provider(&serve(body, true).await);
        let (res, ends) = body_ends(turn(&p)).await;
        res.expect("reply ok");
        assert_eq!(ends, vec![(Outcome::Ok, Some(body.len() as u64))]);
    }

    /// Closed before any stop marker: a cut-off reply, never `ok`.
    #[tokio::test]
    async fn body_span_cut_before_stop_is_not_ok() {
        let p = provider(&serve(START, false).await);
        let (res, ends) = body_ends(turn(&p)).await;
        assert!(res.is_err(), "a cut-off reply is an error");
        assert_eq!(ends.len(), 1, "{ends:?}");
        assert_eq!(ends[0].0, Outcome::Error);
    }

    /// The caller drops the request mid-body (user cancel): `cancelled`.
    #[tokio::test]
    async fn body_span_dropped_mid_body_stays_cancelled() {
        let p = provider(&serve(START, true).await);
        let (res, ends) = body_ends(tokio::time::timeout(std::time::Duration::from_millis(500), turn(&p))).await;
        assert!(res.is_err(), "still reading when dropped");
        assert_eq!(ends.iter().map(|e| e.0).collect::<Vec<_>>(), vec![Outcome::Cancelled]);
    }

    const ERROR_HEAD: &str = "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n";

    /// An HTTP error body is read only up to `ERROR_BODY_CAP`: a gateway
    /// that streams a huge error page and never closes cannot hang the
    /// turn (or grow memory) waiting for its end.
    #[tokio::test]
    async fn error_body_is_read_up_to_the_cap_only() {
        let body: &'static str = Box::leak("x".repeat(crate::provider::ERROR_BODY_CAP * 2).into_boxed_str());
        let base = crate::provider::sse::test_serve_raw(vec![(ERROR_HEAD, body)], true).await;
        let p = provider(&base);
        let res = tokio::time::timeout(std::time::Duration::from_secs(10), turn(&p))
            .await
            .expect("an endless error body must not hang the turn");
        let err = res.unwrap_err();
        assert!(err.starts_with("HTTP 500: "), "{err}");
    }

    /// One SSE event larger than the per-event cap is a stream error, not
    /// an unbounded buffer.
    #[tokio::test]
    async fn oversized_sse_event_is_a_stream_error() {
        let big = format!("data: {}", "x".repeat(crate::provider::sse::MAX_EVENT_BYTES + 1024));
        let body: &'static str = Box::leak(big.into_boxed_str());
        let mut p = provider(&serve(body, true).await);
        p.idle_timeout = Some(std::time::Duration::from_secs(5));
        let (res, ends) = body_ends(tokio::time::timeout(std::time::Duration::from_secs(30), turn(&p))).await;
        let err = res.expect("bounded").unwrap_err();
        assert!(err.contains("larger than"), "{err}");
        assert_eq!(ends.iter().map(|e| e.0).collect::<Vec<_>>(), vec![Outcome::Error]);
    }

    /// `tool_use` blocks get the same treatment as OpenAI tool calls: a
    /// missing id becomes `call_{index}` (instead of the call vanishing),
    /// gateway-mangled names are normalized, and an empty name surfaces
    /// as `unknown`.
    #[tokio::test]
    async fn tool_use_without_id_gets_a_synthetic_id_and_normalized_name() {
        const TOOLS: &str = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"name\":\"Bash_tool\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\\\"ls\\\"}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_2\",\"name\":\"\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let p = provider(&serve(TOOLS, false).await);
        let (tx, mut rx) = mpsc::channel(64);
        Provider::stream_turn(&p, &Context::default(), tx).await.expect("reply ok");
        let mut calls = Vec::new();
        while let Some(ev) = rx.recv().await {
            if let AgentEvent::ToolCall { call, .. } = ev {
                calls.push((call.id, call.name, call.arguments));
            }
        }
        assert_eq!(
            calls,
            vec![
                ("call_1".to_string(), "bash".to_string(), serde_json::json!({"command": "ls"})),
                ("toolu_2".to_string(), "unknown".to_string(), serde_json::json!({})),
            ]
        );
    }
}
