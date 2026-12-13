use super::*;

/// Send ONE tiny non-streaming request to validate credentials +
/// base_url + model. `max_tokens=1`, single "hi" user message. Returns
/// Ok on any 2xx, Err with a sanitized diagnostic otherwise.
///
/// We hand-roll a minimal JSON POST here instead of reusing
/// `OpenAiProvider` / `AnthropicProvider` — the real providers stream
/// and drag in the full agent context, which is way more machinery than
/// a bootstrap probe needs.
pub async fn probe_config(
    base_url: &str,
    api_kind: &str,
    model: &str,
    api_key: &str,
) -> Result<(), String> {
    // Bounded: an unreachable host must not hang the wizard (in the TUI
    // that would freeze the whole screen).
    let client = crate::net::client_builder()
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "cannot build probe client")?;
    let mut url = url::Url::parse(base_url).map_err(|_| "invalid probe URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("probe requires an HTTP(S) URL without user information".into());
    }
    let path = url.path().trim_end_matches('/');
    let path = if api_kind == "anthropic" {
        format!("{}/v1/messages", path.strip_suffix("/v1").unwrap_or(path))
    } else {
        format!("{path}/chat/completions")
    };
    url.set_path(&path);
    url.set_fragment(None);
    let resp = if api_kind == "anthropic" {
        let body = json!({
            "model": model,
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "hi"}],
        });
        client
            .post(url)
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await
    } else {
        let body = json!({
            "model": model,
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "hi"}],
            "stream": false,
        });
        let mut req = client
            .post(url)
            .header("content-type", "application/json")
            .json(&body);
        if !api_key.is_empty() {
            req = req.bearer_auth(api_key);
        }
        req.send().await
    };

    match resp {
        Ok(r) if r.status().is_success() => Ok(()),
        // Provider bodies and transport errors may echo secrets or URLs.
        Ok(r) => Err(format!("HTTP {}", r.status().as_u16())),
        Err(_) => Err("endpoint request failed".into()),
    }
}

/// The outcome of [`probe_account`]: what was requested and, on failure,
/// a redacted excerpt of the answer plus a suggestion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    /// `scheme://host[:port]/path` — never userinfo, query or key.
    pub url: String,
    pub ok: bool,
    pub status: Option<u16>,
    /// Chat models found in the listing (success only).
    pub chat_models: Option<usize>,
    /// Redacted, truncated response text, or a short transport error.
    pub detail: Option<String>,
    pub hint: Option<String>,
}

impl ProbeReport {
    pub(super) fn failed(
        url: String,
        status: Option<u16>,
        detail: Option<String>,
        hint: Option<String>,
    ) -> Self {
        Self {
            url,
            ok: false,
            status,
            chat_models: None,
            detail,
            hint,
        }
    }

    pub fn ok_line(&self) -> String {
        format!("probe OK · {} chat models", self.chat_models.unwrap_or(0))
    }

    /// `probe failed: …`, then `response: …` and `hint: …` when known.
    pub fn failure_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        match (self.status, &self.detail) {
            (Some(s), d) => {
                lines.push(format!("probe failed: HTTP {s}"));
                if let Some(d) = d {
                    lines.push(format!("response: {d}"));
                }
            }
            (None, Some(d)) => lines.push(format!("probe failed: {d}")),
            (None, None) => lines.push("probe failed".into()),
        }
        if let Some(h) = &self.hint {
            lines.push(format!("hint: {h}"));
        }
        lines
    }
}

/// The account's model-list endpoint, by the same rule discovery uses
/// (`{base}/models` for OpenAI, `/v1/models` for Anthropic, with a
/// duplicate `/v1` folded). Only HTTP(S) without userinfo is accepted.
pub fn probe_account_url(base_url: &str, api_kind: &str) -> Result<url::Url, String> {
    let base = url::Url::parse(base_url.trim()).map_err(|_| "invalid base_url".to_string())?;
    if !matches!(base.scheme(), "http" | "https")
        || !base.username().is_empty()
        || base.password().is_some()
    {
        return Err("probe requires an HTTP(S) URL without user information".into());
    }
    let (vendor, kind) = account_vendor_kind(base_url, api_kind);
    let suffix = vendor
        .list_models_path(kind)
        .ok_or("this provider has no model-list endpoint")?;
    let mut url = crate::discovery::surface_url(&base, suffix).map_err(str::to_string)?;
    url.set_query(None);
    Ok(url)
}

pub(super) fn account_vendor_kind(
    base_url: &str,
    api_kind: &str,
) -> (Box<dyn crate::vendor::Vendor>, crate::provider::ApiKind) {
    let account = crate::account::Account {
        base_url: base_url.to_string(),
        api_kind: Some(api_kind.to_string()),
        vendor: is_local_ollama(base_url).then(|| "ollama".into()),
        ..Default::default()
    };
    let vendor = crate::discovery::resolve_vendor(&account);
    let kind = crate::provider::effective_kind(
        crate::provider::ApiKind::from_config_opt(Some(api_kind)),
        Some(vendor.as_ref()),
        base_url,
    );
    (vendor, kind)
}

/// `scheme://host[:port]/path` of `url`, for display.
pub(super) fn display_url(url: &url::Url) -> String {
    let mut u = url.clone();
    let _ = u.set_username("");
    let _ = u.set_password(None);
    u.set_query(None);
    u.set_fragment(None);
    u.to_string()
}

pub(super) const DETAIL_CHARS: usize = 400;

/// A provider error body made safe to print: the JSON `error.message` /
/// `message` when there is one, control characters dropped, the key,
/// `sk-…` and other long tokens, URL userinfo and queries replaced by
/// `***`, then cut to 400 characters.
pub fn redact_detail(body: &str, key: &str) -> String {
    use std::sync::LazyLock;
    static USERINFO: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r#"([hH][tT][tT][pP][sS]?://)[^ /@"'<>]+@"#).unwrap());
    static QUERY: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"([hH][tT][tT][pP][sS]?://[^ "'<>?#]*)[?#][^ "'<>]*"#).unwrap()
    });
    static SK: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"sk-[A-Za-z0-9_\-]+").unwrap());
    static LONG: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[A-Za-z0-9_\-+=]{21,}").unwrap());
    let text = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            let pick = |v: &serde_json::Value| v.as_str().map(str::to_string);
            v.get("error")
                .and_then(|e| e.get("message"))
                .and_then(pick)
                .or_else(|| v.get("message").and_then(pick))
                .or_else(|| v.get("error").and_then(pick))
                .or_else(|| v.get("detail").and_then(pick))
        })
        .unwrap_or_else(|| body.to_string());
    let mut text: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if key.trim().len() >= 4 {
        text = text.replace(key.trim(), "***");
    }
    let text = USERINFO.replace_all(&text, "${1}***@");
    let text = QUERY.replace_all(&text, "${1}?***");
    let text = SK.replace_all(&text, "***");
    let text = LONG.replace_all(&text, "***");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() > DETAIL_CHARS {
        format!("{}…", text.chars().take(DETAIL_CHARS).collect::<String>())
    } else {
        text
    }
}

/// What to try for a failed HTTP status.
pub fn status_hint(status: u16) -> Option<String> {
    Some(match status {
        400 => "the request was rejected; check base_url and api_kind".into(),
        401 | 403 => "the API key is wrong or lacks permission to list models".into(),
        404 => "path not found; check whether base_url needs (or should not have) a trailing /v1"
            .into(),
        405 => {
            "the service does not allow listing models; choose `s` to save without the probe".into()
        }
        429 => "rate limited; wait a moment and retry".into(),
        500..=599 => "server error at the provider; retry later".into(),
        _ => return None,
    })
}

/// A transport error, described without its text (reqwest errors embed
/// the URL): what failed and what to check.
pub(super) fn transport_failure(e: &reqwest::Error) -> (String, String) {
    let mut chain = String::new();
    let mut src: Option<&dyn std::error::Error> = std::error::Error::source(e);
    while let Some(s) = src {
        chain.push_str(&s.to_string().to_ascii_lowercase());
        chain.push(' ');
        src = s.source();
    }
    let check = "check the host, port and any proxy settings";
    if e.is_timeout() {
        ("timed out after 15s".into(), format!("no answer; {check}"))
    } else if chain.contains("dns")
        || chain.contains("lookup")
        || chain.contains("resolve")
        || chain.contains("no record")
    {
        (
            "DNS lookup failed".into(),
            format!("the host name does not resolve; {check}"),
        )
    } else if chain.contains("certificate")
        || chain.contains("tls")
        || chain.contains("handshake")
        || chain.contains("ssl")
    {
        (
            "TLS handshake failed".into(),
            "check http vs https, and the certificate of any intercepting proxy".into(),
        )
    } else if e.is_connect() {
        ("connection failed".into(), check.to_string())
    } else if e.is_redirect() {
        (
            "unexpected redirect".into(),
            "redirects are not followed; use the final base_url".into(),
        )
    } else {
        ("request failed".into(), check.to_string())
    }
}

/// Account wizard probe: ONE GET of the model-list endpoint with the
/// account's auth, 15s bound, no redirects. Never fails silently and
/// never prints the key: see [`ProbeReport`].
pub async fn probe_account(base_url: &str, api_kind: &str, api_key: &str) -> ProbeReport {
    match crate::net::client_builder()
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => probe_account_with(&client, base_url, api_kind, api_key).await,
        Err(_) => ProbeReport::failed(
            String::new(),
            None,
            Some("cannot build probe client".into()),
            None,
        ),
    }
}

pub(super) async fn probe_account_with(
    client: &reqwest::Client,
    base_url: &str,
    api_kind: &str,
    api_key: &str,
) -> ProbeReport {
    const MAX_BODY: usize = 8 * 1024 * 1024;
    let url = match probe_account_url(base_url, api_kind) {
        Ok(u) => u,
        Err(e) => {
            return ProbeReport::failed(
                String::new(),
                None,
                Some(e),
                Some("enter a full http(s):// base_url without user:password@".into()),
            )
        }
    };
    let shown = display_url(&url);
    let (vendor, kind) = account_vendor_kind(base_url, api_kind);
    let mut req = client.get(url);
    if kind == crate::provider::ApiKind::Anthropic {
        req = req
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01");
    } else if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let mut resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            let (what, hint) = transport_failure(&e);
            return ProbeReport::failed(shown, None, Some(what), Some(hint));
        }
    };
    let status = resp.status().as_u16();
    let mut bytes = Vec::new();
    let limit = if resp.status().is_success() {
        MAX_BODY
    } else {
        64 * 1024
    };
    loop {
        match resp.chunk().await {
            Ok(Some(c)) if bytes.len() + c.len() <= limit => bytes.extend_from_slice(&c),
            Ok(Some(c)) => {
                bytes.extend_from_slice(&c[..limit - bytes.len()]);
                break;
            }
            Ok(None) => break,
            Err(_) => {
                return ProbeReport::failed(
                    shown,
                    Some(status),
                    Some("the response was cut off".into()),
                    Some("retry; check any proxy in between".into()),
                )
            }
        }
    }
    let body = String::from_utf8_lossy(&bytes);
    if !(200..300).contains(&status) {
        let detail = redact_detail(&body, api_key);
        let hint = if (300..400).contains(&status) {
            Some(
                "the endpoint redirects; use the final base_url (redirects are not followed)"
                    .into(),
            )
        } else {
            status_hint(status)
        };
        return ProbeReport::failed(
            shown,
            Some(status),
            (!detail.is_empty()).then_some(detail),
            hint,
        );
    }
    let listed = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|json| vendor.parse_models(kind, &json).ok());
    match listed {
        Some(models) => ProbeReport {
            url: shown,
            ok: true,
            status: Some(status),
            chat_models: Some(models.iter().filter(|m| m.is_chat()).count()),
            detail: None,
            hint: None,
        },
        None => {
            let detail = redact_detail(&body, api_key);
            ProbeReport::failed(shown, Some(status), Some(format!("not a model list: {detail}")),
                Some("the endpoint answered, but not with a model list; check base_url and api_kind, or choose `s` to save anyway".into()))
        }
    }
}
