//! OpenAI-compatible provider adapter.
//!
//! Speaks the de-facto standard: `POST {base_url}/chat/completions` with
//! `stream: true`, consuming SSE `data: {json}` chunks. Works with
//! OpenAI, DeepSeek, ollama, vLLM, Azure OpenAI Responses, etc.
//!
//! See `docs/v0.5-research.md` §1 for the wire format comparison.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::sync::mpsc;

use crate::agent::context::Context;
use crate::event::{AgentEvent, FinishReason, ToolCall, Usage};
use crate::provider::stream_retry::{self, Decoded, Endpoint, Failure, Protocol};
use crate::provider::think_tags::{InlineThinkSplitter, Segment};

#[derive(Debug, Error)]
pub enum OpenAiError {
    #[error("provider transport failed: {0}")]
    Transport(String),
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("provider returned status {status}: {body}")]
    Status { status: u16, body: String },
    #[error("SSE parse error: {0}")]
    Sse(String),
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("API error in stream: {0}")]
    Api(String),
}

/// One chunk from the OpenAI streaming response. We only model the fields
/// we actually use; the rest is left as `serde_json::Value`.
#[derive(Debug, Deserialize)]
struct WireChunk {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    choices: Vec<WireChoice>,
    #[serde(default)]
    usage: Option<WireUsage>,
    /// Some providers put an error here even with HTTP 200.
    #[serde(default)]
    error: Option<WireError>,
}

#[derive(Debug, Deserialize)]
struct WireChoice {
    #[serde(default)]
    index: u32,
    #[serde(default)]
    delta: WireDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct WireDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    /// `deserialize_with` rather than a bare `default`: some gateways
    /// (Xiaomi MiMo, notably) send an explicit `"tool_calls": null` on
    /// every text-only chunk. `default` only covers an *absent* field,
    /// so a literal null aborted the whole stream with "invalid type:
    /// null, expected a sequence".
    #[serde(default, deserialize_with = "null_as_empty_vec")]
    tool_calls: Vec<WireToolCall>,
}

/// Treat `null` as an empty list. See `WireDelta::tool_calls`.
fn null_as_empty_vec<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(d)?.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
struct WireToolCall {
    #[serde(default)]
    index: Option<u32>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<WireToolCallFunc>,
    /// Some providers stream `arguments` directly on the tool_call.
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct WireToolCallFunc {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct WireUsage {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
    /// OpenAI's prompt_tokens_details.cached_tokens (some providers use flat).
    #[serde(default)]
    cached_tokens: Option<u32>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    /// LiteLLM also mirrors the Anthropic counters at the top level.
    #[serde(default)]
    cache_read_input_tokens: Option<u32>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u32>,
    /// LiteLLM's cache-write count; `cache_creation_tokens` is its
    /// synonym (both are kept in sync by LiteLLM).
    #[serde(default)]
    cache_write_tokens: Option<u32>,
    #[serde(default)]
    cache_creation_tokens: Option<u32>,
}

impl WireUsage {
    /// `prompt_tokens` already includes cache reads and writes on
    /// LiteLLM (docs/design/claude-prompt-cache.md §1.3), so it is the
    /// input count as is — unlike the native Anthropic usage.
    fn normalized(&self) -> Usage {
        let details = self.prompt_tokens_details.as_ref();
        let cached = details
            .and_then(|d| d.cached_tokens)
            .or(self.cached_tokens)
            .or(self.cache_read_input_tokens);
        let written = details
            .and_then(|d| d.cache_write_tokens)
            .or_else(|| details.and_then(|d| d.cache_creation_tokens))
            .or(self.cache_creation_input_tokens);
        Usage {
            input_tokens: self.prompt_tokens,
            output_tokens: self.completion_tokens,
            cache_read_tokens: cached.unwrap_or_default(),
            cache_write_tokens: written.unwrap_or_default(),
            cache_sample: cached
                .filter(|&hits| self.prompt_tokens > 0 && hits <= self.prompt_tokens)
                .map(|hits| crate::event::CacheSample {
                    hits: hits.into(),
                    input: self.prompt_tokens.into(),
                }),
        }
    }
}

/// Gateways send errors mid-stream in one of two shapes:
///   { "error": { "message": "..." } }   (OpenAI convention)
///   { "error": "..." }                   (some proxies flatten it)
/// This untagged enum accepts either.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum WireError {
    Struct { message: String },
    Flat(String),
}

impl WireError {
    fn message(&self) -> &str {
        match self {
            WireError::Struct { message } => message,
            WireError::Flat(s) => s,
        }
    }
}

/// Try to extract a human-readable message from a provider error body.
/// Accepts:
///   - raw JSON:      {"error": {"message": "..."}} or {"error": "..."}
///   - SSE payload:   `event: error\ndata: {"type":"error","error":{"message":"..."}}`
/// Returns None if nothing matches (caller falls back to the raw body).
fn extract_error_message(body: &str) -> Option<String> {
    // Case 1: whole body is JSON.
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body.trim()) {
        if let Some(m) = json_error_message(&v) {
            return Some(m);
        }
    }
    // Case 2: SSE — find the first `data:` line that parses as JSON with
    // an error field.
    for line in body.lines() {
        let Some(payload) = line.strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) else {
            continue;
        };
        if let Some(m) = json_error_message(&v) {
            return Some(m);
        }
    }
    None
}

fn json_error_message(v: &serde_json::Value) -> Option<String> {
    let err = v.get("error")?;
    if let Some(s) = err.as_str() {
        return Some(s.to_string());
    }
    if let Some(m) = err.get("message").and_then(|x| x.as_str()) {
        return Some(m.to_string());
    }
    err.get("type").and_then(|x| x.as_str()).map(String::from)
}

/// Undo the OpenAI-compat-gateway rewrite that turns Anthropic
/// `tool_use.name = "bash"` into `"Bash_tool"` in the SSE
/// `chat.completion.chunk.delta.tool_calls[].function.name` field.
/// Passes already-canonical names through unchanged.
///
/// Delegates to [`crate::tool::normalize_tool_name`] so this and
/// `ToolRegistry::canonical_name` cannot disagree. They used to be
/// separate copies of the same rule, and drifted as soon as MCP added
/// an exception to it — this path kept stripping unconditionally, so an
/// MCP tool genuinely named `search_tool` arrived here as
/// `mcp__github__search_tool`, left as `mcp__github__search`, and the
/// registry then matched a *different* tool exactly and ran it.
pub(super) fn normalize_mangled_tool_name(name: &str) -> String {
    crate::tool::normalize_tool_name(name)
}

/// The OpenAI-compatible provider.
pub struct OpenAiProvider {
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
    /// v0.9.3: optional vendor for reasoning_effort / thinking-block
    /// emission. If `None`, request body omits reasoning params.
    pub vendor: Option<Box<dyn crate::vendor::Vendor>>,
    /// Route `delta.content` through `InlineThinkSplitter`, reclassifying
    /// a LEADING `<think>…</think>` span as `ThinkingDelta` instead of
    /// `TextDelta` (see `provider::think_tags` for the position rule).
    /// On by default for every vendor on the OpenAI wire — `<think>` is a
    /// model-level convention, not a vendor-specific one, so there's no
    /// vendor gate here anymore. Overridable via `with_inline_think` (the
    /// `Config::inline_think_tags` escape hatch): `Some(false)` disables
    /// splitting entirely, `Some(true)` is a no-op (already the default).
    pub split_inline_think: bool,
    /// Account override for Claude prompt-cache breakpoints; `None` =
    /// by model (`provider::prompt_cache_enabled`).
    pub prompt_cache: Option<bool>,
    /// Account override for image input; `None` = by model
    /// (`agent::thinking::supports_vision`).
    pub vision: Option<bool>,
    observed_prefix: crate::agent::provider_prefix::ObservedPrefix,
}

impl OpenAiProvider {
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
            split_inline_think: true,
            prompt_cache: None,
            vision: None,
            observed_prefix: Default::default(),
        }
    }

    pub(crate) fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = client;
        self
    }

    /// v0.9.3: attach a vendor. `split_inline_think` is no longer set
    /// from the vendor (see the position rule in `provider::think_tags`)
    /// — it's already on by default from `new()`.
    pub fn with_vendor(mut self, vendor: Box<dyn crate::vendor::Vendor>) -> Self {
        self.vendor = Some(vendor);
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

    /// Config escape hatch for `split_inline_think`: `Config::inline_think_tags`.
    pub fn with_inline_think(mut self, on: bool) -> Self {
        self.split_inline_think = on;
        self
    }
}

#[derive(Debug, Clone, Serialize)]
struct WireRequest<'a> {
    model: &'a str,
    messages: Vec<WireMessage>,
    stream: bool,
    /// Without `include_usage`, OpenAI-compatible servers omit the
    /// `usage` block from streamed replies and the ↑/↓ counters stay 0.
    stream_options: WireStreamOptions,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool>,
}

#[derive(Debug, Clone, Serialize)]
struct WireStreamOptions {
    include_usage: bool,
}

#[derive(Debug, Clone, Serialize)]
struct WireMessage {
    role: String,
    /// OpenAI accepts either a string (text-only) OR a content array
    /// with `{type:"text",...}` and `{type:"image_url",...}` blocks
    /// (multimodal, user-role only). Using `Value` here so both
    /// shapes serialize naturally.
    content: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    /// For assistant messages that include tool_calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<WireAssistantToolCall>>,
    /// Message-level prompt-cache breakpoint. Only for string content:
    /// LiteLLM drops a message-level mark on array content, so there it
    /// goes on the last text part instead (see `mark_last_message`).
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
struct WireAssistantToolCall {
    id: String,
    #[serde(rename = "type")]
    kind: String, // "function"
    function: WireAssistantFunction,
}

#[derive(Debug, Clone, Serialize)]
struct WireAssistantFunction {
    name: String,
    arguments: String, // JSON-encoded
}

#[derive(Debug, Clone, Serialize)]
struct WireTool {
    #[serde(rename = "type")]
    kind: String, // "function"
    function: WireToolFunction,
    /// Prompt-cache breakpoint; set on the last tool only.
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
struct WireToolFunction {
    name: String,
    description: String,
    parameters: Value,
}

#[cfg(test)]
fn build_request<'a>(ctx: &'a Context, model: &'a str, cache: bool) -> WireRequest<'a> {
    build_request_with(ctx, model, cache, None)
}

/// Translate a `Context` into the wire-format OpenAI request body.
///
/// `cache` adds the three Claude prompt-cache breakpoints
/// (docs/design/claude-prompt-cache.md §4.1): the last tool, the end of
/// the system prompt (sent as a text part), and the last message. With
/// `cache` off the body is exactly what it was before breakpoints.
///
/// `vision` is the account's image-input override (`None` = by model).
fn build_request_with<'a>(
    ctx: &'a Context,
    model: &'a str,
    cache: bool,
    vision: Option<bool>,
) -> WireRequest<'a> {
    let mut messages: Vec<WireMessage> = Vec::new();

    // OpenAI puts system in the messages array as role:system.
    if let Some(sys) = &ctx.system {
        messages.push(WireMessage {
            role: "system".into(),
            content: if cache {
                json!([{"type": "text", "text": sys, "cache_control": crate::provider::cache_marker()}])
            } else {
                json!(sys)
            },
            tool_call_id: None,
            tool_calls: None,
            cache_control: None,
        });
    }

    for m in &ctx.messages {
        match m {
            crate::agent::context::ContextMessage::User { content } => {
                // Simplification: concatenate text blocks. Image blocks
                // aren't supported in v0.5.
                let text = content
                    .iter()
                    .filter_map(|b| match b {
                        crate::agent::context::ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                messages.push(WireMessage {
                    role: "user".into(),
                    content: json!(text),
                    tool_call_id: None,
                    tool_calls: None,
                    cache_control: None,
                });
            }
            crate::agent::context::ContextMessage::Assistant { content } => {
                let mut text = String::new();
                let mut tool_calls = Vec::new();
                for b in content {
                    match b {
                        crate::agent::context::AssistantBlock::Text { text: t } => text.push_str(t),
                        crate::agent::context::AssistantBlock::Thinking { .. } => {} // skip
                        crate::agent::context::AssistantBlock::ToolCall { call } => {
                            tool_calls.push(WireAssistantToolCall {
                                id: call.id.clone(),
                                kind: "function".into(),
                                function: WireAssistantFunction {
                                    name: call.name.clone(),
                                    arguments: serde_json::to_string(&call.arguments)
                                        .unwrap_or_else(|_| "{}".into()),
                                },
                            });
                        }
                    }
                }
                messages.push(WireMessage {
                    role: "assistant".into(),
                    content: json!(text),
                    tool_call_id: None,
                    tool_calls: if tool_calls.is_empty() {
                        None
                    } else {
                        Some(tool_calls)
                    },
                    cache_control: None,
                });
            }
            crate::agent::context::ContextMessage::Tool {
                tool_call_id,
                content,
                is_error,
                images,
            } => {
                // The tool-role message itself is text-only — OpenAI's
                // spec doesn't allow multimodal here. When there are
                // images AND the model supports vision, we push a
                // follow-up user message right after carrying the
                // actual pixels as `image_url` data-URL blocks. This
                // is the same trick most OpenAI-compatible gateways
                // use to route vision to the underlying model.
                let has_images = !images.is_empty();
                let vision_ok =
                    vision.unwrap_or_else(|| crate::agent::thinking::supports_vision(model));
                let payload = if !has_images {
                    content.clone()
                } else if vision_ok {
                    format!("{} (image(s) attached in the next message)", content)
                } else {
                    format!(
                        "{} ({} image(s) omitted — model does not support vision)",
                        content,
                        images.len()
                    )
                };
                let _ = is_error; // is_error is content-only, no wire field on tool role
                messages.push(WireMessage {
                    role: "tool".into(),
                    content: json!(payload),
                    tool_call_id: Some(tool_call_id.clone()),
                    tool_calls: None,
                    cache_control: None,
                });
                if has_images && vision_ok {
                    let mut blocks: Vec<Value> = Vec::new();
                    blocks.push(json!({
                        "type": "text",
                        "text": format!(
                            "(image content from tool_call {})",
                            tool_call_id
                        ),
                    }));
                    for img in images {
                        blocks.push(json!({
                            "type": "image_url",
                            "image_url": {
                                "url": format!(
                                    "data:{};base64,{}",
                                    img.media_type, img.data_base64
                                )
                            }
                        }));
                    }
                    messages.push(WireMessage {
                        role: "user".into(),
                        content: Value::Array(blocks),
                        tool_call_id: None,
                        tool_calls: None,
                        cache_control: None,
                    });
                }
            }
        }
    }

    let mut tools: Vec<WireTool> = ctx
        .tools
        .iter()
        .map(|t| WireTool {
            kind: "function".into(),
            function: WireToolFunction {
                name: t.name.clone(),
                description: t.description.clone(),
                parameters: t.parameters.clone(),
            },
            cache_control: None,
        })
        .collect();

    if cache {
        if let Some(last) = tools.last_mut() {
            last.cache_control = Some(crate::provider::cache_marker());
        }
        // The system message is the first; with nothing after it, its
        // part already carries the breakpoint.
        let first_conversation = usize::from(ctx.system.is_some());
        if messages.len() > first_conversation {
            if let Some(last) = messages.last_mut() {
                mark_last_message(last);
            }
        }
    }

    WireRequest {
        model,
        messages,
        stream: true,
        stream_options: WireStreamOptions {
            include_usage: true,
        },
        tools,
    }
}

/// Rolling breakpoint on the last message: message level for string
/// content, else the last `text` part (LiteLLM ignores a message-level
/// mark on array content); no text part means no breakpoint.
fn mark_last_message(m: &mut WireMessage) {
    match &mut m.content {
        Value::Array(parts) => {
            if let Some(part) = parts.iter_mut().rev().find(|p| p["type"] == "text") {
                part["cache_control"] = crate::provider::cache_marker();
            }
        }
        _ => m.cache_control = Some(crate::provider::cache_marker()),
    }
}

impl OpenAiProvider {
    /// The full serialized request body for `ctx` — exactly what
    /// [`stream_turn`] POSTs after vendor/thinking rewriting. Exposed for
    /// offline prefix comparison (agent::provider_prefix): the compact path
    /// snapshots this before appending a same-prefix checkpoint block and
    /// asserts the base is unchanged. NOT sent anywhere by this method.
    pub fn wire_body(&self, ctx: &Context) -> serde_json::Value {
        let cache = crate::provider::prompt_cache_enabled(&self.model, self.prompt_cache);
        let body_wire = build_request_with(ctx, &self.model, cache, self.vision);
        let mut body = serde_json::to_value(&body_wire).unwrap_or(serde_json::Value::Null);
        if let (Some(vendor), Some(level)) = (self.vendor.as_deref(), ctx.thinking) {
            if vendor.supports_thinking(&self.model) {
                vendor.write_thinking(&mut body, level, &self.model);
            }
        }
        body
    }

    /// Stream a single assistant turn. Pushes AgentEvents to `tx`. Returns
    /// final usage.
    pub async fn stream_turn(
        &self,
        ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, OpenAiError> {
        self.stream_body(self.wire_body(ctx), tx, false).await
    }

    async fn stream_body(
        &self,
        body: Value,
        tx: mpsc::Sender<AgentEvent>,
        append: bool,
    ) -> Result<Usage, OpenAiError> {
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

/// One request on the shared stream driver: the OpenAI request and wording.
struct Turn<'a> {
    provider: &'a OpenAiProvider,
    body: &'a Value,
}

impl Protocol for Turn<'_> {
    type Decoder = Decoder;
    type Error = OpenAiError;

    fn label(&self) -> crate::diagnostics::Label {
        crate::diagnostics::Label::Openai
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
            .post(format!(
                "{}/chat/completions",
                p.base_url.trim_end_matches('/')
            ))
            .bearer_auth(&p.api_key)
            .json(self.body)
    }

    fn extract_error(&self, raw: &str) -> String {
        extract_error_message(raw).unwrap_or_else(|| raw.to_string())
    }

    /// Body errors travel as `OpenAiError::Http`, so their text reads
    /// `HTTP request failed: …` inside the SSE error.
    fn body_error(&self, e: reqwest::Error) -> String {
        OpenAiError::Http(e).to_string()
    }

    fn decoder(&self) -> Decoder {
        Decoder {
            split_inline_think: self.provider.split_inline_think,
            ..Decoder::default()
        }
    }

    fn error(&self, failure: Failure) -> OpenAiError {
        match failure {
            Failure::SendTimeout(text) => OpenAiError::Transport(format!("send timeout: {text}")),
            Failure::Status { status, raw, clean } => OpenAiError::Status {
                status,
                body: super::http_diagnostic(status, &raw, &clean),
            },
            Failure::Send(e) => OpenAiError::Http(e.without_url()),
            Failure::Stream(msg) => OpenAiError::Transport(super::scrub_error_text(&msg)),
            Failure::Sse(msg) => OpenAiError::Sse(msg),
            Failure::Json(e) => OpenAiError::Json(e),
            Failure::Gateway(msg) => OpenAiError::Api(format!("gateway: {msg}")),
            Failure::Api(msg) | Failure::CutOff(msg) => OpenAiError::Api(msg),
        }
    }
}

/// The OpenAI chunk decoder for one try. Fresh per try.
#[derive(Default)]
struct Decoder {
    pending: std::collections::HashMap<u32, PendingToolCall>,
    emitted_call_ids: std::collections::HashSet<String>,
    started: bool,
    usage: Usage,
    splitter: InlineThinkSplitter,
    split_inline_think: bool,
}

impl Decoder {
    /// Drain buffered splitter state as text / thinking deltas.
    fn drain_splitter(&mut self, content_index: u32, out: &mut Vec<AgentEvent>) {
        if self.split_inline_think {
            out.extend(split_events(self.splitter.finish(), content_index));
        }
    }
}

fn split_events(segments: Vec<Segment>, content_index: u32) -> impl Iterator<Item = AgentEvent> {
    segments.into_iter().map(move |seg| match seg {
        Segment::Text(text) => AgentEvent::TextDelta {
            content_index,
            text,
        },
        Segment::Think(text) => AgentEvent::ThinkingDelta {
            content_index,
            text,
        },
    })
}

impl stream_retry::Decoder for Decoder {
    fn decode(&mut self, data: &str, out: &mut Vec<AgentEvent>) -> Decoded {
        let chunk: WireChunk = match serde_json::from_str(data) {
            Ok(chunk) => chunk,
            Err(parse_err) => {
                // Not an OpenAI chunk. A gateway may still have sent an
                // error in its own shape (HTTP 200 + an SSE error event):
                // recognize it with the shared extractor.
                return Decoded::Error(
                    match serde_json::from_str::<Value>(data)
                        .ok()
                        .and_then(|v| crate::provider::extract_gateway_error(&v))
                    {
                        Some(msg) => Failure::Gateway(msg),
                        None => Failure::Json(parse_err),
                    },
                );
            }
        };
        if let Some(err) = chunk.error {
            return Decoded::Error(Failure::Api(err.message().to_string()));
        }
        if !self.started {
            self.started = true;
            let id = chunk.id.clone().unwrap_or_else(|| "msg".into());
            out.push(AgentEvent::Start { message_id: id });
        }
        let mut finished = false;
        for choice in chunk.choices {
            let delta = &choice.delta;
            if let Some(t) = &delta.content {
                if !t.is_empty() {
                    if self.split_inline_think {
                        out.extend(split_events(self.splitter.push(t), choice.index));
                    } else {
                        out.push(AgentEvent::TextDelta {
                            content_index: choice.index,
                            text: t.clone(),
                        });
                    }
                }
            }
            if let Some(t) = &delta.reasoning_content {
                if !t.is_empty() {
                    out.push(AgentEvent::ThinkingDelta {
                        content_index: choice.index,
                        text: t.clone(),
                    });
                }
            }
            // Tool call deltas.
            for tc in &delta.tool_calls {
                let idx = tc.index.unwrap_or(0);
                let entry = self.pending.entry(idx).or_default();
                entry.apply_delta(tc);
            }
            // Flush completed tool calls on finish_reason.
            if let Some(fr) = &choice.finish_reason {
                finished = true;
                drain_tool_calls(
                    &mut self.pending,
                    &mut self.emitted_call_ids,
                    choice.index,
                    out,
                );
                // Drain any buffered splitter state BEFORE Done — an event
                // arriving after Done is a reordering bug. finish() resets
                // state, so the drain after the loop (stream closed without
                // an explicit finish_reason) is harmless.
                self.drain_splitter(choice.index, out);
                let finish = match fr.as_str() {
                    "stop" => FinishReason::Stop,
                    "tool_calls" | "function_call" => FinishReason::ToolCalls,
                    "length" => FinishReason::Length,
                    "content_filter" => FinishReason::Refusal,
                    _ => FinishReason::Unknown,
                };
                if let Some(u) = &chunk.usage {
                    self.usage = u.normalized();
                }
                out.push(AgentEvent::Done {
                    finish_reason: finish,
                    usage: self.usage.clone(),
                });
            }
        }
        if let Some(u) = chunk.usage {
            self.usage = u.normalized();
        }
        if finished {
            Decoded::Finished
        } else {
            Decoded::Continue
        }
    }

    fn finish(&mut self, out: &mut Vec<AgentEvent>) -> Usage {
        // Ended on purpose (`[DONE]`) without a finish_reason, which some
        // gateways do: emit what we have, and any splitter state still
        // buffered (unclosed <think>, partial delimiter prefix).
        drain_tool_calls(&mut self.pending, &mut self.emitted_call_ids, 0, out);
        self.drain_splitter(0, out);
        std::mem::take(&mut self.usage)
    }
}

#[async_trait::async_trait]
impl crate::agent::loop_::Provider for OpenAiProvider {
    fn id(&self) -> &'static str {
        "openai"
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
        self.stream_body(body, tx, true)
            .await
            .map(Some)
            .map_err(|e| e.to_string())
    }

    async fn stream_turn(
        &self,
        ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        // Delegate to the inherent method by UFCS to avoid name collision.
        OpenAiProvider::stream_turn(self, ctx, tx)
            .await
            .map_err(|e| match e {
                OpenAiError::Http(e) if e.is_connect() && !e.is_timeout() => {
                    format!(
                        "provider connection failed: {}",
                        super::request_error_detail(&e, &self.api_key, &self.base_url)
                    )
                }
                OpenAiError::Http(e) if e.is_timeout() || e.is_request() && !e.is_builder() => {
                    OpenAiError::Transport(super::request_error_detail(
                        &e,
                        &self.api_key,
                        &self.base_url,
                    ))
                    .to_string()
                }
                e => e.to_string(),
            })
    }
}

#[derive(Default)]
struct PendingToolCall {
    id: Option<String>,
    name: Option<String>,
    args_buf: String,
}

impl PendingToolCall {
    /// Merge one streaming `tool_calls[]` delta into this pending call.
    /// Two subtleties worth calling out:
    ///
    /// * Some gateways (observed: minimax M3 through its OpenAI-compat
    ///   shim) stream a later delta carrying `function: { name: "" }`
    ///   as a continuation marker after the real name was set in the
    ///   first delta. Overwriting would leave the flushed call with an
    ///   empty name, which the router rejects as `"unknown tool: "` and
    ///   the model then retries verbatim in a tight loop. So an empty
    ///   `name` never clobbers an existing non-empty one.
    /// * Arguments can arrive either directly on the tool_call
    ///   (DeepSeek and some proxies) or nested under `function`
    ///   (OpenAI proper). Both paths append to `args_buf`.
    fn apply_delta(&mut self, tc: &WireToolCall) {
        if let Some(id) = &tc.id {
            self.id = Some(id.clone());
        }
        if let Some(args) = &tc.arguments {
            self.args_buf.push_str(args);
        }
        if let Some(func) = &tc.function {
            if let Some(name) = &func.name {
                if !name.is_empty() || self.name.is_none() {
                    self.name = Some(name.clone());
                }
            }
            if let Some(args) = &func.arguments {
                self.args_buf.push_str(args);
            }
        }
    }
}

fn drain_tool_calls(
    pending: &mut std::collections::HashMap<u32, PendingToolCall>,
    emitted: &mut std::collections::HashSet<String>,
    content_index: u32,
    out: &mut Vec<AgentEvent>,
) {
    coalesce_index_split_call(pending);
    let drained: Vec<(u32, PendingToolCall)> = pending.drain().collect();
    for (idx, p) in drained {
        let id = p.id.unwrap_or_else(|| format!("call_{idx}"));
        if emitted.contains(&id) {
            continue;
        }
        emitted.insert(id.clone());
        let args: Value = if p.args_buf.is_empty() {
            json!({})
        } else {
            serde_json::from_str(&p.args_buf).unwrap_or_else(|_| json!({}))
        };
        // Normalize gateway-mangled names (e.g. `Bash_tool` → `bash`)
        // AT THE SOURCE so every downstream consumer — spinner labels,
        // TUI tool bar, session persistence, next-turn context — sees
        // the canonical form. Rule matches `ToolRegistry::canonical_name`
        // but stateless (no registry lookup needed here).
        // `""` and `None` are treated the same — a nameless tool_call
        // from the gateway can't be dispatched, so surface it under the
        // literal "unknown" so the resulting error reads
        // `"unknown tool: unknown"` instead of `"unknown tool: "`.
        let raw = p
            .name
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "unknown".into());
        let name = normalize_mangled_tool_name(&raw);
        out.push(AgentEvent::ToolCall {
            content_index,
            call: ToolCall {
                id,
                name,
                arguments: args,
            },
        });
    }
}

/// [`drain_tool_calls`] straight onto a channel — what the unit tests drive.
#[cfg(test)]
async fn flush_pending_tool_calls(
    pending: &mut std::collections::HashMap<u32, PendingToolCall>,
    emitted: &mut std::collections::HashSet<String>,
    tx: &mpsc::Sender<AgentEvent>,
    content_index: u32,
) {
    let mut out = Vec::new();
    drain_tool_calls(pending, emitted, content_index, &mut out);
    for event in out {
        let _ = tx.send(event).await;
    }
}

/// Recovery for gateways that split ONE tool call across multiple
/// `index` buckets — the name arrives under one index and the arguments
/// under the next (observed in the wild: a gateway that increments
/// `index` per streaming *chunk* instead of per *call*). Left unhandled
/// this surfaces as a named call with empty args (`bash` → "command must
/// be a string") PLUS a nameless "unknown" call carrying the real
/// arguments.
///
/// Only acts when it's unambiguous: exactly one pending call carries a
/// usable name AND it has no arguments of its own. Then every nameless
/// argument fragment (in ascending index order) is folded into it.
/// Multiple named calls are left untouched — real parallel tool calls
/// keep their own indices and must never be cross-merged.
fn coalesce_index_split_call(pending: &mut std::collections::HashMap<u32, PendingToolCall>) {
    let named: Vec<u32> = pending
        .iter()
        .filter(|(_, p)| p.name.as_deref().is_some_and(|n| !n.is_empty()))
        .map(|(i, _)| *i)
        .collect();
    if named.len() != 1 {
        return;
    }
    let target = named[0];
    if !pending.get(&target).is_some_and(|p| p.args_buf.is_empty()) {
        return;
    }
    let mut orphans: Vec<u32> = pending
        .iter()
        .filter(|(i, p)| {
            **i != target
                && p.name.as_deref().map_or(true, |n| n.is_empty())
                && !p.args_buf.is_empty()
        })
        .map(|(i, _)| *i)
        .collect();
    orphans.sort_unstable();
    let mut merged = String::new();
    for i in &orphans {
        if let Some(p) = pending.remove(i) {
            merged.push_str(&p.args_buf);
        }
    }
    if !merged.is_empty() {
        if let Some(p) = pending.get_mut(&target) {
            p.args_buf = merged;
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod cache_usage_tests;
