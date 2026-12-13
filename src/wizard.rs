//! First-run wizard for nanopi.
//!
//! Bootstraps `~/.nanopi/config.toml` when a user runs nanopi with no
//! config, no env vars, and no CLI creds. Also reachable explicitly via
//! `nanopi init`, and for a named profile via `nanopi --profile NAME
//! init` or the TUI's `/profile create NAME`, which write into
//! `~/.nanopi/profiles/NAME/` instead. The questions themselves are the
//! I/O-free [`Flow`], shared by both front ends.
//!
//! Design constraints:
//! - Zero new crates. Uses only `reqwest`, `serde_json`, `anyhow`,
//!   `tokio`, `toml`, and `std`.
//! - Follows `src/trust.rs` style for stdin prompts (plain
//!   `std::io::stdin().read_line`; no dialoguer, no echo-hiding for v1).
//! - Probes the provider BEFORE writing config so a bad key doesn't
//!   leave the user with a broken `~/.nanopi/config.toml`.
//! - Writes the api key to a separate `~/.nanopi/api_key` file with
//!   Unix mode 0600, never inline in TOML.
//! - Localhost base URLs (Ollama et al.) skip the key prompt and skip
//!   writing the key file entirely.

use std::io::{self, Write};
use std::path::Path;

use anyhow::{anyhow, Context as _};
use serde_json::json;

use crate::paths;

/// A canned provider entry the wizard offers on the pick-list.
#[derive(Debug, Clone)]
pub struct ProviderPreset {
    /// Human-facing label shown on the numbered list.
    pub label: &'static str,
    /// Default `base_url`. Empty for `Custom` (prompted).
    pub base_url: &'static str,
    /// Default wire protocol. `"openai"` or `"anthropic"`. Empty for Custom.
    pub api_kind: &'static str,
    /// Default model id. Empty for Custom.
    pub default_model: &'static str,
    /// True for the trailing "Custom" entry — the wizard prompts for
    /// each field instead of using presets.
    pub is_custom: bool,
}

/// The canonical presets, in display order. Custom stays last; local
/// backends such as Ollama go through Custom (a localhost `base_url`
/// skips the api-key prompt).
pub static PROVIDER_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        label: "OpenAI",
        base_url: "https://api.openai.com/v1",
        api_kind: "openai",
        default_model: "gpt-4o-mini",
        is_custom: false,
    },
    ProviderPreset {
        label: "DeepSeek",
        base_url: "https://api.deepseek.com/v1",
        api_kind: "openai",
        default_model: "deepseek-chat",
        is_custom: false,
    },
    ProviderPreset {
        label: "Anthropic",
        base_url: "https://api.anthropic.com",
        api_kind: "anthropic",
        default_model: "claude-sonnet-4-5",
        is_custom: false,
    },
    ProviderPreset {
        label: "Gemini",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        api_kind: "openai",
        default_model: "gemini-2.5-flash",
        is_custom: false,
    },
    ProviderPreset {
        label: "Kimi (Moonshot)",
        base_url: "https://api.moonshot.cn/v1",
        api_kind: "openai",
        default_model: "kimi-k2-0905-preview",
        is_custom: false,
    },
    ProviderPreset {
        label: "GLM (Zhipu)",
        base_url: "https://open.bigmodel.cn/api/paas/v4",
        api_kind: "openai",
        default_model: "glm-5.4",
        is_custom: false,
    },
    ProviderPreset {
        label: "MiniMax",
        base_url: "https://api.minimaxi.com/anthropic",
        api_kind: "anthropic",
        default_model: "MiniMax-M2",
        is_custom: false,
    },
    ProviderPreset {
        label: "Qwen (DashScope)",
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        api_kind: "openai",
        default_model: "qwen3-max",
        is_custom: false,
    },
    ProviderPreset {
        label: "Custom",
        base_url: "",
        api_kind: "",
        default_model: "",
        is_custom: true,
    },
];

/// Shown before the Custom `base_url` prompt.
const CUSTOM_HINT: &str = "Any OpenAI- or Anthropic-compatible endpoint. Local backends need no key, \
e.g. Ollama: http://localhost:11434/v1";

/// Ollama's default port on a local host; tags the account so discovery
/// also tries `/api/tags`.
fn is_local_ollama(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| crate::account::localhost(&u) && u.port() == Some(11434))
}

/// Recognize localhost base URLs so the wizard can skip the api-key
/// prompt for local backends (Ollama et al.).
pub fn is_localhost(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| crate::account::localhost(&url))
}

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
        .build().map_err(|_| "cannot build probe client")?;
    let mut url = url::Url::parse(base_url).map_err(|_| "invalid probe URL")?;
    if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || url.password().is_some() {
        return Err("probe requires an HTTP(S) URL without user information".into());
    }
    let path = url.path().trim_end_matches('/');
    let path = if api_kind == "anthropic" {
        format!("{}/v1/messages", path.strip_suffix("/v1").unwrap_or(path))
    } else { format!("{path}/chat/completions") };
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
    fn failed(url: String, status: Option<u16>, detail: Option<String>, hint: Option<String>) -> Self {
        Self { url, ok: false, status, chat_models: None, detail, hint }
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
                if let Some(d) = d { lines.push(format!("response: {d}")); }
            }
            (None, Some(d)) => lines.push(format!("probe failed: {d}")),
            (None, None) => lines.push("probe failed".into()),
        }
        if let Some(h) = &self.hint { lines.push(format!("hint: {h}")); }
        lines
    }
}

/// The account's model-list endpoint, by the same rule discovery uses
/// (`{base}/models` for OpenAI, `/v1/models` for Anthropic, with a
/// duplicate `/v1` folded). Only HTTP(S) without userinfo is accepted.
pub fn probe_account_url(base_url: &str, api_kind: &str) -> Result<url::Url, String> {
    let base = url::Url::parse(base_url.trim()).map_err(|_| "invalid base_url".to_string())?;
    if !matches!(base.scheme(), "http" | "https") || !base.username().is_empty() || base.password().is_some() {
        return Err("probe requires an HTTP(S) URL without user information".into());
    }
    let (vendor, kind) = account_vendor_kind(base_url, api_kind);
    let suffix = vendor.list_models_path(kind).ok_or("this provider has no model-list endpoint")?;
    let mut url = crate::discovery::surface_url(&base, suffix).map_err(str::to_string)?;
    url.set_query(None);
    Ok(url)
}

fn account_vendor_kind(base_url: &str, api_kind: &str) -> (Box<dyn crate::vendor::Vendor>, crate::provider::ApiKind) {
    let account = crate::account::Account {
        base_url: base_url.to_string(),
        api_kind: Some(api_kind.to_string()),
        vendor: is_local_ollama(base_url).then(|| "ollama".into()),
        ..Default::default()
    };
    let vendor = crate::discovery::resolve_vendor(&account);
    let kind = crate::provider::effective_kind(
        crate::provider::ApiKind::from_config_opt(Some(api_kind)), Some(vendor.as_ref()), base_url);
    (vendor, kind)
}

/// `scheme://host[:port]/path` of `url`, for display.
fn display_url(url: &url::Url) -> String {
    let mut u = url.clone();
    let _ = u.set_username("");
    let _ = u.set_password(None);
    u.set_query(None);
    u.set_fragment(None);
    u.to_string()
}

const DETAIL_CHARS: usize = 400;

/// A provider error body made safe to print: the JSON `error.message` /
/// `message` when there is one, control characters dropped, the key,
/// `sk-…` and other long tokens, URL userinfo and queries replaced by
/// `***`, then cut to 400 characters.
pub fn redact_detail(body: &str, key: &str) -> String {
    use std::sync::LazyLock;
    static USERINFO: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r#"([hH][tT][tT][pP][sS]?://)[^ /@"'<>]+@"#).unwrap());
    static QUERY: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r#"([hH][tT][tT][pP][sS]?://[^ "'<>?#]*)[?#][^ "'<>]*"#).unwrap());
    static SK: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"sk-[A-Za-z0-9_\-]+").unwrap());
    static LONG: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[A-Za-z0-9_\-+=]{21,}").unwrap());
    let text = serde_json::from_str::<serde_json::Value>(body).ok().and_then(|v| {
        let pick = |v: &serde_json::Value| v.as_str().map(str::to_string);
        v.get("error").and_then(|e| e.get("message")).and_then(pick)
            .or_else(|| v.get("message").and_then(pick))
            .or_else(|| v.get("error").and_then(pick))
            .or_else(|| v.get("detail").and_then(pick))
    }).unwrap_or_else(|| body.to_string());
    let mut text: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    if key.trim().len() >= 4 { text = text.replace(key.trim(), "***"); }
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
        404 => "path not found; check whether base_url needs (or should not have) a trailing /v1".into(),
        405 => "the service does not allow listing models; choose `s` to save without the probe".into(),
        429 => "rate limited; wait a moment and retry".into(),
        500..=599 => "server error at the provider; retry later".into(),
        _ => return None,
    })
}

/// A transport error, described without its text (reqwest errors embed
/// the URL): what failed and what to check.
fn transport_failure(e: &reqwest::Error) -> (String, String) {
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
    } else if chain.contains("dns") || chain.contains("lookup") || chain.contains("resolve") || chain.contains("no record") {
        ("DNS lookup failed".into(), format!("the host name does not resolve; {check}"))
    } else if chain.contains("certificate") || chain.contains("tls") || chain.contains("handshake") || chain.contains("ssl") {
        ("TLS handshake failed".into(), "check http vs https, and the certificate of any intercepting proxy".into())
    } else if e.is_connect() {
        ("connection failed".into(), check.to_string())
    } else if e.is_redirect() {
        ("unexpected redirect".into(), "redirects are not followed; use the final base_url".into())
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
        Err(_) => ProbeReport::failed(String::new(), None, Some("cannot build probe client".into()), None),
    }
}

async fn probe_account_with(client: &reqwest::Client, base_url: &str, api_kind: &str, api_key: &str) -> ProbeReport {
    const MAX_BODY: usize = 8 * 1024 * 1024;
    let url = match probe_account_url(base_url, api_kind) {
        Ok(u) => u,
        Err(e) => return ProbeReport::failed(String::new(), None, Some(e),
            Some("enter a full http(s):// base_url without user:password@".into())),
    };
    let shown = display_url(&url);
    let (vendor, kind) = account_vendor_kind(base_url, api_kind);
    let mut req = client.get(url);
    if kind == crate::provider::ApiKind::Anthropic {
        req = req.header("x-api-key", api_key).header("anthropic-version", "2023-06-01");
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
    let limit = if resp.status().is_success() { MAX_BODY } else { 64 * 1024 };
    loop {
        match resp.chunk().await {
            Ok(Some(c)) if bytes.len() + c.len() <= limit => bytes.extend_from_slice(&c),
            Ok(Some(c)) => { bytes.extend_from_slice(&c[..limit - bytes.len()]); break; }
            Ok(None) => break,
            Err(_) => return ProbeReport::failed(shown, Some(status), Some("the response was cut off".into()),
                Some("retry; check any proxy in between".into())),
        }
    }
    let body = String::from_utf8_lossy(&bytes);
    if !(200..300).contains(&status) {
        let detail = redact_detail(&body, api_key);
        let hint = if (300..400).contains(&status) {
            Some("the endpoint redirects; use the final base_url (redirects are not followed)".into())
        } else { status_hint(status) };
        return ProbeReport::failed(shown, Some(status), (!detail.is_empty()).then_some(detail), hint);
    }
    let listed = serde_json::from_str::<serde_json::Value>(&body).ok()
        .and_then(|json| vendor.parse_models(kind, &json).ok());
    match listed {
        Some(models) => ProbeReport {
            url: shown, ok: true, status: Some(status),
            chat_models: Some(models.iter().filter(|m| m.is_chat()).count()),
            detail: None, hint: None,
        },
        None => {
            let detail = redact_detail(&body, api_key);
            ProbeReport::failed(shown, Some(status), Some(format!("not a model list: {detail}")),
                Some("the endpoint answered, but not with a model list; check base_url and api_kind, or choose `s` to save anyway".into()))
        }
    }
}

/// Write the api key to `path` with Unix mode 0o600. Creates parent
/// directories if needed. Non-unix platforms fall back to a plain
/// write (no chmod).
pub fn write_key_file(path: &Path, key: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create parent dir for {}", path.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("open {} for write", path.display()))?;
        f.write_all(key.as_bytes())
            .with_context(|| format!("write {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, key)
            .with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

/// Emit a minimal `config.toml` containing just the four essentials.
///
/// `api_key_file` should be an absolute path — the wizard passes the
/// very path it wrote the key to. Backslashes are escaped by
/// `toml_escape`, so Windows paths survive the round-trip verbatim.
pub fn write_config_toml(
    path: &Path,
    model: &str,
    base_url: &str,
    api_kind: &str,
    api_key_file: Option<&str>,
) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create parent dir for {}", path.display()))?;
    }
    let mut s = String::new();
    s.push_str("# generated by `nanopi init`\n");
    s.push_str(&format!("model = {}\n", toml_escape(model)));
    s.push_str(&format!("base_url = {}\n", toml_escape(base_url)));
    s.push_str(&format!("api_kind = {}\n", toml_escape(api_kind)));
    if let Some(kf) = api_key_file {
        s.push_str(&format!("api_key_file = {}\n", toml_escape(kf)));
    }
    std::fs::write(path, s).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// Minimal TOML string-escape — quotes and backslashes. Enough for
/// file paths, URLs, and model ids.
fn toml_escape(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Read one trimmed line from stdin. `prompt` is written to stdout
/// first and flushed. Returns the line without its trailing newline.
fn read_line(prompt: &str) -> anyhow::Result<String> {
    print!("{prompt}");
    io::stdout().flush().ok();
    let mut buf = String::new();
    let n = io::stdin()
        .read_line(&mut buf)
        .context("read stdin")?;
    if n == 0 {
        // EOF — closed stdin (pipe finished, ^D). Bail so callers'
        // "required" retry loops don't spin forever on empty reads.
        anyhow::bail!("wizard: stdin closed before input was provided");
    }
    Ok(clean_input(&buf))
}

/// Trim an answer and drop one pair of surrounding quotes (people paste
/// `"sk-..."`). Shared by the stdin and TUI front ends.
pub fn clean_input(raw: &str) -> String {
    let s = raw.trim();
    let s = if s.len() >= 2 {
        let b = s.as_bytes();
        let first = b[0];
        let last = b[s.len() - 1];
        if (first == b'"' || first == b'\'') && first == last {
            &s[1..s.len() - 1]
        } else {
            s
        }
    } else {
        s
    };
    s.to_string()
}

/// A partial wizard attempt, persisted between runs so the user can
/// resume after a probe failure or Ctrl-C without re-typing long URLs
/// and API keys.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WizardDraft {
    base_url: Option<String>,
    api_kind: Option<String>,
    model: Option<String>,
    api_key: Option<String>,
}

/// Very small TOML reader for the 4 known keys. Missing file → empty draft.
fn load_draft(path: &Path) -> WizardDraft {
    let mut d = WizardDraft::default();
    let Ok(s) = std::fs::read_to_string(path) else { return d };
    for line in s.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        let Some((k, v)) = line.split_once('=') else { continue };
        let k = k.trim();
        let v = v.trim().trim_matches('"').to_string();
        match k {
            "base_url" => d.base_url = Some(v),
            "api_kind" => d.api_kind = Some(v),
            "model" => d.model = Some(v),
            "api_key" => d.api_key = Some(v),
            _ => {}
        }
    }
    d
}

/// Write the draft with 0600 perms (it contains the api key).
fn save_draft(path: &Path, d: &WizardDraft) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create parent dir for {}", path.display()))?;
    }
    let mut s = String::new();
    s.push_str("# nanopi wizard draft — deleted on successful config write\n");
    if let Some(v) = &d.base_url { s.push_str(&format!("base_url = {}\n", toml_escape(v))); }
    if let Some(v) = &d.api_kind { s.push_str(&format!("api_kind = {}\n", toml_escape(v))); }
    if let Some(v) = &d.model { s.push_str(&format!("model = {}\n", toml_escape(v))); }
    if let Some(v) = &d.api_key { s.push_str(&format!("api_key = {}\n", toml_escape(v))); }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true).create(true).truncate(true).mode(0o600)
            .open(path)
            .with_context(|| format!("open {} for write", path.display()))?;
        f.write_all(s.as_bytes())
            .with_context(|| format!("write {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, s)
            .with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

/// Where one wizard run writes: a config, its key file and the resume
/// draft, all in one folder. For the `default` profile that folder is
/// the nanopi home (`~/.nanopi/config.toml`, `~/.nanopi/api_key`, as
/// always); for any other profile it is `~/.nanopi/profiles/<name>/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WizardTarget {
    pub cfg_path: std::path::PathBuf,
    pub key_path: std::path::PathBuf,
    pub draft_path: std::path::PathBuf,
}

impl WizardTarget {
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            cfg_path: dir.join("config.toml"),
            key_path: dir.join("api_key"),
            draft_path: dir.join("wizard_draft.toml"),
        }
    }

    /// The target for profile `name` under `home`.
    pub fn for_profile(home: &Path, name: &str) -> Self {
        Self::in_dir(&crate::profile::dir_in(home, name))
    }

    pub fn load_draft(&self) -> WizardDraft {
        load_draft(&self.draft_path)
    }
}

/// What the user answered, ready to probe and write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answers {
    pub base_url: String,
    pub api_kind: String,
    pub model: String,
    /// Empty for localhost endpoints.
    pub api_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Provider,
    BaseUrl,
    ApiKind,
    /// Account mode only, when no id was given up front.
    AccountId,
    Model,
    ApiKey,
    ProbeFailed,
}

/// What the front end should do after an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// Show this prompt and feed the reply to [`Flow::answer`].
    Ask(String),
    /// Everything is answered: probe [`Flow::answers`], then call
    /// [`finish`] on success or [`Flow::probe_failed`] on failure.
    Probe,
    /// The user aborted; nothing is written.
    Abort,
    /// Account mode: the user chose to save without a successful probe
    /// (e.g. the endpoint has no model list). Save as on a probe success.
    SaveUnprobed,
}

/// Lines to show (in order), then what to do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub lines: Vec<String>,
    pub next: Next,
}

impl Reply {
    fn ask(lines: Vec<String>, prompt: String) -> Self {
        Self { lines, next: Next::Ask(prompt) }
    }
}

/// The wizard's questions as a state machine, with no I/O, so the
/// stdin wizard (`nanopi init`) and the TUI's `/profile create` ask
/// exactly the same things in the same order.
#[derive(Debug, Clone)]
pub struct Flow {
    step: Step,
    preset: usize,
    base_url: String,
    api_kind: String,
    model: String,
    api_key: String,
    draft: WizardDraft,
    /// `Some(existing ids)` when the flow must also ask for a new
    /// account id (account mode without an id). `None` for profiles.
    account_ids: Option<Vec<String>>,
    /// The chosen account id; empty until answered. Kept across an
    /// "edit" restart so it becomes the default.
    account_id: String,
    /// Account mode (with or without an id given up front): no model
    /// question, the probe lists models, and a failed probe may be
    /// saved anyway.
    account: bool,
}

/// A valid account id derived from free text: invalid characters become
/// `-`, runs collapse, and the result is trimmed and length-limited.
fn sanitize_id(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        let c = if c.is_ascii_alphanumeric() || c == '_' { c.to_ascii_lowercase() } else { '-' };
        if c == '-' && (out.is_empty() || out.ends_with('-')) { continue; }
        out.push(c);
    }
    let mut out: String = out.trim_end_matches('-').chars().take(48).collect();
    while out.ends_with('-') { out.pop(); }
    out
}

/// The id a preset suggests: its first word, e.g. `Kimi (Moonshot)` → `kimi`.
fn preset_slug(p: &ProviderPreset) -> String {
    sanitize_id(p.label.split_whitespace().next().unwrap_or(""))
}

/// The id a custom endpoint suggests: `local` (or `ollama` on Ollama's
/// port) for localhost, else the first meaningful host label, e.g.
/// `api.foo.com` → `foo`, `gateway.example` → `gateway`.
fn custom_slug(base_url: &str) -> String {
    const GENERIC: &[&str] = &["api", "www", "openai", "llm", "v1"];
    let Ok(url) = url::Url::parse(base_url) else { return "custom".into() };
    if crate::account::localhost(&url) {
        return if url.port() == Some(11434) { "ollama" } else { "local" }.into();
    }
    let slug = match url.host() {
        Some(url::Host::Domain(host)) => {
            let labels: Vec<&str> = host.trim_end_matches('.').split('.').filter(|l| !l.is_empty()).collect();
            let body = if labels.len() > 1 { &labels[..labels.len() - 1] } else { &labels[..] };
            body.iter().find(|l| !GENERIC.contains(&l.to_ascii_lowercase().as_str()))
                .or(body.last()).map(|l| sanitize_id(l)).unwrap_or_default()
        }
        _ => String::new(),
    };
    if slug.is_empty() { "custom".into() } else { slug }
}

/// `base`, or `base-2`, `base-3`, … whichever is not yet taken.
fn unique_id(base: &str, existing: &[String]) -> String {
    let taken = |id: &str| existing.iter().any(|e| e == id);
    if !taken(base) { return base.to_string(); }
    (2..).map(|n| format!("{base}-{n}")).find(|id| !taken(id)).expect("unbounded")
}

fn prompt_default(label: &str, default: Option<&str>) -> String {
    match default {
        Some(d) if !d.is_empty() => format!("{label} [{d}]: "),
        _ => format!("{label}: "),
    }
}

impl Flow {
    /// Begin, with a saved draft's values as defaults.
    pub fn start(draft: WizardDraft) -> (Self, Reply) {
        let mut f = Self {
            step: Step::Provider,
            preset: 0,
            base_url: String::new(),
            api_kind: String::new(),
            model: String::new(),
            api_key: String::new(),
            draft,
            account_ids: None,
            account_id: String::new(),
            account: false,
        };
        let r = f.provider_menu();
        (f, r)
    }

    /// Begin an account wizard that also asks for the new account's id
    /// (after the endpoint is known, so a sensible default can be
    /// offered). `existing` are the ids already in use.
    pub fn start_account(existing: Vec<String>) -> (Self, Reply) {
        let (mut f, r) = Self::start(WizardDraft::default());
        f.account_ids = Some(existing);
        f.account = true;
        (f, r)
    }

    /// Begin an account wizard whose id is already known: the same
    /// questions minus the id (and, like every account flow, no model).
    pub fn start_account_with_id() -> (Self, Reply) {
        let (mut f, r) = Self::start(WizardDraft::default());
        f.account = true;
        (f, r)
    }

    /// The chosen account id, once the account-id question is answered.
    pub fn account_id(&self) -> Option<&str> {
        (!self.account_id.is_empty()).then_some(self.account_id.as_str())
    }

    /// The suggested id for the current provider / endpoint.
    fn default_account_id(&self) -> String {
        let existing = self.account_ids.as_deref().unwrap_or(&[]);
        if !self.account_id.is_empty() && !existing.contains(&self.account_id) {
            return self.account_id.clone();
        }
        let p = &PROVIDER_PRESETS[self.preset];
        let base = if p.is_custom { custom_slug(&self.base_url) } else { preset_slug(p) };
        let base = if base.is_empty() { "account".to_string() } else { base };
        unique_id(&base, existing)
    }

    fn account_id_prompt(&self) -> String {
        prompt_default("account id", Some(&self.default_account_id()))
    }

    /// Ask the account id next (account mode), else the model. Accounts
    /// never ask a model: the probe lists the models instead.
    fn after_endpoint(&mut self) -> Reply {
        let p = &PROVIDER_PRESETS[self.preset];
        let lines = if p.is_custom { Vec::new() } else { vec![format!("default endpoint: {}", p.base_url)] };
        if self.account_ids.is_some() {
            self.step = Step::AccountId;
            return Reply::ask(lines, self.account_id_prompt());
        }
        let mut reply = if self.account { self.skip_model() } else { self.ask_model() };
        reply.lines = lines;
        reply
    }

    /// Account mode: take the preset's endpoint (what the model question
    /// would have done) and go straight to the key.
    fn skip_model(&mut self) -> Reply {
        let p = &PROVIDER_PRESETS[self.preset];
        if !p.is_custom {
            self.base_url = p.base_url.to_string();
            self.api_kind = p.api_kind.to_string();
        }
        self.model.clear();
        self.after_model()
    }

    fn ask_model(&mut self) -> Reply {
        self.step = Step::Model;
        let p = &PROVIDER_PRESETS[self.preset];
        if p.is_custom {
            Reply::ask(vec![], prompt_default("model", self.draft.model.as_deref()))
        } else {
            Reply::ask(vec![], format!("model [{}]: ", p.default_model))
        }
    }

    fn provider_menu(&mut self) -> Reply {
        self.step = Step::Provider;
        let mut lines = vec![String::new(), "Select a provider:".to_string()];
        for (i, p) in PROVIDER_PRESETS.iter().enumerate() {
            lines.push(format!("  {}) {}", i + 1, p.label));
        }
        Reply::ask(lines, "Choice [1]: ".to_string())
    }

    /// True while the question is the API key, so a front end that
    /// echoes answers can mask this one.
    pub fn asking_secret(&self) -> bool {
        self.step == Step::ApiKey
    }

    pub fn answers(&self) -> Answers {
        Answers {
            base_url: self.base_url.clone(),
            api_kind: self.api_kind.clone(),
            model: self.model.clone(),
            api_key: self.api_key.clone(),
        }
    }

    /// The answers as a draft, saved before probing so an abort or a
    /// failed probe can be resumed without retyping.
    pub fn draft(&self) -> WizardDraft {
        WizardDraft {
            base_url: Some(self.base_url.clone()),
            api_kind: Some(self.api_kind.clone()),
            model: Some(self.model.clone()),
            api_key: (!self.api_key.is_empty()).then(|| self.api_key.clone()),
        }
    }

    fn after_model(&mut self) -> Reply {
        if is_localhost(&self.base_url) {
            self.api_key.clear();
            return Reply { lines: vec![], next: Next::Probe };
        }
        self.step = Step::ApiKey;
        Reply::ask(vec![], self.api_key_prompt())
    }

    /// Feed one answer (already trimmed of surrounding quotes by
    /// [`clean_input`]).
    pub fn answer(&mut self, input: &str) -> Reply {
        let or_default = |v: &str, d: Option<&str>| {
            if v.is_empty() { d.unwrap_or("").to_string() } else { v.to_string() }
        };
        match self.step {
            Step::Provider => {
                let sel = if input.is_empty() { "1" } else { input };
                match sel.parse::<usize>() {
                    Ok(n) if n >= 1 && n <= PROVIDER_PRESETS.len() => {
                        self.preset = n - 1;
                        let p = &PROVIDER_PRESETS[self.preset];
                        if p.is_custom {
                            self.step = Step::BaseUrl;
                            Reply::ask(vec![CUSTOM_HINT.to_string()], prompt_default("base_url", self.draft.base_url.as_deref()))
                        } else {
                            self.after_endpoint()
                        }
                    }
                    _ => Reply::ask(
                        vec!["invalid selection, try again.".to_string()],
                        "Choice [1]: ".to_string(),
                    ),
                }
            }
            Step::BaseUrl => {
                let v = or_default(input, self.draft.base_url.as_deref());
                if v.is_empty() {
                    return Reply::ask(
                        vec!["base_url is required.".to_string()],
                        prompt_default("base_url", self.draft.base_url.as_deref()),
                    );
                }
                self.base_url = v;
                self.step = Step::ApiKind;
                Reply::ask(vec![], self.api_kind_prompt())
            }
            Step::ApiKind => {
                let v = or_default(input, Some(self.draft.api_kind.as_deref().unwrap_or("openai")));
                if v != "openai" && v != "anthropic" {
                    return Reply::ask(
                        vec!["api_kind must be `openai` or `anthropic`.".to_string()],
                        self.api_kind_prompt(),
                    );
                }
                self.api_kind = v;
                self.after_endpoint()
            }
            Step::AccountId => {
                let id = if input.is_empty() { self.default_account_id() } else { input.to_string() };
                let existing = self.account_ids.as_deref().unwrap_or(&[]);
                let err = match crate::account::validate_id(&id) {
                    Err(e) => Some(e),
                    Ok(()) if existing.contains(&id) => Some(format!("account `{id}` already exists.")),
                    Ok(()) => None,
                };
                if let Some(e) = err {
                    return Reply::ask(vec![e], self.account_id_prompt());
                }
                self.account_id = id;
                if self.account { self.skip_model() } else { self.ask_model() }
            }
            Step::Model => {
                let p = &PROVIDER_PRESETS[self.preset];
                if p.is_custom {
                    let v = or_default(input, self.draft.model.as_deref());
                    if v.is_empty() {
                        return Reply::ask(
                            vec!["model is required.".to_string()],
                            prompt_default("model", self.draft.model.as_deref()),
                        );
                    }
                    self.model = v;
                } else {
                    self.model = or_default(input, Some(p.default_model));
                    self.base_url = p.base_url.to_string();
                    self.api_kind = p.api_kind.to_string();
                }
                self.after_model()
            }
            Step::ApiKey => {
                let v = or_default(input, self.draft.api_key.as_deref());
                if v.is_empty() {
                    return Reply::ask(
                        vec!["api key is required (or pick Custom with a localhost base_url, e.g. Ollama, to skip).".to_string()],
                        self.api_key_prompt(),
                    );
                }
                self.api_key = v;
                Reply { lines: vec![], next: Next::Probe }
            }
            Step::ProbeFailed => match input.to_ascii_lowercase().as_str() {
                "r" | "retry" => Reply { lines: vec![], next: Next::Probe },
                "e" | "edit" => {
                    // Start over with what was typed as the defaults.
                    self.draft = self.draft();
                    self.provider_menu()
                }
                "s" | "save" if self.account => Reply {
                    lines: vec!["saving without a successful probe.".to_string()],
                    next: Next::SaveUnprobed,
                },
                "a" | "abort" | "" => Reply {
                    lines: vec!["aborted; no config written.".to_string()],
                    next: Next::Abort,
                },
                _ => Reply {
                    lines: vec!["unrecognized choice; aborting.".to_string()],
                    next: Next::Abort,
                },
            },
        }
    }

    /// The key prompt. A saved key (from the draft) is offered as the
    /// default but never shown: the prompt lands in the terminal's
    /// scrollback, and in the TUI also in the status line.
    fn api_key_prompt(&self) -> String {
        match self.draft.api_key.as_deref() {
            Some(k) if !k.is_empty() => "api key [•••• saved, Enter to reuse]: ".to_string(),
            _ => "api key: ".to_string(),
        }
    }

    fn api_kind_prompt(&self) -> String {
        let d = self.draft.api_kind.as_deref().unwrap_or("openai");
        prompt_default("api_kind [openai/anthropic]", Some(d))
    }

    /// The probe failed with `err`: offer retry / edit / abort.
    pub fn probe_failed(&mut self, err: &str) -> Reply {
        self.step = Step::ProbeFailed;
        let mut lines = vec![format!("probe failed: {err}")];
        if err == "HTTP 400" && self.base_url.contains("open.bigmodel.cn") && self.model.starts_with("glm-") && !self.model.contains('.') {
            lines.push("Check the model ID: GLM model IDs use dots, e.g. glm-5.4.".into());
        }
        Reply::ask(
            lines,
            "retry / edit / abort? [r/e/a]: ".to_string(),
        )
    }

    /// Account mode: the model-list probe failed. Shows status, the
    /// redacted response and a hint, then offers retry / edit / save
    /// anyway / abort.
    pub fn account_probe_failed(&mut self, report: &ProbeReport) -> Reply {
        self.step = Step::ProbeFailed;
        Reply::ask(report.failure_lines(), "retry / edit / save anyway / abort? [r/e/s/a]: ".to_string())
    }
}

/// Write the key file (empty for localhost) and the config, then drop
/// the draft. Returns the lines to report.
///
/// We always emit api_key_file so subsequent launches load cleanly —
/// the config loader accepts an empty key file for no-auth localhost
/// endpoints. The path we emit is the same absolute `key_path` we just
/// wrote to, never a `~/…` literal: the two sides used to disagree
/// about where `~` points, which broke every Windows first run.
pub fn finish(target: &WizardTarget, a: &Answers) -> anyhow::Result<Vec<String>> {
    write_key_file(&target.key_path, &a.api_key)?;
    write_config_toml(
        &target.cfg_path,
        &a.model,
        &a.base_url,
        &a.api_kind,
        Some(&target.key_path.to_string_lossy()),
    )?;
    let _ = std::fs::remove_file(&target.draft_path);
    Ok(vec![
        format!("wrote {}", target.cfg_path.display()),
        format!("wrote {} (mode 0600)", target.key_path.display()),
    ])
}

/// Save the draft before probing (it holds the key, so 0600).
pub fn save_target_draft(target: &WizardTarget, flow: &Flow) {
    let _ = save_draft(&target.draft_path, &flow.draft());
}

/// The interactive entry point, for the ACTIVE profile (so
/// `nanopi --profile work init` configures `work`).
///
/// `force_overwrite_prompt=true`: coming from `nanopi init`; if the
/// config already exists we prompt for confirmation before clobbering it.
///
/// `force_overwrite_prompt=false`: coming from the no-config
/// fallthrough in `main.rs`; there's no config to protect.
pub async fn run_wizard(force_overwrite_prompt: bool) -> anyhow::Result<()> {
    let home = paths::nanopi_home()
        .ok_or_else(|| anyhow!("cannot resolve ~/.nanopi (HOME unset and NANOPI_HOME unset)"))?;
    let target = WizardTarget::for_profile(&home, &crate::profile::current());
    run_wizard_at(&target, force_overwrite_prompt).await
}

/// The stdin front end over [`Flow`].
pub async fn run_wizard_at(target: &WizardTarget, force_overwrite_prompt: bool) -> anyhow::Result<()> {
    if force_overwrite_prompt && target.cfg_path.exists() {
        let ans = read_line(&format!(
            "{} already exists. Overwrite? [y/N]: ",
            target.cfg_path.display()
        ))?;
        let a = ans.to_ascii_lowercase();
        if a != "y" && a != "yes" {
            println!("aborted; existing config left untouched.");
            return Ok(());
        }
    }

    let (mut flow, mut reply) = Flow::start(target.load_draft());
    loop {
        for l in &reply.lines {
            println!("{l}");
        }
        reply = match reply.next {
            Next::Ask(prompt) => flow.answer(&read_line(&prompt)?),
            Next::Probe => {
                save_target_draft(target, &flow);
                let a = flow.answers();
                println!("probing {}...", a.base_url);
                match probe_config(&a.base_url, &a.api_kind, &a.model, &a.api_key).await {
                    Ok(()) => {
                        println!("probe OK.");
                        println!();
                        for l in finish(target, &a)? {
                            println!("{l}");
                        }
                        return Ok(());
                    }
                    Err(e) => flow.probe_failed(&e),
                }
            }
            Next::Abort => return Ok(()),
            Next::SaveUnprobed => return Ok(()),
        };
    }
}

/// The account-only mode shares the questions, but never saves a profile
/// or a plaintext draft, and does not use a model.
pub fn finish_account(home: &Path, id: &str, a: &Answers) -> Result<(), String> {
    let account = crate::account::Account {
        base_url: a.base_url.clone(),
        api_kind: Some(a.api_kind.clone()),
        vendor: is_local_ollama(&a.base_url).then(|| "ollama".into()),
        ..Default::default()
    };
    crate::account::AccountStore::add_in(home, id, account, &a.api_key)
}

async fn account_discovery(home: &Path, id: &str) -> Result<crate::discovery::ModelList, String> {
    let store = crate::account::AccountStore::load_in(home)?;
    let account = store.accounts().get(id).ok_or("account not found after saving")?;
    Ok(crate::discovery::refresh(home, id, account, true).await)
}

pub async fn discover_new_account(home: &Path, id: &str) -> String {
    match account_discovery(home, id).await {
        Ok(list) => format!("account `{id}` created · {} models ({}){}", list.models.len(), list.source.as_str(),
            list.diagnostic.map(|e| format!(" · {e}")).unwrap_or_default()),
        Err(e) => format!("account `{id}` created · discovery: {e}"),
    }
}

pub fn check_new_account(home: &Path, id: &str) -> Result<(), String> {
    crate::account::validate_id(id)?;
    if crate::account::AccountStore::load_in(home)?.accounts().contains_key(id) {
        return Err("account already exists".into());
    }
    Ok(())
}

fn read_secret(prompt: &str) -> anyhow::Result<String> {
    use crossterm::{event::{self, Event, KeyCode, KeyEventKind, KeyModifiers}, terminal};
    use std::io::IsTerminal;
    if !io::stdin().is_terminal() { return read_line(prompt); }
    print!("{prompt}");
    io::stdout().flush()?;
    terminal::enable_raw_mode()?;
    struct Raw;
    impl Drop for Raw { fn drop(&mut self) { let _ = terminal::disable_raw_mode(); println!(); } }
    let _raw = Raw;
    let mut secret = String::new();
    loop {
        match event::read()? {
            Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                KeyCode::Enter => return Ok(clean_input(&secret)),
                KeyCode::Backspace => { secret.pop(); }
                KeyCode::Esc => anyhow::bail!("wizard cancelled"),
                KeyCode::Char('c' | 'd') if k.modifiers.contains(KeyModifiers::CONTROL) => anyhow::bail!("wizard cancelled"),
                KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => secret.push(c),
                _ => {}
            },
            Event::Paste(s) => secret.push_str(&s),
            _ => {}
        }
    }
}

/// Existing-account editor, shared by both terminals. It never resolves
/// credentials or sends a probe. Dropping it before Save has no side effects.
pub(crate) struct AccountEditor {
    home: std::path::PathBuf,
    id: String,
    original: crate::account::Account,
    draft: crate::account::AccountEdit,
    step: AccountEditStep,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AccountEditStep { Endpoint, Protocol, Vendor, Source, Key, Env, Keychain, Confirm }

pub(crate) enum AccountEditReply { Ask, Cancel, Saved(bool) }

impl AccountEditor {
    pub(crate) fn open(home: &Path, id: &str) -> Result<Self, String> {
        use crate::account::{AccountEdit, AccountStore, CredentialEdit};
        crate::account::validate_id(id)?;
        let store = AccountStore::load_in(home)?;
        let original = store.accounts().get(id).ok_or("unknown account")?.clone();
        let draft = AccountEdit { base_url: original.base_url.clone(), api_kind: original.api_kind.clone(),
            vendor: original.vendor.clone(), credential: CredentialEdit::Keep };
        Ok(Self { home: home.into(), id: id.into(), original, draft, step: AccountEditStep::Endpoint })
    }

    // TUI form navigation is independent of the sequential CLI wizard.
    pub(crate) fn form_select(&mut self, field: usize) {
        self.step = match field { 0 => AccountEditStep::Endpoint, 1 => AccountEditStep::Protocol,
            2 => AccountEditStep::Vendor, _ => AccountEditStep::Source };
    }
    pub(crate) fn form_confirm(&mut self) -> Result<(), String> {
        self.draft.apply(&self.original)?;
        self.step = AccountEditStep::Confirm;
        Ok(())
    }
    pub(crate) fn form_rows(&self) -> Vec<String> {
        use crate::account::CredentialEdit;
        let changed = |b| if b { "changed" } else { "unchanged" };
        let protocol = match self.draft.api_kind.as_deref() { None => "auto", Some("openai") => "openai", Some("anthropic") => "anthropic", _ => "custom" };
        let vendor = self.draft.vendor.as_deref().map_or("auto", |v| crate::vendor::named_vendor(v).map_or("custom", |a| a.id()));
        let source = match &self.draft.credential {
            CredentialEdit::Keep => crate::account_ui::credential_source(&self.original),
            CredentialEdit::NewFile(_) => "file", CredentialEdit::Env(_) => "env", CredentialEdit::Keychain(_) => "keychain",
        };
        vec![
            format!("Endpoint: {}  ({})", crate::account_ui::visible_origin(&self.draft.base_url), changed(self.draft.base_url != self.original.base_url)),
            format!("Protocol: {}  ({})", protocol, changed(self.draft.api_kind != self.original.api_kind)),
            format!("Vendor: {}  ({})", vendor, changed(self.draft.vendor != self.original.vendor)),
            format!("Credentials: {}  ({})", source, changed(!matches!(self.draft.credential, CredentialEdit::Keep))),
        ]
    }
    pub(crate) fn form_credential_pending(&self) -> bool {
        matches!(self.step, AccountEditStep::Key | AccountEditStep::Env | AccountEditStep::Keychain)
    }

    pub(crate) fn title(&self) -> String {
        format!("Edit account `{}` · no network probe", self.id)
    }

    pub(crate) fn masked(&self) -> bool {
        matches!(self.step, AccountEditStep::Endpoint | AccountEditStep::Key | AccountEditStep::Env | AccountEditStep::Keychain)
    }

    pub(crate) fn prompt(&self) -> String {
        use AccountEditStep::*;
        match self.step {
            Endpoint => format!("Endpoint [{}; input hidden; Enter keeps full URL]: ", crate::account_ui::visible_origin(&self.original.base_url)),
            Protocol => format!("Protocol [{}; Enter keeps; openai/anthropic/auto]: ", match crate::provider::ApiKind::from_config_opt(self.original.api_kind.as_deref()) {
                Some(crate::provider::ApiKind::Openai) => "openai", Some(crate::provider::ApiKind::Anthropic) => "anthropic", None => "auto",
            }),
            Vendor => format!("Vendor [{}; Enter keeps; auto or adapter name]: ", self.original.vendor.as_deref().map_or("auto", |v| {
                crate::vendor::named_vendor(v).map_or("custom", |adapter| adapter.id())
            })),
            Source if self.origin_changed() => "New origin: choose file (new key), env, or keychain: ".into(),
            Source => format!("Credential [{}; Enter keeps; file/env/keychain]: ", crate::account_ui::credential_source(&self.original)),
            Key => "New API key (hidden): ".into(),
            Env => "Environment variable name (hidden; not the key): ".into(),
            Keychain => "Keychain service name (hidden; not the key): ".into(),
            Confirm => format!("Save endpoint {} without probing? [y/N]: ", crate::account_ui::visible_origin(&self.draft.base_url)),
        }
    }

    fn origin_changed(&self) -> bool {
        let origin = |s: &str| url::Url::parse(s).ok().map(|u| u.origin());
        origin(&self.original.base_url) != origin(&self.draft.base_url)
    }

    pub(crate) fn answer(&mut self, input: &str) -> Result<AccountEditReply, String> {
        use crate::account::{AccountStore, CredentialEdit};
        use AccountEditStep::*;
        let value = clean_input(input);
        let text = value.as_str();
        self.step = match self.step {
            Endpoint => {
                if !text.is_empty() {
                    let url = url::Url::parse(text).map_err(|_| "enter a valid HTTP(S) URL")?;
                    if !matches!(url.scheme(), "http" | "https") || url.host().is_none()
                        || !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some()
                        || text.chars().any(|c| c.is_control() || c.is_whitespace()) {
                        return Err("endpoint must be HTTP(S) without user information, query or fragment".into());
                    }
                    self.draft.base_url = url.to_string();
                }
                Protocol
            }
            Protocol => {
                match text {
                    "" => {}, "auto" => self.draft.api_kind = None,
                    "openai" | "anthropic" => self.draft.api_kind = Some(value),
                    _ => return Err("choose openai, anthropic or auto".into()),
                }
                Vendor
            }
            Vendor => {
                match text {
                    "" => {}, "auto" => self.draft.vendor = None,
                    _ if crate::vendor::named_vendor(text).is_some() => self.draft.vendor = Some(value),
                    _ => return Err("choose auto, openai, anthropic, deepseek, zai, qwen, minimax, xiaomi or fallback".into()),
                }
                Source
            }
            Source => match text {
                "" | "keep" if !self.origin_changed() => { self.draft.credential = CredentialEdit::Keep; Confirm }
                "file" => Key, "env" => Env, "keychain" => Keychain,
                _ => return Err(if self.origin_changed() { "a new origin requires a new key or a different credential locator" } else { "choose file, env, keychain or Enter to keep the current source" }.into()),
            },
            Key | Env | Keychain => {
                self.draft.credential = match self.step {
                    Key => CredentialEdit::NewFile(value), Env => CredentialEdit::Env(value),
                    Keychain => CredentialEdit::Keychain(value), _ => unreachable!(),
                };
                self.draft.apply(&self.original)?;
                Confirm
            }
            Confirm => {
                if matches!(text, "" | "n" | "no") { return Ok(AccountEditReply::Cancel); }
                if !matches!(text, "y" | "yes") { return Err("enter y to save or n to cancel".into()); }
                let edit = crate::account::AccountEdit {
                    base_url: self.draft.base_url.clone(), api_kind: self.draft.api_kind.clone(), vendor: self.draft.vendor.clone(),
                    credential: std::mem::replace(&mut self.draft.credential, CredentialEdit::Keep),
                };
                return match AccountStore::update_in(&self.home, &self.id, &self.original, edit) {
                    Ok(changed) => Ok(AccountEditReply::Saved(changed)),
                    Err(e) => { self.step = Source; Err(e) }
                };
            }
        };
        Ok(AccountEditReply::Ask)
    }
}

pub(crate) const ACCOUNT_EDIT_SAVED: &str = "Account saved; not tested. Restart any open nanopi sessions to reload account settings. Running workers are unchanged.";

pub fn run_account_editor(home: &Path, id: &str) -> Result<(), String> {
    use std::io::IsTerminal;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("account edit requires an interactive terminal".into());
    }
    let mut editor = AccountEditor::open(home, id)?;
    println!("{}; Ctrl-C cancels", editor.title());
    loop {
        let prompt = editor.prompt();
        let input = if editor.masked() { read_secret(&prompt) } else { read_line(&prompt) }.map_err(|e| e.to_string())?;
        match editor.answer(&input) {
            Ok(AccountEditReply::Ask) => {},
            Ok(AccountEditReply::Cancel) => { println!("Account edit cancelled; nothing saved."); return Ok(()); }
            Ok(AccountEditReply::Saved(changed)) => {
                println!("{}", if changed { ACCOUNT_EDIT_SAVED } else { "Account unchanged." });
                return Ok(());
            }
            Err(e) => eprintln!("account: {e}"),
        }
    }
}

/// Ids of the accounts already configured under `home`.
pub fn existing_account_ids(home: &Path) -> Result<Vec<String>, String> {
    Ok(crate::account::AccountStore::load_in(home)?.accounts().keys().cloned().collect())
}

/// Start the account wizard: with `id`, validate it up front and skip the
/// id question; without, ask for it inside the wizard.
pub fn start_account_flow(home: &Path, id: Option<&str>) -> Result<(Flow, Reply), String> {
    match id {
        Some(id) => {
            check_new_account(home, id)?;
            Ok(Flow::start_account_with_id())
        }
        None => Ok(Flow::start_account(existing_account_ids(home)?)),
    }
}

pub async fn run_account_wizard(home: &Path, id: Option<&str>) -> Result<(), String> {
    let (mut flow, mut reply) = start_account_flow(home, id)?;
    loop {
        for line in &reply.lines { println!("{line}"); }
        reply = match reply.next {
            Next::Ask(prompt) => {
                let answer = if flow.asking_secret() { read_secret(&prompt) } else { read_line(&prompt) }.map_err(|e| e.to_string())?;
                flow.answer(&answer)
            }
            next @ (Next::Probe | Next::SaveUnprobed) => {
                let a = flow.answers();
                if next == Next::Probe {
                    if let Ok(url) = probe_account_url(&a.base_url, &a.api_kind) {
                        println!("Probing GET {url} …");
                    }
                    let report = probe_account(&a.base_url, &a.api_kind, &a.api_key).await;
                    if !report.ok {
                        reply = flow.account_probe_failed(&report);
                        continue;
                    }
                    println!("{}", report.ok_line());
                }
                let id = id.or(flow.account_id()).ok_or("no account id")?.to_string();
                // Re-check: another process may have taken the id meanwhile.
                check_new_account(home, &id)?;
                finish_account(home, &id, &a)?;
                println!("{}", discover_new_account(home, &id).await);
                return Ok(());
            }
            Next::Abort => return Ok(()),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account_editor_home() -> (tempfile::TempDir, String) {
        let home = tempfile::tempdir().unwrap();
        let original = r#"[accounts.office]
base_url = "https://office.example.invalid/v1?private-query=hidden#private-fragment"
api_kind = "openai"
key_env = "OLD_ENV_NAME"
max_concurrency = 4
discovery = "anthropic"
discovery_ttl_hours = 3
"#.to_string();
        std::fs::write(home.path().join(crate::account::FILE_NAME), &original).unwrap();
        (home, original)
    }

    #[test]
    fn account_editor_keep_and_cancel_write_nothing_and_hide_original_url_components() {
        let (home, original) = account_editor_home();
        for confirm in ["n", "y"] {
            let mut editor = AccountEditor::open(home.path(), "office").unwrap();
            assert!(editor.masked());
            assert!(editor.prompt().contains("https://office.example.invalid"));
            assert!(!editor.prompt().contains("private-query") && !editor.prompt().contains("private-fragment"));
            for _ in 0..4 { assert!(matches!(editor.answer("").unwrap(), AccountEditReply::Ask)); }
            let reply = editor.answer(confirm).unwrap();
            assert!(matches!((confirm, reply), ("n", AccountEditReply::Cancel) | ("y", AccountEditReply::Saved(false))));
            assert_eq!(std::fs::read_to_string(home.path().join(crate::account::FILE_NAME)).unwrap(), original);
            assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 1, "no backup, lock or key was created");
        }
    }

    #[test]
    fn account_editor_requires_new_credentials_at_new_origin_and_rotates_without_probe() {
        use crate::{account::AccountStore, discovery};
        let (home, original) = account_editor_home();
        let store = AccountStore::load_in(home.path()).unwrap();
        let old = &store.accounts()["office"];
        discovery::seed_cache(home.path(), "office", old, &["gpt-5.4"]);
        let mut editor = AccountEditor::open(home.path(), "office").unwrap();
        assert!(editor.answer("https://secret-user:secret-pass@new.example.invalid/v1").is_err());
        assert!(editor.answer("https://new.example.invalid/v1?key=example").is_err());
        for answer in ["https://new.example.invalid/v2", "anthropic", "fallback"] {
            editor.answer(answer).unwrap();
        }
        assert!(editor.answer("").is_err());
        editor.answer("env").unwrap();
        assert!(editor.masked());
        assert!(editor.answer("OLD_ENV_NAME").is_err());
        drop(editor);
        assert_eq!(std::fs::read_to_string(home.path().join(crate::account::FILE_NAME)).unwrap(), original);
        let mut editor = AccountEditor::open(home.path(), "office").unwrap();
        for answer in ["https://new.example.invalid/v2", "anthropic", "fallback", "file"] {
            editor.answer(answer).unwrap();
        }
        assert!(editor.masked());
        let fixture_key = "fake-rotated-key-for-test-only";
        editor.answer(fixture_key).unwrap();
        assert!(!editor.prompt().contains(fixture_key));
        assert!(editor.prompt().contains("https://new.example.invalid"));
        assert!(matches!(editor.answer("y").unwrap(), AccountEditReply::Saved(true)));
        let saved = AccountStore::load_in(home.path()).unwrap();
        let account = &saved.accounts()["office"];
        assert_eq!(account.base_url, "https://new.example.invalid/v2");
        assert_eq!(account.api_kind.as_deref(), Some("anthropic"));
        assert_eq!(account.vendor.as_deref(), Some("fallback"));
        assert_eq!(account.max_concurrency, old.max_concurrency);
        assert_eq!(account.discovery, old.discovery);
        assert_eq!(account.discovery_ttl_hours, old.discovery_ttl_hours);
        assert_eq!(account.resolve_key(home.path(), &|_| None).unwrap(), fixture_key);
        assert_eq!(discovery::snapshot(home.path(), "office", account).source, discovery::Source::Catalogue);
        let text = std::fs::read_to_string(home.path().join(crate::account::FILE_NAME)).unwrap();
        assert!(!text.contains(fixture_key) && !text.contains("OLD_ENV_NAME"));
        let backup = home.path().join("accounts.toml.bak");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(backup.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn account_editor_rejects_concurrent_edits_before_writing_a_new_key() {
        let (home, original) = account_editor_home();
        let mut editor = AccountEditor::open(home.path(), "office").unwrap();
        for answer in ["", "", "", "file", "fake-key"] { editor.answer(answer).unwrap(); }
        let path = home.path().join(crate::account::FILE_NAME);
        let changed = original.replace("max_concurrency = 4", "max_concurrency = 5");
        std::fs::write(&path, &changed).unwrap();
        assert!(editor.answer("y").err().unwrap().contains("changed while the wizard was open"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), changed);
        assert!(!home.path().join("accounts").exists());
    }

    fn ask(r: &Reply) -> &str {
        match &r.next {
            Next::Ask(p) => p,
            other => panic!("expected a question, got {other:?}"),
        }
    }

    #[test]
    fn account_flow_suggests_preset_slug_and_exposes_the_id() {
        let (mut f, r) = Flow::start_account(vec![]);
        assert_eq!(ask(&r), "Choice [1]: ");
        assert_eq!(f.account_id(), None);
        let r = f.answer("2");
        assert_eq!(ask(&r), "account id [deepseek]: ");
        assert!(!f.asking_secret());
        let r = f.answer("");
        assert_eq!(ask(&r), "api key: ", "accounts never ask a model");
        assert_eq!(f.account_id(), Some("deepseek"));
        assert_eq!(f.answer("sk-1").next, Next::Probe);
        assert_eq!(f.answers().model, "");
        assert_eq!(f.answers().base_url, "https://api.deepseek.com/v1");
        for (i, slug) in [(1, "openai"), (3, "anthropic"), (4, "gemini"), (5, "kimi"), (6, "glm"), (7, "minimax"), (8, "qwen")] {
            let (mut f, _) = Flow::start_account(vec![]);
            assert_eq!(ask(&f.answer(&i.to_string())), format!("account id [{slug}]: "));
        }
    }

    #[test]
    fn glm_flow_shows_default_endpoint_and_current_flagship() {
        let (mut f, _) = Flow::start_account(vec![]);
        let r = f.answer("6");
        assert!(r.lines.iter().any(|line| line == "default endpoint: https://open.bigmodel.cn/api/paas/v4"), "{r:?}");
        assert_eq!(ask(&f.answer("")), "api key: ", "accounts never ask a model");
        let (mut f, _) = Flow::start(WizardDraft::default());
        assert_eq!(ask(&f.answer("6")), "model [glm-5.4]: ");
        assert_eq!(f.answer("glm-5-4").next, Next::Ask("api key: ".into()));
        let r = f.probe_failed("HTTP 400");
        assert!(r.lines.iter().any(|line| line.contains("GLM model IDs use dots, e.g. glm-5.4")), "{r:?}");
    }

    #[test]
    fn account_flow_suffixes_taken_ids() {
        let (mut f, _) = Flow::start_account(vec!["kimi".into(), "kimi-2".into()]);
        assert_eq!(ask(&f.answer("5")), "account id [kimi-3]: ");
        f.answer("");
        assert_eq!(f.account_id(), Some("kimi-3"));
        assert_eq!(unique_id("glm", &[]), "glm");
        assert_eq!(unique_id("glm", &["glm".into()]), "glm-2");
    }

    #[test]
    fn account_flow_reasks_invalid_or_taken_ids() {
        let (mut f, _) = Flow::start_account(vec!["work".into()]);
        f.answer("1");
        let r = f.answer("bad id!");
        assert!(r.lines[0].contains("invalid account id"), "{r:?}");
        assert_eq!(ask(&r), "account id [openai]: ");
        let r = f.answer("work");
        assert!(r.lines[0].contains("already exists"), "{r:?}");
        assert_eq!(ask(&r), "account id [openai]: ");
        assert_eq!(f.account_id(), None);
        let r = f.answer("office");
        assert_eq!(ask(&r), "api key: ");
        assert_eq!(f.account_id(), Some("office"));
    }

    #[test]
    fn account_flow_custom_derives_id_from_host_and_edit_keeps_it() {
        let custom = PROVIDER_PRESETS.len().to_string();
        let (mut f, _) = Flow::start_account(vec!["ollama".into()]);
        f.answer(&custom);
        f.answer("http://localhost:11434/v1");
        assert_eq!(ask(&f.answer("")), "account id [ollama-2]: ");
        assert_eq!(f.answer("").next, Next::Probe, "no model; localhost needs no key");
        f.probe_failed("down");
        assert_eq!(ask(&f.answer("e")), "Choice [1]: ");
        f.answer(&custom);
        assert_eq!(ask(&f.answer("")), "api_kind [openai/anthropic] [openai]: ");
        assert_eq!(ask(&f.answer("")), "account id [ollama-2]: ", "edit offers the previous id");
        assert_eq!(f.answer("").next, Next::Probe);
        assert_eq!(f.account_id(), Some("ollama-2"));
        assert_eq!(f.answers().base_url, "http://localhost:11434/v1");

        for (url, slug) in [
            ("http://127.0.0.1:8080/v1", "local"),
            ("http://localhost:1234", "local"),
            ("https://gateway.example/v1", "gateway"),
            ("https://api.foo.com/v1", "foo"),
            ("https://llm.my_corp.internal/v1", "my_corp"),
            ("https://openrouter.ai/api/v1", "openrouter"),
            ("http://10.0.0.5:8000/v1", "custom"),
            ("not a url", "custom"),
        ] {
            assert_eq!(custom_slug(url), slug, "{url}");
            assert!(crate::account::validate_id(&custom_slug(url)).is_ok());
        }
        assert_eq!(sanitize_id("My Host.Name!"), "my-host-name");
    }

    #[test]
    fn profile_flow_never_asks_an_account_id() {
        let (mut f, _) = Flow::start(WizardDraft::default());
        assert_eq!(ask(&f.answer("2")), "model [deepseek-chat]: ");
        let (mut f, _) = Flow::start(WizardDraft::default());
        f.answer(&PROVIDER_PRESETS.len().to_string());
        f.answer("https://gateway.example/v1");
        assert_eq!(ask(&f.answer("")), "model: ");
        assert_eq!(f.account_id(), None);
    }

    #[test]
    fn start_account_flow_validates_a_given_id_and_lists_existing_ones() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(crate::account::FILE_NAME),
            "[accounts.openai]\nbase_url = \"https://api.openai.com/v1\"\napi_kind = \"openai\"\nkey_env = \"X\"\n").unwrap();
        assert!(start_account_flow(home.path(), Some("openai")).unwrap_err().contains("already exists"));
        assert!(start_account_flow(home.path(), Some("bad id")).is_err());
        let (mut f, _) = start_account_flow(home.path(), Some("fresh")).unwrap();
        assert_eq!(ask(&f.answer("1")), "api key: ", "a given id skips the id and model questions");
        assert_eq!(f.answer("sk-1").next, Next::Probe);
        assert_eq!(f.answers().base_url, "https://api.openai.com/v1");
        let (mut f, _) = start_account_flow(home.path(), None).unwrap();
        assert_eq!(ask(&f.answer("1")), "account id [openai-2]: ");
    }

    #[test]
    fn account_flow_never_asks_a_model_and_can_save_after_a_failed_probe() {
        let custom = PROVIDER_PRESETS.len().to_string();
        let mut prompts = Vec::new();
        let (mut f, r) = Flow::start_account(vec![]);
        prompts.push(ask(&r).to_string());
        for input in [custom.as_str(), "https://gw.example/v1", "anthropic", "gw"] {
            let r = f.answer(input);
            prompts.push(ask(&r).to_string());
        }
        assert!(prompts.iter().all(|p| !p.contains("model")), "{prompts:?}");
        assert_eq!(prompts.last().unwrap(), "api key: ");
        assert_eq!(f.answer("k-1").next, Next::Probe);
        let a = f.answers();
        assert_eq!((a.base_url.as_str(), a.api_kind.as_str(), a.model.as_str()), ("https://gw.example/v1", "anthropic", ""));
        let report = ProbeReport::failed("https://gw.example/v1/models".into(), Some(405), Some("no".into()), status_hint(405));
        let r = f.account_probe_failed(&report);
        assert_eq!(r.lines, ["probe failed: HTTP 405", "response: no",
            "hint: the service does not allow listing models; choose `s` to save without the probe"]);
        assert_eq!(ask(&r), "retry / edit / save anyway / abort? [r/e/s/a]: ");
        assert_eq!(f.answer("s").next, Next::SaveUnprobed);
        // Profiles have no "save anyway".
        let (mut f, _) = Flow::start(WizardDraft::default());
        f.answer("1"); f.answer(""); f.answer("k");
        f.probe_failed("x");
        assert_eq!(f.answer("s").next, Next::Abort);
    }

    #[test]
    fn probe_account_url_follows_discovery_rules() {
        for (base, kind, want) in [
            ("https://api.example.com/v1", "openai", "https://api.example.com/v1/models"),
            ("https://api.example.com/v1/", "openai", "https://api.example.com/v1/models"),
            ("https://api.example.com", "openai", "https://api.example.com/models"),
            ("https://open.bigmodel.cn/api/paas/v4", "openai", "https://open.bigmodel.cn/api/paas/v4/models"),
            ("https://api.example.com/v1", "anthropic", "https://api.example.com/v1/models"),
            ("https://api.example.com", "anthropic", "https://api.example.com/v1/models"),
            ("https://gw.example:8443/anthropic", "anthropic", "https://gw.example:8443/anthropic/v1/models"),
            ("https://api.example.com/v1?key=SECRET#frag", "openai", "https://api.example.com/v1/models"),
        ] {
            let url = probe_account_url(base, kind).unwrap();
            assert_eq!(display_url(&url), want, "{base} {kind}");
            assert_eq!(url.query(), None);
        }
        assert!(probe_account_url("https://u:p@api.example.com/v1", "openai").is_err());
        assert!(probe_account_url("ftp://api.example.com", "openai").is_err());
        assert!(probe_account_url("nope", "openai").is_err());
    }

    #[test]
    fn redact_detail_hides_keys_tokens_and_queries() {
        let key = "my-secret-key-123";
        let body = format!("bad key {key} or sk-abcDEF012 at https://u:pw@h.example/v1/x?token=T0P&x=1 \u{1b}[31mBearer ABCDEFGHIJKLMNOPQRSTUVWXYZ0123\n done");
        let d = redact_detail(&body, key);
        for leak in [key, "sk-abc", "T0P", "pw@", "ABCDEFGHIJ", "\u{1b}", "\n"] {
            assert!(!d.contains(leak), "{leak} in {d}");
        }
        assert!(d.contains("bad key ***") && d.contains("https://***@h.example/v1/x?***") && d.contains("done"), "{d}");
        assert_eq!(redact_detail(r#"{"error":{"message":"Invalid API key sk-zzz","type":"auth"}}"#, "k"), "Invalid API key ***");
        assert_eq!(redact_detail(r#"{"message":"Not Found"}"#, ""), "Not Found");
        let long = "word ".repeat(200);
        let d = redact_detail(&long, "");
        assert_eq!(d.chars().count(), DETAIL_CHARS + 1);
        assert!(d.ends_with('…'));
    }

    #[test]
    fn status_hints_name_the_likely_cause() {
        for (s, needle) in [(401, "API key"), (403, "API key"), (404, "/v1"), (405, "`s`"), (429, "rate limited"), (500, "server error"), (503, "server error")] {
            assert!(status_hint(s).unwrap().contains(needle), "{s}");
        }
        assert_eq!(status_hint(418), None);
        let r = ProbeReport::failed(String::new(), None, Some("connection failed".into()), Some("check the host".into()));
        assert_eq!(r.failure_lines(), ["probe failed: connection failed", "hint: check the host"]);
    }

    /// Answers every connection with `status` and `body`; returns the base
    /// URL and the request heads seen.
    async fn mock(status: u16, body: &'static str) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut buf = [0u8; 2048];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match s.read(&mut buf).await { Ok(0) | Err(_) => return, Ok(n) => req.extend_from_slice(&buf[..n]) }
                    }
                    log.lock().unwrap().push(String::from_utf8_lossy(&req).into_owned());
                    let resp = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });
        (base, seen)
    }

    fn local_client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(5)).build().unwrap()
    }

    #[tokio::test]
    async fn probe_account_counts_chat_models_and_explains_failures() {
        let (base, seen) = mock(200, r#"{"data":[{"id":"gpt-4o"},{"id":"text-embedding-3-small"},{"id":"o3"}]}"#).await;
        let r = probe_account_with(&local_client(), &format!("{base}/v1"), "openai", "sk-local-1").await;
        assert!(r.ok, "{r:?}");
        assert_eq!(r.url, format!("{base}/v1/models"));
        assert_eq!(r.chat_models, Some(2));
        assert_eq!(r.ok_line(), "probe OK · 2 chat models");
        let head = seen.lock().unwrap()[0].to_ascii_lowercase();
        assert!(head.starts_with("get /v1/models ") && head.contains("authorization: bearer sk-local-1"), "{head}");

        let (base, seen) = mock(200, r#"{"data":[{"id":"claude-x"}],"has_more":false}"#).await;
        let r = probe_account_with(&local_client(), &base, "anthropic", "ak-1").await;
        assert_eq!(r.chat_models, Some(1), "{r:?}");
        let head = seen.lock().unwrap()[0].to_ascii_lowercase();
        assert!(head.starts_with("get /v1/models ") && head.contains("x-api-key: ak-1") && head.contains("anthropic-version: 2023-06-01"), "{head}");

        let (base, _) = mock(401, r#"{"error":{"message":"Incorrect API key provided: sk-local-1. See https://x.example/k?a=b"}}"#).await;
        let r = probe_account_with(&local_client(), &format!("{base}/v1"), "openai", "sk-local-1").await;
        assert_eq!((r.ok, r.status), (false, Some(401)));
        let lines = r.failure_lines();
        assert_eq!(lines[0], "probe failed: HTTP 401");
        assert!(lines[1].starts_with("response: Incorrect API key provided: ***") && !lines[1].contains("a=b"), "{lines:?}");
        assert!(lines[2].contains("API key"), "{lines:?}");

        let (base, _) = mock(404, "<html>nope</html>").await;
        let r = probe_account_with(&local_client(), &format!("{base}/v1/v1"), "openai", "k").await;
        assert_eq!(r.failure_lines()[2], format!("hint: {}", status_hint(404).unwrap()));

        let (base, _) = mock(200, "not json").await;
        let r = probe_account_with(&local_client(), &base, "openai", "k").await;
        assert!(!r.ok && r.detail.unwrap().starts_with("not a model list"));

        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let r = probe_account_with(&local_client(), &format!("http://127.0.0.1:{port}/v1"), "openai", "k").await;
        assert_eq!((r.ok, r.status, r.detail.as_deref()), (false, None, Some("connection failed")));
        assert!(r.hint.unwrap().contains("host, port"));
    }

    #[test]
    fn flow_preset_path_asks_model_then_key_then_probes() {
        let (mut f, r) = Flow::start(WizardDraft::default());
        assert!(r.lines.iter().any(|l| l.contains("1) OpenAI")));
        assert_eq!(ask(&r), "Choice [1]: ");
        assert!(f.answer("99").lines[0].contains("invalid"));
        let r = f.answer("2");
        assert_eq!(ask(&r), "model [deepseek-chat]: ");
        let r = f.answer("");
        assert_eq!(ask(&r), "api key: ");
        assert!(f.asking_secret());
        assert!(f.answer("").lines[0].contains("required"));
        assert_eq!(f.answer("sk-1").next, Next::Probe);
        assert_eq!(
            f.answers(),
            Answers {
                base_url: "https://api.deepseek.com/v1".into(),
                api_kind: "openai".into(),
                model: "deepseek-chat".into(),
                api_key: "sk-1".into(),
            }
        );
    }

    #[test]
    fn flow_custom_localhost_skips_the_key_and_uses_draft_defaults() {
        let draft = WizardDraft {
            base_url: Some("http://localhost:8080/v1".into()),
            api_kind: None,
            model: Some("qwen".into()),
            api_key: None,
        };
        let (mut f, _) = Flow::start(draft);
        let r = f.answer(&PROVIDER_PRESETS.len().to_string());
        assert!(r.lines.iter().any(|l| l.contains("Ollama") && l.contains("http://localhost:11434/v1")));
        assert_eq!(ask(&r), "base_url [http://localhost:8080/v1]: ");
        let r = f.answer("");
        assert_eq!(ask(&r), "api_kind [openai/anthropic] [openai]: ");
        assert!(f.answer("grpc").lines[0].contains("must be"));
        let r = f.answer("");
        assert_eq!(ask(&r), "model [qwen]: ");
        assert_eq!(f.answer("").next, Next::Probe, "localhost needs no key");
        let a = f.answers();
        assert_eq!((a.model.as_str(), a.api_key.as_str()), ("qwen", ""));
    }

    #[test]
    fn flow_probe_failure_offers_retry_edit_abort() {
        let (mut f, _) = Flow::start(WizardDraft::default());
        f.answer("1");
        f.answer("my-model");
        f.answer("sk-x");
        let r = f.probe_failed("HTTP 401");
        assert!(r.lines[0].contains("HTTP 401"));
        assert_eq!(f.answer("r").next, Next::Probe);
        f.probe_failed("again");
        let r = f.answer("e");
        assert_eq!(ask(&r), "Choice [1]: ", "edit starts over");
        f.answer("1");
        let r = f.answer("");
        assert_eq!(ask(&r), "api key [•••• saved, Enter to reuse]: ");
        assert!(!ask(&r).contains("sk-x"), "a saved key is never displayed");
        let r = f.answer("");
        assert_eq!(r.next, Next::Probe, "the key typed before is now the default");
        assert_eq!(f.answers().api_key, "sk-x");
        f.probe_failed("x");
        assert_eq!(f.answer("a").next, Next::Abort);
    }

    #[test]
    fn finish_writes_config_and_key_into_the_profile_folder() {
        let home = tempfile::tempdir().unwrap();
        let dir = crate::profile::prepare_dir_in(home.path(), "office").unwrap();
        let t = WizardTarget::for_profile(home.path(), "office");
        assert_eq!(t.cfg_path, dir.join("config.toml"));
        assert_eq!(t.key_path, dir.join("api_key"));
        let a = Answers {
            base_url: "https://gw.example/v1".into(),
            api_kind: "openai".into(),
            model: "office-model".into(),
            api_key: "sk-office".into(),
        };
        std::fs::write(&t.draft_path, "x").unwrap();
        finish(&t, &a).unwrap();
        assert!(!t.draft_path.exists(), "draft removed on success");
        assert_eq!(std::fs::read_to_string(&t.key_path).unwrap(), "sk-office");
        let cfg = crate::config::load_config_from(Some(&t.cfg_path), home.path()).unwrap();
        assert_eq!(cfg.model.as_deref(), Some("office-model"));
        let ep = crate::profile::resolve_endpoint(&cfg, |_| None).unwrap();
        assert_eq!(ep.api_key, "sk-office", "the profile's own key file is used");
        assert_eq!(crate::profile::list_in(home.path()), vec!["default", "office"]);
        // default keeps its historical locations.
        let d = WizardTarget::for_profile(home.path(), crate::profile::DEFAULT);
        assert_eq!(d.cfg_path, home.path().join("config.toml"));
        assert_eq!(d.key_path, home.path().join("api_key"));
    }

    #[test]
    fn clean_input_strips_one_pair_of_quotes() {
        assert_eq!(clean_input("  \"sk-1\" \n"), "sk-1");
        assert_eq!(clean_input("'a'"), "a");
        assert_eq!(clean_input("\"a"), "\"a");
    }

    #[test]
    fn presets_end_with_custom() {
        assert_eq!(PROVIDER_PRESETS.len(), 9);
        assert!(PROVIDER_PRESETS.last().unwrap().is_custom);
        // Non-Custom entries have non-empty fields and valid api_kind.
        for p in &PROVIDER_PRESETS[..PROVIDER_PRESETS.len() - 1] {
            assert!(!p.is_custom, "{} should not be custom", p.label);
            assert!(!p.base_url.is_empty(), "{} has empty base_url", p.label);
            assert!(!p.default_model.is_empty(), "{} has empty model", p.label);
            assert!(
                p.api_kind == "openai" || p.api_kind == "anthropic",
                "{} has bad api_kind {}",
                p.label,
                p.api_kind
            );
        }
    }

    #[test]
    fn preset_order_matches_spec() {
        let labels: Vec<&str> = PROVIDER_PRESETS.iter().map(|p| p.label).collect();
        assert_eq!(labels[0], "OpenAI");
        assert_eq!(labels[1], "DeepSeek");
        assert_eq!(labels[2], "Anthropic");
        assert_eq!(labels[3], "Gemini");
        assert!(labels[4].starts_with("Kimi"));
        assert!(labels[5].starts_with("GLM"));
        assert_eq!(labels[6], "MiniMax");
        assert!(labels[7].starts_with("Qwen"));
        assert_eq!(labels[8], "Custom");
        assert!(!labels.iter().any(|l| l.contains("Ollama") || l.contains("gateway")));
    }

    /// Each preset's endpoint resolves to the vendor whose quirks it needs.
    #[test]
    fn preset_base_urls_sniff_to_the_expected_vendor() {
        let vendor = |label: &str| {
            let p = PROVIDER_PRESETS.iter().find(|p| p.label.starts_with(label)).unwrap();
            crate::vendor::pick_vendor(None, Some(p.base_url), p.default_model).id()
        };
        assert_eq!(vendor("GLM"), "zai");
        assert_eq!(vendor("MiniMax"), "minimax");
        assert_eq!(vendor("Qwen"), "qwen");
        assert_eq!(vendor("DeepSeek"), "deepseek");
        assert_eq!(vendor("Anthropic"), "anthropic");
    }

    #[test]
    fn local_ollama_is_recognized_by_port() {
        assert!(is_local_ollama("http://localhost:11434/v1"));
        assert!(is_local_ollama("http://127.0.0.1:11434"));
        assert!(!is_local_ollama("http://localhost:8080/v1"));
        assert!(!is_local_ollama("https://example.com:11434/v1"));
    }

    #[test]
    fn is_localhost_recognizes_local_forms() {
        assert!(is_localhost("http://localhost:11434/v1"));
        assert!(is_localhost("http://127.0.0.1:8080"));
        assert!(is_localhost("http://0.0.0.0:1234/v1"));
        assert!(!is_localhost("https://api.openai.com/v1"));
        assert!(!is_localhost("https://api.deepseek.com/v1"));
    }

    #[cfg(unix)]
    #[test]
    fn write_key_file_sets_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let mut path = std::env::temp_dir();
        path.push(format!("nanopi-wizard-key-{}", crate::util::uuid::v7()));
        write_key_file(&path, "sk-xxxx").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "expected 0600, got {:o}", mode);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents, "sk-xxxx");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn write_config_toml_round_trips_through_loader() {
        let mut path = std::env::temp_dir();
        path.push(format!("nanopi-wizard-cfg-{}.toml", crate::util::uuid::v7()));
        write_config_toml(
            &path,
            "gpt-4o-mini",
            "https://api.openai.com/v1",
            "openai",
            Some("/home/u/.nanopi/api_key"),
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# generated by `nanopi init`"));
        let cfg: crate::config::Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg.model.as_deref(), Some("gpt-4o-mini"));
        assert_eq!(cfg.base_url.as_deref(), Some("https://api.openai.com/v1"));
        assert_eq!(cfg.api_kind.as_deref(), Some("openai"));
        assert_eq!(
            cfg.api_key_file.as_deref(),
            Some(std::path::Path::new("/home/u/.nanopi/api_key"))
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn write_config_toml_round_trips_a_windows_path() {
        // Regression: the wizard used to emit the literal
        // "~/.nanopi/api_key", which the reader couldn't expand on
        // Windows (no $HOME) — every first run died with os error 3.
        // Now it emits the absolute path, so backslashes must survive
        // TOML escaping intact.
        let mut path = std::env::temp_dir();
        path.push(format!(
            "nanopi-wizard-cfg-win-{}.toml",
            crate::util::uuid::v7()
        ));
        let key = r"C:\Users\dell\.nanopi\api_key";
        write_config_toml(
            &path,
            "gpt-4o-mini",
            "https://api.openai.com/v1",
            "openai",
            Some(key),
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(r"C:\\Users\\dell"), "unescaped: {text}");
        let cfg: crate::config::Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg.api_key_file.as_deref(), Some(std::path::Path::new(key)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn write_config_toml_localhost_still_emits_api_key_file() {
        // Regression: wizard used to omit api_key_file for localhost,
        // which broke the next `nanopi` launch with "no api_key" error.
        // Now it always points at the (possibly empty) key file.
        let mut path = std::env::temp_dir();
        path.push(format!(
            "nanopi-wizard-cfg-ollama-{}.toml",
            crate::util::uuid::v7()
        ));
        write_config_toml(
            &path,
            "llama3.2",
            "http://localhost:11434/v1",
            "openai",
            Some("/home/u/.nanopi/api_key"),
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("api_key_file"), "got: {text}");
        let cfg: crate::config::Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg.model.as_deref(), Some("llama3.2"));
        assert_eq!(
            cfg.api_key_file.as_deref(),
            Some(std::path::Path::new("/home/u/.nanopi/api_key"))
        );
        let _ = std::fs::remove_file(&path);
    }
}

use crate::config::WorkPreference;

/// What a profile already stores, as the TUI profile editor starts from it.
#[derive(Default)]
pub(crate) struct ProfileCurrent {
    pub model: Option<String>,
    pub pool: Option<Vec<String>>,
    pub preference: Option<WorkPreference>,
    pub disabled: Vec<String>,
}

pub(crate) struct ProfileAnswers {
    pub model: Option<String>,
    pub pool: Option<Vec<String>>,
    pub preference: WorkPreference,
    /// None keeps stored rules; Some(empty) clears them.
    pub disabled: Option<Vec<String>>,
}

fn tier_rank(m: &crate::worker_routing::WorkerModel) -> u8 {
    use crate::models::{Tags, Tier};
    if crate::models::is_frontier(&m.model) { return 0; }
    match m.tags.tier {
        Some(Tier::Mid) => 1,
        Some(Tier::Small) => 2,
        _ if m.tags != Tags::EMPTY => 3,
        _ => 4,
    }
}

/// The setup catalogue: grouped by account (stable, as configured), best
/// tier first, then id; plus which rows are dated snapshots whose undated
/// alias is also listed (hidden unless asked for). Used by the TUI profile
/// editor.
pub(crate) fn ordered_catalogue(mut models: Vec<crate::worker_routing::WorkerModel>) -> (Vec<crate::worker_routing::WorkerModel>, Vec<bool>) {
    let order: Vec<String> = models.iter().fold(Vec::new(), |mut acc, m| {
        if !acc.contains(&m.account) { acc.push(m.account.clone()); }
        acc
    });
    models.sort_by(|a, b| {
        let pos = |m: &crate::worker_routing::WorkerModel| order.iter().position(|x| *x == m.account);
        pos(a).cmp(&pos(b)).then(tier_rank(a).cmp(&tier_rank(b))).then_with(|| a.model.cmp(&b.model))
    });
    let hidden: Vec<bool> = models
        .iter()
        .map(|m| {
            crate::models::undated_alias(&m.model).is_some_and(|alias| {
                models.iter().any(|o| o.account == m.account && o.model.eq_ignore_ascii_case(alias))
            })
        })
        .collect();
    (models, hidden)
}

/// Edit only the requested keys under the account/profile write lock.
fn edit_routing_profile<T>(home: &Path, path: &Path, edit: impl FnOnce(&crate::config::Config, &mut toml_edit::DocumentMut) -> Result<T, String>) -> Result<T, String> {
    std::fs::create_dir_all(home).map_err(|_| "Cannot create the nanopi directory")?;
    let _lock = crate::migration::lock_accounts(home).map_err(|_| "Cannot lock the active profile")?;
    let original = match path.symlink_metadata() {
        Ok(m) if m.is_file() => Some(std::fs::read_to_string(path).map_err(|_| "Cannot read active profile")?),
        Ok(_) => return Err("Active profile must be a regular file, not a symlink".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err("Cannot inspect active profile".into()),
    };
    let text = original.as_deref().unwrap_or("");
    let cfg = toml::from_str(text).map_err(|_| "Invalid active profile TOML")?;
    let mut doc = text.parse::<toml_edit::DocumentMut>().map_err(|_| "Invalid active profile TOML")?;
    let result = edit(&cfg, &mut doc)?;
    let updated = doc.to_string();
    if updated == text { return Ok(result); }
    toml::from_str::<crate::config::Config>(&updated).map_err(|_| "Invalid routing configuration")?;
    if let Some(original) = original {
        crate::migration::backup_preserving_existing(path, &original).map_err(|_| "Cannot back up active profile")?;
    }
    crate::migration::publish(path, &updated, true).map_err(|_| "Cannot save active profile")?;
    Ok(result)
}

fn routing_table<'a>(doc: &'a mut toml_edit::DocumentMut, key: &str) -> Result<&'a mut dyn toml_edit::TableLike, String> {
    let entry = doc.entry(key).or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
    entry.as_table_like_mut().ok_or_else(|| format!("[{key}] must be a table"))
}

fn set_routing_key(table: &mut dyn toml_edit::TableLike, key: &str, mut value: toml_edit::Item) {
    if let (Some(old), Some(new)) = (table.get(key).and_then(toml_edit::Item::as_value), value.as_value_mut()) {
        *new.decor_mut() = old.decor().clone();
    }
    table.insert(key, value);
}

pub(crate) fn save_profile_setup(home: &Path, path: &Path, a: &ProfileAnswers) -> Result<(), String> {
    use toml_edit::{value, Array};
    edit_routing_profile(home, path, |_, doc| {
        let orch = routing_table(doc, "orchestrator")?;
        if let Some(model) = &a.model {
            set_routing_key(orch, "model", value(model));
            orch.remove("legacy_compat");
        }
        set_routing_key(orch, "preference", value(a.preference.as_str()));
        if let Some(disabled) = &a.disabled {
            if disabled.is_empty() { doc.remove("disabled_models"); }
            else {
                let rules = disabled.iter().map(String::as_str).collect::<Array>();
                // Top-level keys must precede tables in TOML.
                let mut item = value(rules);
                if let Some(old) = doc.get("disabled_models").and_then(toml_edit::Item::as_value) {
                    if let Some(new) = item.as_value_mut() { *new.decor_mut() = old.decor().clone(); }
                }
                doc.insert("disabled_models", item);
            }
        }
        if let Some(pool) = &a.pool {
            let workers = routing_table(doc, "workers")?;
            set_routing_key(workers, "pool", value(pool.iter().map(String::as_str).collect::<Array>()));
        }
        Ok(())
    })
}

#[cfg(test)]
mod profile_setup_tests {
    use super::*;

    fn wm(id: &str, tier: Option<crate::models::Tier>) -> crate::worker_routing::WorkerModel {
        let (account, model) = id.split_once('/').unwrap();
        let mut tags = crate::models::Tags::EMPTY;
        tags.tier = tier;
        crate::worker_routing::WorkerModel { id: id.into(), account: account.into(), model: model.into(), tags, context: None, max_difficulty: crate::worker_routing::default_max_difficulty(model) }
    }

    #[test]
    fn dated_snapshots_collapse_and_sort_groups_by_account() {
        use crate::models::Tier;
        let (models, hidden) = ordered_catalogue(vec![
            wm("office/zz-unknown", None),
            wm("office/claude-opus-5-5-20261130", Some(Tier::Frontier)),
            wm("office/claude-opus-5-5", None),
            wm("office/gpt-4.1-2025-04-14", Some(Tier::Mid)),
            wm("office/gpt-4.1", Some(Tier::Mid)),
            wm("office/claude-sonnet-4-5", Some(Tier::Mid)),
            wm("office/claude-haiku-4-5-20251001", Some(Tier::Small)),
            wm("home/qwen3-max", Some(Tier::Mid)),
        ]);
        let pos = |id: &str| models.iter().position(|m| m.id == id).unwrap();
        // Dated with alias hidden; dated without alias kept.
        assert!(hidden[pos("office/claude-opus-5-5-20261130")]);
        assert!(hidden[pos("office/gpt-4.1-2025-04-14")]);
        assert!(!hidden[pos("office/claude-haiku-4-5-20251001")]);
        assert_eq!(hidden.iter().filter(|h| **h).count(), 2);
        // Accounts keep their configured order; within one, best tier first.
        assert_eq!(pos("office/claude-opus-5-5"), 0);
        assert!(pos("office/zz-unknown") > pos("office/claude-haiku-4-5-20251001"));
        assert!(pos("home/qwen3-max") > pos("office/zz-unknown"));
    }

    #[test]
    fn saves_only_target_profile_and_rewrites_its_routing() {
        let home = tempfile::tempdir().unwrap();
        let original = "# keep me\n[orchestrator]\nmodel='office/old'\n[workers]\npool=['office/*']\nauto_worktree=true\n";
        let active = home.path().join("config.toml");
        std::fs::write(&active, original).unwrap();
        let work = crate::profile::create_in(home.path(), "work", Some(&active)).unwrap();
        let a = ProfileAnswers { model: Some("office/new".into()), pool: Some(vec![]), preference: WorkPreference::HighQuality, disabled: Some(vec!["home/*".into(), "office/org/model".into()]) };
        save_profile_setup(home.path(), &work, &a).unwrap();
        let updated = std::fs::read_to_string(&work).unwrap();
        let cfg: crate::config::Config = toml::from_str(&updated).unwrap();
        assert_eq!(cfg.named_model().unwrap().to_string(), "office/new");
        assert_eq!(cfg.work_preference(), Some(WorkPreference::HighQuality));
        assert_eq!(cfg.workers.unwrap().auto_worktree, Some(true));
        assert!(updated.contains("# keep me"));
        assert!(updated.find("disabled_models").unwrap() < updated.find("[orchestrator]").unwrap());
        let main: crate::config::Config = toml::from_str(&std::fs::read_to_string(&active).unwrap()).unwrap();
        assert!(main.disabled_models.is_empty(), "rules are per profile");
        assert_eq!(std::fs::read_to_string(&active).unwrap(), original);
        assert_eq!(std::fs::read_to_string(work.with_extension("toml.bak")).unwrap(), original);
        // Clearing the rules removes the key entirely.
        save_profile_setup(home.path(), &work, &ProfileAnswers { model: None, pool: None,
            preference: WorkPreference::Auto, disabled: Some(vec![]) }).unwrap();
        let text = std::fs::read_to_string(&work).unwrap();
        assert!(!text.contains("disabled_models"), "{text}");
        assert_eq!(toml::from_str::<crate::config::Config>(&text).unwrap().work_preference(), Some(WorkPreference::Auto));
    }
}
