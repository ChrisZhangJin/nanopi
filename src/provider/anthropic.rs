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
use crate::provider::stream_retry::{self, Decoded, Endpoint, Failure, Protocol};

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
    /// Account override for image input; `None` = by model
    /// (`agent::thinking::supports_vision`).
    pub vision: Option<bool>,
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
            vision: None,
            observed_prefix: Default::default(),
        }
    }

    pub(crate) fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = client;
        self
    }

    /// Account override for image input (`None` = by model).
    pub fn with_vision(mut self, vision: Option<bool>) -> Self {
        self.vision = vision;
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
        let mut body = build_request_with(ctx, &self.model, cache, self.vision);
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
    build_request_with(ctx, model, cache, None)
}

/// [`build_request`] with the account's image-input override (`None` = by
/// model).
fn build_request_with<'a>(
    ctx: &'a Context,
    model: &'a str,
    cache: bool,
    vision: Option<bool>,
) -> serde_json::Value {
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
                let vision_ok =
                    vision.unwrap_or_else(|| crate::agent::thinking::supports_vision(model));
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
        let turn = Turn {
            provider: self,
            body: &body,
        };
        let usage = stream_retry::run(&turn, append, &tx).await?;
        if !append {
            self.observed_prefix
                .record((&self.base_url, &self.api_key), &body);
        }
        Ok(usage)
    }
}

/// One request on the shared stream driver: Anthropic's request and wording.
struct Turn<'a> {
    provider: &'a AnthropicProvider,
    body: &'a Value,
}

impl Protocol for Turn<'_> {
    type Decoder = Decoder;
    type Error = String;

    fn label(&self) -> crate::diagnostics::Label {
        crate::diagnostics::Label::Anthropic
    }

    fn endpoint(&self) -> Endpoint<'_> {
        let p = self.provider;
        Endpoint {
            model: &p.model,
            api_key: &p.api_key,
            base_url: &p.base_url,
            retry: &p.retry,
            header_timeout: p.header_timeout,
            idle_timeout: p.idle_timeout,
        }
    }

    fn request(&self) -> reqwest::RequestBuilder {
        let p = self.provider;
        p.client
            .post(format!("{}/v1/messages", p.base_url.trim_end_matches('/')))
            .header("x-api-key", &p.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .json(self.body)
    }

    fn body_error(&self, e: reqwest::Error) -> String {
        e.to_string()
    }

    fn decoder(&self) -> Decoder {
        Decoder::default()
    }

    fn error(&self, failure: Failure) -> String {
        let p = self.provider;
        match failure {
            Failure::SendTimeout(text) => {
                format!("provider transport failed: send timeout: {text}")
            }
            Failure::Status { status, raw, clean } => {
                format!(
                    "HTTP {status}: {}",
                    super::http_diagnostic(status, &raw, &clean)
                )
            }
            Failure::Send(e) => {
                let msg = super::request_error_detail(&e, &p.api_key, &p.base_url);
                if e.is_builder() {
                    format!("invalid provider request: {msg}")
                } else if e.is_connect() && !e.is_timeout() {
                    format!("provider connection failed: {msg}")
                } else {
                    format!("provider transport failed: {msg}")
                }
            }
            Failure::Stream(msg) => {
                format!(
                    "provider transport failed: {}",
                    super::scrub_error_text(&msg)
                )
            }
            Failure::Sse(msg) | Failure::CutOff(msg) => msg,
            Failure::Json(e) => e.to_string(),
            Failure::Gateway(msg) => format!("gateway: {msg}"),
            Failure::Api(msg) => format!("api: {msg}"),
        }
    }
}

/// Anthropic's SSE choreography for one try. Fresh per try.
#[derive(Default)]
struct Decoder {
    /// Per-block state for accumulating tool_use partial_json.
    pending: std::collections::HashMap<u32, PendingAnthropicTool>,
    emitted_call_ids: std::collections::HashSet<String>,
    started: bool,
    wire_usage: WireUsage,
}

impl stream_retry::Decoder for Decoder {
    fn decode(&mut self, data: &str, out: &mut Vec<AgentEvent>) -> Decoded {
        let chunk: WireEvent = match serde_json::from_str(data) {
            Ok(c) => c,
            Err(_) => {
                // Non-Anthropic-shape payload. Before dropping it, check
                // for a gateway-wrapped error — several proxies (e.g.
                // corporate LiteLLM setups) return HTTP 200 with an SSE
                // `event: error` whose data uses a schema Anthropic never
                // emits, like {"error":"...","status":401,"details":"..."}.
                // Without this catch, the whole stream ends silently.
                if let Ok(v) = serde_json::from_str::<Value>(data) {
                    if let Some(msg) = extract_gateway_error(&v) {
                        return Decoded::Error(Failure::Gateway(msg));
                    }
                }
                return Decoded::Continue;
            }
        };
        if let Some(err) = chunk.error {
            return Decoded::Error(Failure::Api(err.message));
        }
        if !self.started {
            self.started = true;
            let id = match chunk.message {
                Some(msg) => {
                    if let Some(u) = msg.usage {
                        self.wire_usage.merge(u);
                    }
                    msg.id.unwrap_or_else(|| "msg".into())
                }
                None => "msg".into(),
            };
            out.push(AgentEvent::Start { message_id: id });
        }
        match chunk.kind.as_str() {
            "content_block_start" => {
                if let Some(cb) = chunk.content_block {
                    if cb.kind == "tool_use" {
                        let entry = self.pending.entry(chunk.index).or_insert_with(|| {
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
                                out.push(AgentEvent::TextDelta {
                                    content_index: chunk.index,
                                    text: t,
                                });
                            }
                        }
                        Some("thinking_delta") => {
                            if let Some(t) = delta.text {
                                out.push(AgentEvent::ThinkingDelta {
                                    content_index: chunk.index,
                                    text: t,
                                });
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(p) = delta.partial_json {
                                if let Some(entry) = self.pending.get_mut(&chunk.index) {
                                    entry.args_buf.push_str(&p);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_stop" => {
                if let Some(entry) = self.pending.remove(&chunk.index) {
                    // Same rules as the OpenAI adapter's
                    // `drain_tool_calls`: a block without an id gets
                    // `call_{index}` instead of vanishing, a missing/empty
                    // name surfaces as `unknown`, and gateway-mangled names
                    // (`Bash_tool`) are normalized at the source.
                    let id = entry.id.unwrap_or_else(|| format!("call_{}", chunk.index));
                    if !self.emitted_call_ids.contains(&id) {
                        self.emitted_call_ids.insert(id.clone());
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
                        out.push(AgentEvent::ToolCall {
                            content_index: chunk.index,
                            call: ToolCall {
                                id,
                                name,
                                arguments: args,
                            },
                        });
                    }
                }
            }
            "message_delta" => {
                if let Some(u) = chunk.usage {
                    self.wire_usage.merge(u);
                }
                if let Some(sr) = chunk.delta.and_then(|d| d.stop_reason) {
                    let finish = match sr.as_str() {
                        "end_turn" | "stop_sequence" => FinishReason::Stop,
                        "tool_use" => FinishReason::ToolCalls,
                        "max_tokens" => FinishReason::Length,
                        _ => FinishReason::Unknown,
                    };
                    out.push(AgentEvent::Done {
                        finish_reason: finish,
                        usage: self.wire_usage.normalized(),
                    });
                    return Decoded::Finished;
                }
            }
            // Done was already emitted via message_delta; this is the
            // protocol's last event.
            "message_stop" => return Decoded::End,
            _ => {}
        }
        Decoded::Continue
    }

    fn finish(&mut self, _out: &mut Vec<AgentEvent>) -> Usage {
        self.wire_usage.normalized()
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
