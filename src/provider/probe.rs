//! One-shot check of the same streaming protocol used by a session. No
//! retries, transcript, provider diagnostics, usage or latency recording.
use crate::{
    account::ResolvedEndpoint,
    provider::{ApiKind, sse::SseStream},
};
use futures_util::{StreamExt, TryStreamExt};
use serde_json::{Value, json};
use std::time::Duration;

pub(crate) async fn model(ep: &ResolvedEndpoint) -> Result<(), String> {
    check(ep, Duration::from_secs(12)).await
}

async fn check(ep: &ResolvedEndpoint, timeout: Duration) -> Result<(), String> {
    let kind = ep.effective_kind();
    let suffix = match kind {
        ApiKind::Openai => "/chat/completions",
        ApiKind::Anthropic => "/v1/messages",
    };
    let url = url::Url::parse(&format!("{}{suffix}", ep.base_url.trim_end_matches('/')))
        .map_err(|_| "invalid endpoint URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("probe requires an HTTP(S) endpoint without user information".into());
    }
    let client = crate::net::client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|_| "cannot build probe client")?;
    let mut body = json!({
        "model": ep.model,
        "messages": [{"role": "user", "content": "Say OK."}],
        "stream": true,
    });
    let req = client.post(url);
    let req = match kind {
        ApiKind::Openai => {
            // GPT-5 and OpenAI reasoning models reject legacy max_tokens.
            let id = ep.model.strip_prefix("openai/").unwrap_or(&ep.model);
            let cap = if ["gpt-5", "o1", "o3", "o4"]
                .iter()
                .any(|p| id.starts_with(p))
            {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            body[cap] = 64.into();
            body["stream_options"] = json!({"include_usage": true});
            req.bearer_auth(&ep.api_key)
        }
        ApiKind::Anthropic => {
            body["max_tokens"] = 64.into();
            req.header("x-api-key", &ep.api_key)
                .header("anthropic-version", "2023-06-01")
        }
    };
    let request_error = |e: reqwest::Error| {
        if e.is_timeout() {
            "probe timed out"
        } else {
            "endpoint request failed"
        }
    };
    let resp = req.json(&body).send().await.map_err(request_error)?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    // A gateway can return 200 with HTML, a JSON error, or a broken
    // stream. Require real model output (or a token limit) and completion.
    let mut bytes = 0usize;
    let stream = resp
        .bytes_stream()
        .map_err(request_error)
        .and_then(|chunk| {
            bytes += chunk.len();
            std::future::ready(if bytes <= 256 * 1024 {
                Ok(chunk)
            } else {
                Err("probe response too large")
            })
        });
    let mut sse = SseStream::new(stream);
    let mut output = false;
    while let Some(event) = sse.next().await {
        let event = event.map_err(|e| match e {
            crate::provider::sse::SseError::Stream(message) => message,
            _ => "invalid probe response".into(),
        })?;
        let value: Value =
            serde_json::from_str(&event.data).map_err(|_| "invalid probe response")?;
        if !value["error"].is_null() || value["type"] == "error" {
            return Err("endpoint reported a stream error".into());
        }
        match kind {
            ApiKind::Openai => {
                let choice = &value["choices"][0];
                output |= has_text(&choice["delta"]["content"]);
                match choice["finish_reason"].as_str() {
                    Some("length") => return Ok(()),
                    Some("stop") if output => return Ok(()),
                    Some(_) => return Err("probe ended without a usable reply".into()),
                    None => {}
                }
            }
            ApiKind::Anthropic => {
                output |=
                    has_text(&value["delta"]["text"]) || has_text(&value["content_block"]["text"]);
                match value["delta"]["stop_reason"].as_str() {
                    Some("max_tokens") => return Ok(()),
                    Some("refusal") => return Err("probe was refused".into()),
                    Some("end_turn" | "stop_sequence") if output => return Ok(()),
                    _ if value["type"] == "message_stop" && output => return Ok(()),
                    _ => {}
                }
            }
        }
    }
    if kind == ApiKind::Openai && sse.saw_done() && output {
        return Ok(());
    }
    Err("endpoint did not return a complete model reply".into())
}

fn has_text(v: &Value) -> bool {
    v.as_str().is_some_and(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests;
