//! First-run wizard for nanopi.
//!
//! Bootstraps `~/.nanopi/config.toml` when a user runs nanopi with no
//! config, no env vars, and no CLI creds. Also reachable explicitly via
//! `nanopi init`, and for a named profile via `nanopi --profile NAME
//! init` or the TUI's `/profile create NAME`, which write into
//! `~/.nanopi/profiles/NAME/` instead. The questions themselves are the
//! I/O-free [`Flow`], shared by both front ends.
//!
//! Design constraints (see `.planning/quick/260819-ayr-.../PLAN.md`):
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

    /// Ask the account id next (account mode), else the model.
    fn after_endpoint(&mut self) -> Reply {
        let p = &PROVIDER_PRESETS[self.preset];
        let lines = if p.is_custom { Vec::new() } else { vec![format!("default endpoint: {}", p.base_url)] };
        if self.account_ids.is_some() {
            self.step = Step::AccountId;
            return Reply::ask(lines, self.account_id_prompt());
        }
        let mut reply = self.ask_model();
        reply.lines = lines;
        reply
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
                self.ask_model()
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
        };
    }
}

/// The account-only mode shares the probe and questions, but never saves a
/// profile or a plaintext draft. The chosen model is only used for the probe.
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
            Ok(Flow::start(WizardDraft::default()))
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
            Next::Probe => {
                let a = flow.answers();
                println!("Probing endpoint…");
                match probe_config(&a.base_url, &a.api_kind, &a.model, &a.api_key).await {
                    Ok(()) => {
                        let id = id.or(flow.account_id()).ok_or("no account id")?.to_string();
                        // Re-check: another process may have taken the id meanwhile.
                        check_new_account(home, &id)?;
                        finish_account(home, &id, &a)?;
                        println!("Probe OK. {}", discover_new_account(home, &id).await);
                        return Ok(());
                    }
                    Err(e) => flow.probe_failed(&e),
                }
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
        assert_eq!(ask(&r), "model [deepseek-chat]: ");
        assert_eq!(f.account_id(), Some("deepseek"));
        f.answer("");
        assert_eq!(f.answer("sk-1").next, Next::Probe);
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
        assert_eq!(ask(&f.answer("")), "model [glm-5.4]: ");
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
        assert_eq!(ask(&r), "model [gpt-4o-mini]: ");
        assert_eq!(f.account_id(), Some("office"));
    }

    #[test]
    fn account_flow_custom_derives_id_from_host_and_edit_keeps_it() {
        let custom = PROVIDER_PRESETS.len().to_string();
        let (mut f, _) = Flow::start_account(vec!["ollama".into()]);
        f.answer(&custom);
        f.answer("http://localhost:11434/v1");
        assert_eq!(ask(&f.answer("")), "account id [ollama-2]: ");
        f.answer("");
        assert_eq!(ask(&f.answer("")), "model: ");
        assert_eq!(f.answer("qwen3").next, Next::Probe, "localhost needs no key");
        f.probe_failed("down");
        assert_eq!(ask(&f.answer("e")), "Choice [1]: ");
        f.answer(&custom);
        assert_eq!(ask(&f.answer("")), "api_kind [openai/anthropic] [openai]: ");
        assert_eq!(ask(&f.answer("")), "account id [ollama-2]: ", "edit offers the previous id");
        assert_eq!(ask(&f.answer("")), "model [qwen3]: ");
        assert_eq!(f.account_id(), Some("ollama-2"));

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
        assert_eq!(ask(&f.answer("1")), "model [gpt-4o-mini]: ", "a given id skips the question");
        let (mut f, _) = start_account_flow(home.path(), None).unwrap();
        assert_eq!(ask(&f.answer("1")), "account id [openai-2]: ");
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

/// Offline model editor shared by profile creation and editing. All three
/// endpoint steps use the same account-qualified discovery snapshot.
use crate::config::WorkPreference;

/// Model rows printed per page when the caller has no terminal size to
/// go by (tests, non-TUI front ends). Bounded so a catalogue with
/// hundreds of models across many accounts never floods the transcript.
pub(crate) const DEFAULT_PAGE_ROWS: usize = 10;
/// Ceiling for [`ProfileSetup::with_layout`]; a taller page is a dump.
pub(crate) const MAX_PAGE_ROWS: usize = 20;

/// The paged text form of the profile setup. The TUI now edits profiles
/// in [`crate::mode::profile_editor`]; this stays as the tested reference
/// for the same answers and as a fallback front end.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct ProfileSetup {
    models: Vec<crate::worker_routing::WorkerModel>,
    latency: std::collections::BTreeMap<String, crate::provider::latency::Stats>,
    hidden: Vec<bool>,
    view: Vec<usize>,
    filter: Option<String>,
    reprint: bool,
    orchestrator: Option<Option<usize>>,
    pool: Option<Option<Vec<String>>>,
    /// `Some(None)` keeps the stored service; `Some(Some(None))` removes
    /// it; `Some(Some(Some(d)))` sets it.
    decision: Option<Option<Option<crate::config::DecisionService>>>,
    preference: Option<WorkPreference>,
    current: ProfileCurrent,
    /// Zero-based page index into `view`. Numbers stay global (`view`
    /// positions) so a number typed on any page selects the same model
    /// it would on page one.
    page: usize,
    /// Model rows per page.
    rows: usize,
    /// Clip width for printed rows; 0 means unclipped.
    width: usize,
}

#[derive(Default)]
pub(crate) struct ProfileCurrent {
    pub model: Option<String>,
    pub pool: Option<Vec<String>>,
    /// The stored decision service, if any.
    pub decision: Option<crate::config::DecisionService>,
    pub preference: Option<WorkPreference>,
    pub disabled: Vec<String>,
}

pub(crate) struct ProfileAnswers {
    pub model: Option<String>,
    pub pool: Option<Vec<String>>,
    /// None keeps the stored decision service; Some(None) removes it.
    pub decision: Option<Option<crate::config::DecisionService>>,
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
/// alias is also listed (hidden unless asked for). Shared by the text
/// setup and the TUI profile editor so both list models identically.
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

/// One token of a numeric selection: `3` or `1-5` (1-based, inclusive).
fn parse_range(tok: &str) -> Option<(usize, usize)> {
    let (a, b) = tok.split_once('-').unwrap_or((tok, tok));
    let (a, b) = (a.trim().parse::<usize>().ok()?, b.trim().parse::<usize>().ok()?);
    (a >= 1 && a <= b).then_some((a, b))
}

#[allow(dead_code)]
impl ProfileSetup {
    pub fn new(models: Vec<crate::worker_routing::WorkerModel>, current: ProfileCurrent) -> Self {
        let (models, hidden) = ordered_catalogue(models);
        let view = (0..models.len()).filter(|&i| !hidden[i]).collect();
        let mut setup = Self {
            models, latency: Default::default(), hidden, view, filter: None, reprint: false,
            orchestrator: None, pool: None, decision: None, preference: None, current,
            page: 0, rows: DEFAULT_PAGE_ROWS, width: 0,
        };
        // Open on the page holding what is already configured, so a
        // 200-model catalogue does not start the user at model #1 with
        // their current choice 12 pages away.
        if let Some(anchor) = setup.anchor_id() { setup.page = setup.page_of(&anchor).unwrap_or(0); }
        setup
    }

    /// The id the list should show first: the current orchestrator, else
    /// the first member of the current worker pool.
    fn anchor_id(&self) -> Option<String> {
        self.current.model.clone().or_else(|| {
            self.current.pool.as_ref().and_then(|p| p.first().cloned())
        })
    }

    /// Zero-based page holding `id`, if the current view contains it.
    fn page_of(&self, id: &str) -> Option<usize> {
        let pos = self.view.iter().position(|&i| self.models[i].id == id)?;
        Some(pos / self.rows.max(1))
    }

    pub(crate) fn with_latency(mut self, stats: std::collections::BTreeMap<String, crate::provider::latency::Stats>) -> Self {
        self.latency = stats;
        self
    }

    /// Bound the printed page to a terminal: `rows` model lines per page
    /// and `width` display columns per line (`0` = unclipped).
    pub(crate) fn with_layout(mut self, rows: usize, width: usize) -> Self {
        self.rows = rows.clamp(1, MAX_PAGE_ROWS);
        self.width = width;
        if let Some(anchor) = self.anchor_id() { self.page = self.page_of(&anchor).unwrap_or(0); }
        self
    }

    /// Pages the current view spans (never zero).
    fn pages(&self) -> usize {
        let rows = self.rows.max(1);
        self.view.len().div_ceil(rows).max(1)
    }

    /// Current page, clamped after the view shrank.
    fn page(&self) -> usize {
        self.page.min(self.pages() - 1)
    }

    /// The `view` positions printed on the current page.
    fn page_slice(&self) -> std::ops::Range<usize> {
        let rows = self.rows.max(1);
        let start = (self.page() * rows).min(self.view.len());
        start..(start + rows).min(self.view.len())
    }

    fn clip(&self, line: String) -> String {
        use crate::mode::agents_strip::{display_width, truncate_to_width};
        if self.width == 0 || display_width(&line) <= self.width { return line; }
        let mut s = truncate_to_width(&line, self.width.saturating_sub(1));
        s.push('…');
        s
    }

    pub fn prompt(&self) -> String {
        use crate::mode::agents_strip::sanitize;
        if self.orchestrator.is_none() {
            self.current.model.as_ref().map_or_else(
                || "Orchestrator: number, qualified id, or text to filter".into(),
                |id| format!("Orchestrator: number/id/filter; Enter keeps {}", sanitize(id)))
        } else if self.pool.is_none() {
            if self.current.pool.as_ref().is_some_and(|p| !p.is_empty()) {
                "Workers: numbers/ranges/ids/filter; Enter keeps pool; none inherits orchestrator".into()
            } else {
                "Workers: numbers/ranges/ids (1-5,8) or filter; Enter inherits orchestrator".into()
            }
        } else if self.decision.is_none() {
            if self.current.decision.is_some() {
                "Decision service (Auto only): URL [KEY_ENV] (UPPER_SNAKE = env var; any other word = MODEL); Enter keeps it; none = random pick".into()
            } else {
                "Decision service (Auto only): URL [KEY_ENV] (UPPER_SNAKE = env var; any other word = MODEL); Enter = none (random pick)".into()
            }
        } else if self.preference.is_none() {
            format!("Work preference: 1 = High Quality, 2 = Fast, 3 = Auto; Enter = {}",
                self.current.preference.unwrap_or(WorkPreference::Auto).as_str())
        } else if self.current.disabled.is_empty() {
            "Disable models: numbers/ranges/account/model/account/*; Enter keeps none".into()
        } else {
            format!("Disable models: numbers/ids/account/*; Enter keeps {}; none clears",
                crate::mode::agents_strip::sanitize(&self.current.disabled.join(", ")))
        }
    }

    /// Number shown for `id` in the current view.
    #[cfg(test)]
    pub fn number_of(&self, id: &str) -> Option<usize> {
        self.view.iter().position(|&i| self.models[i].id == id).map(|n| n + 1)
    }

    /// Whether the list spans more than one page, so callers can offer
    /// the paging keys next to the prompt.
    pub fn paged(&self) -> bool {
        self.pages() > 1
    }

    /// Whether the view changed since the last call (caller reprints [`Self::lines`]).
    pub fn take_reprint(&mut self) -> bool {
        std::mem::take(&mut self.reprint)
    }

    /// The numbered view, one page at a time, grouped under one header
    /// per account.
    ///
    /// Printing the whole catalogue made `/profile create|edit` unusable
    /// once discovery found a few hundred models: every open, filter and
    /// `*` reprint dropped the entire list into the transcript. Only the
    /// current page is printed now; numbers stay global (view
    /// positions), so `3` means the same model whichever page is on
    /// screen.
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        let hidden = self.hidden.iter().filter(|h| **h).count();
        let span = self.page_slice();
        let mut head = match &self.filter {
            Some(f) => format!("  {} of {} models match \"{f}\" (* shows all)", self.view.len(), self.models.len()),
            None if hidden > 0 => format!("  {} models; {hidden} dated snapshots hidden (type the full id to pick one)", self.view.len()),
            None => format!("  {} models", self.view.len()),
        };
        if self.pages() > 1 {
            head.push_str(&format!(" · page {}/{} · showing {}-{}",
                self.page() + 1, self.pages(), span.start + 1, span.end));
        }
        out.push(head);
        if let Some(context) = self.context_line() { out.push(context); }
        if !self.view.is_empty() {
            out.push("  #   model | tier · latency | routing metadata".into());
        }
        let mut account: Option<&str> = None;
        for n in span {
            let m = &self.models[self.view[n]];
            if account != Some(m.account.as_str()) {
                account = Some(&m.account);
                let count = self.view.iter().filter(|&&j| self.models[j].account == m.account).count();
                out.push(format!("  [{}] {count} models", crate::mode::agents_strip::sanitize(&m.account)));
            }
            let metrics = crate::models::picker_metrics(&m.model, m.tags, self.latency.get(&m.id).and_then(|s| s.mean_complete_us()));
            let meta = crate::worker_routing::describe(m);
            out.push(format!("  {:>3}. {}{} | {metrics} | {}",
                n + 1, crate::mode::agents_strip::sanitize(&m.id), self.marks(m),
                meta.trim_end_matches(|c: char| c.is_whitespace() || c == '|')));
        }
        if self.pages() > 1 {
            out.push(format!("  page {}/{}: > next · < previous · :N jump (numbers 1-{} work on any page) · * shows all",
                self.page() + 1, self.pages(), self.view.len()));
        }
        out.into_iter().map(|l| self.clip(l)).collect()
    }

    /// What the step is currently configured to, so a page that starts
    /// mid-catalogue still says what is selected today.
    fn context_line(&self) -> Option<String> {
        use crate::mode::agents_strip::sanitize;
        if self.orchestrator.is_none() {
            Some(self.current.model.as_ref().map_or_else(
                || "  current orchestrator: none".into(),
                |id| format!("  current orchestrator: {}", sanitize(id))))
        } else if self.pool.is_none() {
            Some(match self.current.pool.as_ref().filter(|p| !p.is_empty()) {
                Some(pool) => format!("  current workers: {}", sanitize(&pool.join(", "))),
                None => "  current workers: inherit orchestrator".into(),
            })
        } else if self.decision.is_none() {
            Some(self.current.decision.as_ref().map_or_else(
                || "  current decision service: none (Auto picks at random)".into(),
                |d| format!("  current decision service: {}{}", sanitize(&d.display()),
                    d.key_env.as_deref().map(|k| format!(" (key ${})", sanitize(k))).unwrap_or_default())))
        } else if self.preference.is_some() {
            Some(if self.current.disabled.is_empty() {
                "  current disabled: none".into()
            } else {
                format!("  current disabled: {}", sanitize(&self.current.disabled.join(", ")))
            })
        } else {
            None
        }
    }

    /// Per-row markers: what is configured today (`current`, `worker`)
    /// and what a deny rule already blocks.
    fn marks(&self, m: &crate::worker_routing::WorkerModel) -> String {
        let mut marks: Vec<&str> = Vec::new();
        if self.current.model.as_deref() == Some(m.id.as_str()) { marks.push("current"); }
        if self.current.pool.as_ref().is_some_and(|p| p.iter().any(|id| id == &m.id)) { marks.push("worker"); }
        let disabled = self.current.disabled.iter().any(|rule| {
            rule == &m.id
                || rule.parse::<crate::account::ModelRef>()
                    .is_ok_and(|r| r.matches(&m.account, &m.model, ""))
        });
        if disabled { marks.push("disabled"); }
        if marks.is_empty() { String::new() } else { format!(" · {}", marks.join(", ")) }
    }

    fn exact(&self, s: &str) -> Option<usize> {
        self.models.iter().position(|m| m.id == s)
            .or_else(|| {
                let hits: Vec<usize> = (0..self.models.len()).filter(|&i| self.models[i].model == s).collect();
                (hits.len() == 1).then(|| hits[0])
            })
    }

    fn set_filter(&mut self, text: &str) -> Result<(), String> {
        if text.is_empty() || text == "*" {
            self.filter = None;
            self.view = (0..self.models.len()).filter(|&i| !self.hidden[i]).collect();
            // Back to the page holding the configured choice rather than
            // page one, which may be a dozen pages away from it.
            self.page = self.anchor_id().and_then(|id| self.page_of(&id)).unwrap_or(0);
            self.reprint = true;
            return Ok(());
        }
        let needle = text.to_lowercase();
        let hits = |all: bool| -> Vec<usize> {
            (0..self.models.len())
                .filter(|&i| (all || !self.hidden[i]) && self.models[i].id.to_lowercase().contains(&needle))
                .collect()
        };
        let mut view = hits(false);
        if view.is_empty() { view = hits(true); }
        if view.is_empty() {
            return Err(format!("No model matches \"{text}\"; the list is unchanged"));
        }
        self.filter = Some(text.into());
        self.view = view;
        self.page = 0;
        self.reprint = true;
        Ok(())
    }

    /// Paging commands, accepted wherever a model list is on screen:
    /// `>`/`<` step a page, `:N` jumps to page N (1-based). `None` means
    /// the answer was not a paging command.
    fn page_command(&mut self, answer: &str) -> Option<Result<(), String>> {
        let pages = self.pages();
        if answer == ">" || answer == "<" {
            let target = if answer == ">" {
                (self.page() + 1).min(pages - 1)
            } else {
                self.page().saturating_sub(1)
            };
            if target == self.page() {
                return Some(Err(format!("Already on the {} page ({} of {pages})",
                    if answer == ">" { "last" } else { "first" }, self.page() + 1)));
            }
            self.page = target;
            self.reprint = true;
            return Some(Ok(()));
        }
        let n = answer.strip_prefix(':')?.trim().parse::<usize>().ok()?;
        if n < 1 || n > pages {
            return Some(Err(format!("Page {n} is out of range (1-{pages})")));
        }
        self.page = n - 1;
        self.reprint = true;
        Some(Ok(()))
    }

    /// One model: a number from the view or an exact id. `Ok(None)` means
    /// the input was treated as a filter.
    fn pick_one(&mut self, answer: &str) -> Result<Option<usize>, String> {
        if let Ok(n) = answer.parse::<usize>() {
            return n.checked_sub(1).and_then(|n| self.view.get(n).copied()).map(Some)
                .ok_or_else(|| format!("Enter a model number from 1 to {}", self.view.len()));
        }
        if let Some(i) = self.exact(answer) { return Ok(Some(i)); }
        self.set_filter(answer).map(|_| None)
    }

    /// Pool selection: numbers, ranges and exact ids.
    /// A lone text token filters the view instead (`Ok(None)`).
    fn pick_many(&mut self, answer: &str) -> Result<Option<Vec<String>>, String> {
        let tokens: Vec<&str> = answer.split(|c: char| c == ',' || c.is_whitespace()).filter(|s| !s.is_empty()).collect();
        let mut out = Vec::new();
        for tok in &tokens {
            if let Some((a, b)) = parse_range(tok) {
                if b > self.view.len() {
                    return Err(format!("Enter model numbers from 1 to {}", self.view.len()));
                }
                out.extend(self.view[a - 1..b].iter().copied());
            } else if let Some(i) = self.exact(tok) {
                out.push(i);
            } else if tokens.len() == 1 && !tok.bytes().all(|c| c.is_ascii_digit() || c == b'-') {
                return self.set_filter(tok).map(|_| None);
            } else {
                return Err(format!("\"{tok}\" is not a model number, range (1-5) or id in this list"));
            }
        }
        out.sort_unstable();
        out.dedup();
        Ok(Some(out.into_iter().map(|i| self.models[i].id.clone()).collect()))
    }

    /// Hard deny rules. Exact ids may be absent from current discovery,
    /// so stale rules can be retained or typed deliberately.
    fn pick_disabled(&mut self, answer: &str) -> Result<Option<Vec<String>>, String> {
        let tokens: Vec<&str> = answer.split(|c: char| c == ',' || c.is_whitespace()).filter(|s| !s.is_empty()).collect();
        let mut out = Vec::new();
        for tok in &tokens {
            if let Some((a, b)) = parse_range(tok) {
                if b > self.view.len() { return Err(format!("Enter model numbers from 1 to {}", self.view.len())); }
                out.extend(self.view[a - 1..b].iter().map(|&i| self.models[i].id.clone()));
            } else if let Ok(rule) = tok.parse::<crate::account::ModelRef>() {
                if rule.account().is_none() {
                    if tokens.len() == 1 { return self.set_filter(tok).map(|_| None); }
                    return Err(format!("\"{tok}\" must be account/model or account/*"));
                }
                out.push(rule.to_string());
            } else if tokens.len() == 1 && !tok.bytes().all(|c| c.is_ascii_digit() || c == b'-') {
                return self.set_filter(tok).map(|_| None);
            } else {
                return Err(format!("\"{tok}\" is not a model number, range, account/model or account/*"));
            }
        }
        out.sort();
        out.dedup();
        Ok(Some(out))
    }

    pub fn answer(&mut self, answer: &str) -> Result<Option<ProfileAnswers>, String> {
        let answer = answer.trim();
        if self.decision.is_none() && answer == "*" || self.preference.is_some() && answer == "*" {
            self.set_filter("")?;
            return Ok(None);
        }
        // Paging, accepted on every step that shows the model list —
        // including the deny step — so any page is reachable there too.
        // Nothing here collides with a step's own vocabulary: a model id,
        // a number, `none` and bare Enter are all left alone, and the
        // work-preference step (numbers 1-3) is excluded.
        if !(self.pool.is_some() && self.preference.is_none()) {
            if let Some(page) = self.page_command(answer) { page?; return Ok(None); }
        }
        let stage = (self.orchestrator.is_some(), self.pool.is_some(), self.decision.is_some());
        if self.orchestrator.is_none() {
            self.orchestrator = if answer.is_empty() {
                if self.current.model.is_none() { return Err("Choose an orchestrator model".into()); }
                Some(None)
            } else { self.pick_one(answer)?.map(Some) };
        } else if self.pool.is_none() {
            self.pool = match answer {
                "" if self.current.pool.is_some() => Some(None),
                "" | "none" => Some(Some(Vec::new())),
                _ => self.pick_many(answer)?.map(Some),
            };
        } else if self.decision.is_none() {
            self.decision = Some(match answer {
                "" => None,
                "none" => Some(None),
                _ => Some(Some(parse_decision_service(answer, self.current.decision.as_ref())?)),
            });
        } else if self.preference.is_none() {
            self.preference = Some(match answer.to_lowercase().as_str() {
                "" => self.current.preference.unwrap_or(WorkPreference::Auto),
                "1" | "high quality" | "high_quality" => WorkPreference::HighQuality,
                "2" | "fast" => WorkPreference::Fast,
                "3" | "auto" => WorkPreference::Auto,
                _ => return Err("Choose 1 (High Quality), 2 (Fast), or 3 (Auto)".into()),
            });
            return Ok(None);
        } else {
            let disabled = match answer {
                "" => None,
                "none" => Some(Vec::new()),
                _ => match self.pick_disabled(answer)? {
                    Some(rules) => Some(rules),
                    None => return Ok(None),
                },
            };
            return Ok(Some(ProfileAnswers {
                model: self.orchestrator.flatten().map(|i| self.models[i].id.clone()),
                pool: self.pool.clone().flatten(),
                decision: self.decision.clone().flatten(),
                preference: self.preference.expect("preference was answered"),
                disabled,
            }));
        }
        if self.filter.is_some() && (stage != (self.orchestrator.is_some(), self.pool.is_some(), self.decision.is_some()) || self.preference.is_some()) {
            self.set_filter("")?;
        }
        Ok(None)
    }
}

/// `URL [KEY_ENV]` for `[orchestrator.decision]`, with the old
/// `URL MODEL [KEY_ENV]` form still accepted. The key itself is never typed
/// here, only the environment variable that holds it; an existing
/// `timeout_ms` is kept.
///
/// Telling MODEL from KEY_ENV: the model is omitted from requests unless
/// given, so the common form is `URL` or `URL KEY_ENV`. With one word after
/// the URL, it is KEY_ENV when it looks like an environment variable name
/// (UPPER_SNAKE: `A-Z`, `0-9`, `_`, not starting with a digit) and a MODEL
/// otherwise. With two words they are always `MODEL KEY_ENV`.
#[cfg_attr(not(test), allow(dead_code))]
fn parse_decision_service(answer: &str, current: Option<&crate::config::DecisionService>) -> Result<crate::config::DecisionService, String> {
    let is_env_name = |w: &str| {
        !w.starts_with(|c: char| c.is_ascii_digit()) && w.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    };
    let parts: Vec<&str> = answer.split_whitespace().collect();
    let (base_url, model, key_env) = match parts.as_slice() {
        [url] => (*url, None, None),
        [url, word] if is_env_name(word) => (*url, None, Some(*word)),
        [url, word] => (*url, Some(*word), None),
        [url, model, key] => (*url, Some(*model), Some(*key)),
        _ => return Err("Enter URL [KEY_ENV] (UPPER_SNAKE = env var name; any other word = MODEL), e.g. https://decide.example SYSTEMONE_TOKEN; or none".into()),
    };
    let d = crate::config::DecisionService {
        base_url: base_url.into(), model: model.map(Into::into), key_env: key_env.map(Into::into),
        timeout_ms: current.and_then(|c| c.timeout_ms),
    };
    d.validate().map_err(|e| e.replace("[orchestrator.decision] ", "Decision service "))?;
    Ok(d)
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
        match &a.decision {
            Some(Some(d)) => {
                let mut t = toml_edit::Table::new();
                t.insert("base_url", value(d.base_url.trim()));
                if let Some(m) = d.model() { t.insert("model", value(m)); }
                if let Some(k) = &d.key_env { t.insert("key_env", value(k.trim())); }
                if let Some(ms) = d.timeout_ms { t.insert("timeout_ms", value(ms as i64)); }
                orch.insert("decision", toml_edit::Item::Table(t));
            }
            Some(None) => { orch.remove("decision"); }
            None => {}
        }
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

    fn sample() -> ProfileSetup {
        use crate::models::Tier;
        ProfileSetup::new(vec![
            wm("office/zz-unknown", None),
            wm("office/claude-opus-5-5-20261130", Some(Tier::Frontier)),
            wm("office/claude-opus-5-5", None),
            wm("office/gpt-4.1-2025-04-14", Some(Tier::Mid)),
            wm("office/gpt-4.1", Some(Tier::Mid)),
            wm("office/claude-sonnet-4-5", Some(Tier::Mid)),
            wm("office/claude-haiku-4-5-20251001", Some(Tier::Small)),
            wm("home/qwen3-max", Some(Tier::Mid)),
        ], ProfileCurrent::default())
    }

    #[test]
    fn profile_setup_labels_the_orchestrator_prompt() {
        let mut flow = sample();
        assert!(flow.prompt().starts_with("Orchestrator: "));
        flow.current.model = Some("office/claude-opus-5-5".parse().unwrap());
        let prompt = flow.prompt();
        assert!(prompt.starts_with("Orchestrator: "));
        assert!(prompt.ends_with("Enter keeps office/claude-opus-5-5"));
    }

    #[test]
    fn dated_snapshots_collapse_and_sort_groups_by_account() {
        let flow = sample();
        // Dated with alias hidden; dated without alias kept.
        assert!(flow.number_of("office/claude-opus-5-5-20261130").is_none());
        assert!(flow.number_of("office/gpt-4.1-2025-04-14").is_none());
        assert!(flow.number_of("office/claude-haiku-4-5-20251001").is_some());
        assert_eq!(flow.number_of("office/claude-opus-5-5"), Some(1));
        assert!(flow.number_of("office/zz-unknown").unwrap() > flow.number_of("office/claude-haiku-4-5-20251001").unwrap());
        assert!(flow.number_of("home/qwen3-max").unwrap() > flow.number_of("office/zz-unknown").unwrap());
        let lines = flow.lines().join("\n");
        assert!(lines.contains("[office]") && lines.contains("[home]") && lines.contains("2 dated snapshots hidden"));
    }

    /// `n` models on one account, ids `acct/mNN` in catalogue order, so
    /// view position N+1 is `acct/mNN` and paging arithmetic is obvious.
    fn many(n: usize) -> ProfileSetup {
        ProfileSetup::new(
            (0..n).map(|i| wm(&format!("acct/m{i:02}"), None)).collect(),
            ProfileCurrent::default(),
        )
    }

    fn model_rows(lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .filter_map(|l| {
                let (number, rest) = l.trim_start().split_once(". ")?;
                number.parse::<usize>().ok()?;
                rest.split(' ').next().map(ToString::to_string)
            })
            .collect()
    }

    /// The dump this replaced: opening `/profile` printed all 240-odd
    /// discovered models. One page now, and the page is bounded even on
    /// a tall terminal.
    #[test]
    fn large_catalogue_prints_one_bounded_page() {
        let flow = many(60).with_layout(5, 0);
        let lines = flow.lines();
        // header + context + table header + account header + 5 rows + footer
        assert!(lines.len() <= 10, "{lines:#?}");
        let rows = model_rows(&lines);
        assert_eq!(rows, ["acct/m00", "acct/m01", "acct/m02", "acct/m03", "acct/m04"]);
        let text = lines.join("\n");
        assert!(text.contains("page 1/12"), "{text}");
        assert!(text.contains("showing 1-5"), "{text}");
        assert!(text.contains("> next"), "paging keys are explained: {text}");
        // A tall terminal is still capped: 240 models never print 60 rows.
        let tall = many(240).with_layout(usize::MAX, 0);
        assert!(tall.lines().len() <= MAX_PAGE_ROWS + 5, "{:#?}", tall.lines());
    }

    #[test]
    fn pages_step_and_jump_with_clear_bounds() {
        let mut flow = many(60).with_layout(5, 0);
        assert!(flow.answer(">").unwrap().is_none());
        assert!(flow.take_reprint());
        let text = flow.lines().join("\n");
        assert!(text.contains("page 2/12") && text.contains("showing 6-10"), "{text}");
        assert_eq!(model_rows(&flow.lines())[0], "acct/m05");
        flow.answer(":12").unwrap();
        assert!(flow.lines().join("\n").contains("page 12/12"));
        assert!(flow.answer(">").is_err(), "no page past the last");
        flow.answer("<").unwrap();
        assert!(flow.lines().join("\n").contains("page 11/12"));
        flow.answer(":1").unwrap();
        assert!(flow.answer("<").is_err(), "no page before the first");
        for bad in [":0", ":13", ":-1"] {
            assert!(flow.answer(bad).is_err(), "{bad}");
        }
    }

    /// Numbers address the whole view, not the page: a number typed while
    /// page 2 is on screen still means the same model it meant on page 1.
    #[test]
    fn numbers_and_ranges_span_the_whole_view() {
        let mut flow = many(60).with_layout(5, 0);
        flow.answer(":2").unwrap();
        assert!(flow.lines().join("\n").contains("  6. acct/m05"));
        assert!(flow.answer("6").unwrap().is_none(), "orchestrator = view #6");
        assert!(flow.answer("6-7 acct/m09").unwrap().is_none());
        assert!(flow.answer("").unwrap().is_none(), "no decision service");
        flow.answer("").unwrap();
        let a = flow.answer("").unwrap().unwrap();
        assert_eq!(a.model.as_deref(), Some("acct/m05"));
        assert_eq!(a.pool.as_deref().unwrap(), ["acct/m05", "acct/m06", "acct/m09"]);
        assert_eq!(a.decision, None);
    }

    /// The deny step shows the same bounded list, so it gets the same
    /// navigation — `:` and `<`/`>` cannot be mistaken for a rule.
    #[test]
    fn deny_step_pages_and_still_accepts_rules() {
        let mut flow = many(30).with_layout(4, 0);
        flow.answer("1").unwrap();
        flow.answer("1").unwrap();
        flow.answer("").unwrap();
        flow.answer("2").unwrap(); // preference = Fast
        // Now on the deny step (the last one).
        assert!(flow.answer(":2").unwrap().is_none());
        assert!(flow.lines().join("\n").contains("page 2/8"), "deny step is paged");
        let a = flow.answer("5-6 acct/m20").unwrap().unwrap();
        assert_eq!(a.disabled.as_deref().unwrap(), ["acct/m04", "acct/m05", "acct/m20"]);
        // A bare (account-less) model is still refused; `account/*` is a
        // legitimate rule and still accepted.
        assert!(flow.answer("bare-model other").is_err());
        let a = flow.answer("acct/*").unwrap().unwrap();
        assert_eq!(a.disabled.as_deref().unwrap(), ["acct/*"]);
    }

    /// Every model stays reachable: pages tile the view exactly, with a
    /// short last page and no row printed twice.
    #[test]
    fn every_model_is_reachable_by_paging() {
        let mut flow = many(53).with_layout(4, 0);
        let pages = 53usize.div_ceil(4);
        let mut seen: Vec<String> = Vec::new();
        for page in 1..=pages {
            flow.answer(&format!(":{page}")).unwrap();
            let rows = model_rows(&flow.lines());
            assert!(!rows.is_empty(), "page {page} is empty");
            assert!(rows.len() <= 4, "page {page} exceeded its budget: {rows:?}");
            seen.extend(rows);
        }
        assert_eq!(seen.len(), 53, "{seen:?}");
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), 53);
        assert_eq!(seen[0], "acct/m00");
        assert_eq!(seen[52], "acct/m52");
    }

    #[test]
    fn filter_prints_one_page_and_star_returns_to_one_page() {
        let mut flow = many(60).with_layout(5, 0);
        assert!(flow.answer("m5").unwrap().is_none(), "text narrows the list");
        let text = flow.lines().join("\n");
        assert!(text.contains("10 of 60 models match"), "{text}");
        assert!(text.contains("page 1/2"), "{text}");
        assert_eq!(flow.number_of("acct/m50"), Some(1));
        assert_eq!(model_rows(&flow.lines()).len(), 5);
        assert!(flow.answer("*").unwrap().is_none());
        let lines = flow.lines();
        assert!(lines.iter().any(|l| l.contains("60 models")), "{lines:#?}");
        assert_eq!(model_rows(&lines).len(), 5, "`*` prints a page, not 60 rows");
    }

    /// Opening on page one of a 240-model catalogue buries the current
    /// choice 12 pages away; start where it is instead.
    #[test]
    fn opens_on_the_page_holding_the_current_choice() {
        let current = ProfileCurrent {
            model: Some("acct/m47".into()),
            pool: Some(vec!["acct/m05".into()]),
            ..Default::default()
        };
        let models = (0..60).map(|i| wm(&format!("acct/m{i:02}"), None)).collect();
        let flow = ProfileSetup::new(models, current).with_layout(5, 0);
        let text = flow.lines().join("\n");
        assert!(text.contains("page 10/12"), "{text}");
        assert!(text.contains("current orchestrator: acct/m47"), "{text}");
        assert!(text.contains("  48. acct/m47 · current | "), "{text}");
        assert!(text.contains("current"), "the row is marked: {text}");
        // `*` after a search comes back to that page, not to page one.
        let mut flow = flow;
        flow.answer("m1").unwrap();
        flow.answer("*").unwrap();
        assert!(flow.lines().join("\n").contains("page 10/12"));
    }

    #[test]
    fn short_and_narrow_terminals_still_get_a_usable_page() {
        for (width, height) in [(40u16, 12u16), (20, 8), (200, 60)] {
            let (rows, clip) = crate::mode::tui::profile_setup_layout_for(width, height);
            assert!((4..=12).contains(&rows), "{width}x{height} -> {rows} rows");
            assert!(clip >= 20);
        }
        let flow = many(20).with_layout(4, 40);
        for line in flow.lines() {
            assert!(
                crate::mode::agents_strip::display_width(&line) <= 40,
                "row overflows 40 cols: {line}"
            );
        }
        // A clipped page still carries the account-qualified id and number.
        assert!(flow.lines().iter().any(|l| l.starts_with("    1. acct/m00")));
    }

    #[test]
    fn rows_mark_current_worker_and_disabled_choices_across_accounts() {
        use crate::models::Tier;
        let current = ProfileCurrent {
            model: Some("office/claude-sonnet-4-5".into()),
            pool: Some(vec!["home/qwen3-max".into()]),
            disabled: vec!["home/*".into()],
            ..Default::default()
        };
        let flow = ProfileSetup::new(
            vec![
                wm("office/claude-sonnet-4-5", Some(Tier::Mid)),
                wm("home/qwen3-max", Some(Tier::Mid)),
            ],
            current,
        );
        let text = flow.lines().join("\n");
        assert!(text.contains("[office] 1 models") && text.contains("[home] 1 models"), "{text}");
        assert!(text.contains(" 1. office/claude-sonnet-4-5"), "{text}");
        assert!(text.contains("· current"), "{text}");
        assert!(text.contains("· worker, disabled"), "home/* marks its rows: {text}");
        // Walk to the deny step: the context line names today's rules and
        // the marked rows still show which ones apply.
        let mut flow = flow;
        flow.answer("1").unwrap();
        flow.answer("").unwrap();
        flow.answer("").unwrap();
        flow.answer("").unwrap();
        let text = flow.lines().join("\n");
        assert!(text.contains("current disabled: home/*"), "{text}");
        assert!(text.contains("home/qwen3-max · worker, disabled | "), "{text}");
    }

    #[test]
    fn filter_ids_and_ranges() {
        let mut flow = sample();
        // Text narrows and renumbers; numbers refer to the narrowed view.
        assert!(flow.answer("sonnet").unwrap().is_none());
        assert!(flow.take_reprint());
        assert_eq!(flow.number_of("office/claude-sonnet-4-5"), Some(1));
        assert!(flow.answer("zzz-nothing").is_err());
        assert!(flow.answer("1").unwrap().is_none());
        // Pool: ranges, numbers and ids (hidden dated id by full id); filter resets per step.
        assert!(flow.answer("1-3,5 office/gpt-4.1-2025-04-14").unwrap().is_none());
        // Decision service: URL [KEY_ENV] or URL MODEL [KEY_ENV]; a pasted key is refused.
        assert!(flow.answer("https://decide.example jev-1.13.0 sk-live-secret").is_err());
        assert!(flow.answer("decide.example jev").is_err());
        assert!(flow.answer("https://decide.example jev sk-live-secret").is_err());
        assert!(flow.answer("https://decide.example a b c").is_err());
        assert!(flow.answer("https://decide.example jev-1.13.0 DECIDE_KEY").unwrap().is_none());
        assert!(flow.answer("2").unwrap().is_none());
        // Deny rules can be typed even when absent from today's discovery.
        let a = flow.answer("1 home/* gone/org/model").unwrap().unwrap();
        assert_eq!(a.disabled.as_deref().unwrap(), ["gone/org/model", "home/*", "office/claude-opus-5-5"]);
        assert_eq!(a.model.as_deref(), Some("office/claude-sonnet-4-5"));
        assert_eq!(a.preference, WorkPreference::Fast);
        let d = a.decision.clone().flatten().unwrap();
        assert_eq!((d.url().as_str(), d.model(), d.key_env.as_deref()), ("https://decide.example/v1/systemone", Some("jev-1.13.0"), Some("DECIDE_KEY")));
        assert_eq!(a.pool.as_deref().unwrap().len(), 5);
        assert!(a.pool.as_ref().unwrap().contains(a.model.as_ref().unwrap()));
    }

    #[test]
    fn rejects_invalid_numbers_and_never_adds_wildcards() {
        let mut flow = sample();
        flow.answer("1").unwrap();
        for invalid in ["1-99", "3-1", "1, nope", "office/*"] {
            assert!(flow.answer(invalid).is_err(), "{invalid}");
        }
        flow.answer("").unwrap();
        flow.answer("").unwrap();
        flow.answer("").unwrap();
        assert!(flow.answer("bare-model other").is_err());
        let a = flow.answer("").unwrap().unwrap();
        assert_eq!(a.disabled, None);
        assert_eq!(a.pool, Some(vec![]));
        assert_eq!(a.decision, None);
        assert_eq!(a.preference, WorkPreference::Auto);
    }

    #[test]
    fn saves_only_target_profile_and_writes_the_decision_service() {
        let home = tempfile::tempdir().unwrap();
        let original = "# keep me\n[orchestrator]\nmodel='office/old'\n[orchestrator.decision]\nbase_url='http://old'\nmodel='m0'\ntimeout_ms=400\n[workers]\npool=['office/*']\nauto_worktree=true\n";
        let active = home.path().join("config.toml");
        std::fs::write(&active, original).unwrap();
        let work = crate::profile::create_in(home.path(), "work", Some(&active)).unwrap();
        let a = ProfileAnswers { model: Some("office/new".into()), pool: Some(vec![]), decision: None, preference: WorkPreference::HighQuality, disabled: Some(vec!["home/*".into(), "office/org/model".into()]) };
        save_profile_setup(home.path(), &work, &a).unwrap();
        let updated = std::fs::read_to_string(&work).unwrap();
        let cfg: crate::config::Config = toml::from_str(&updated).unwrap();
        assert_eq!(cfg.named_model().unwrap().to_string(), "office/new");
        assert_eq!(cfg.work_preference(), Some(WorkPreference::HighQuality));
        assert_eq!(cfg.decision_service().unwrap().model(), Some("m0"), "Enter keeps the stored service");
        assert_eq!(cfg.workers.unwrap().auto_worktree, Some(true));
        assert!(updated.contains("# keep me"));
        assert!(updated.find("disabled_models").unwrap() < updated.find("[orchestrator]").unwrap());
        let main: crate::config::Config = toml::from_str(&std::fs::read_to_string(&active).unwrap()).unwrap();
        assert!(main.disabled_models.is_empty(), "rules are per profile");
        assert_eq!(std::fs::read_to_string(&active).unwrap(), original);
        assert_eq!(std::fs::read_to_string(work.with_extension("toml.bak")).unwrap(), original);
        let current = cfg.orchestrator.as_ref().and_then(|o| o.decision.as_ref());
        let d = parse_decision_service("https://decide.example jev-1.13.0 DECIDE_KEY", current).unwrap();
        save_profile_setup(home.path(), &work, &ProfileAnswers { decision: Some(Some(d)), disabled: None, preference: WorkPreference::Auto, ..a }).unwrap();
        let cfg: crate::config::Config = toml::from_str(&std::fs::read_to_string(&work).unwrap()).unwrap();
        let d = cfg.decision_service().unwrap();
        assert_eq!((d.base_url.as_str(), d.key_env.as_deref(), d.timeout_ms), ("https://decide.example", Some("DECIDE_KEY"), Some(400)));
        assert_eq!(d.model(), Some("jev-1.13.0"));
        // Without a model the key is not written at all.
        let bare = parse_decision_service("https://decide.example DECIDE_KEY", None).unwrap();
        save_profile_setup(home.path(), &work, &ProfileAnswers { model: None, pool: None, decision: Some(Some(bare)), preference: WorkPreference::Auto, disabled: None }).unwrap();
        let text = std::fs::read_to_string(&work).unwrap();
        let section = &text[text.find("[orchestrator.decision]").unwrap()..];
        assert!(!section.contains("model"), "{text}");
        let cfg: crate::config::Config = toml::from_str(&text).unwrap();
        assert_eq!((cfg.decision_service().unwrap().model(), cfg.decision_service().unwrap().key_env.as_deref()), (None, Some("DECIDE_KEY")));
        save_profile_setup(home.path(), &work, &ProfileAnswers { model: None, pool: None, decision: Some(None),
            preference: WorkPreference::Auto, disabled: Some(vec![]) }).unwrap();
        let text = std::fs::read_to_string(&work).unwrap();
        assert!(!text.contains("disabled_models") && !text.contains("decision"), "{text}");
    }

    #[test]
    fn decision_input_tells_model_from_key_env() {
        let p = |a: &str| parse_decision_service(a, None).unwrap();
        let key = |d: &crate::config::DecisionService| (d.model().map(str::to_owned), d.key_env.clone());
        assert_eq!(key(&p("https://d.example")), (None, None));
        assert_eq!(key(&p("https://d.example SYSTEMONE_TOKEN")), (None, Some("SYSTEMONE_TOKEN".into())));
        assert_eq!(key(&p("https://d.example _K2")), (None, Some("_K2".into())));
        // Old forms: URL MODEL and URL MODEL KEY_ENV.
        assert_eq!(key(&p("https://d.example jev-1.13.0")), (Some("jev-1.13.0".into()), None));
        assert_eq!(key(&p("https://d.example jev-1.13.0 DECIDE_KEY")), (Some("jev-1.13.0".into()), Some("DECIDE_KEY".into())));
        // Two words are always MODEL KEY_ENV, even when the model is uppercase.
        assert_eq!(key(&p("https://d.example READER_1 DECIDE_KEY")), (Some("READER_1".into()), Some("DECIDE_KEY".into())));
        assert!(parse_decision_service("", None).is_err());
        let kept = crate::config::DecisionService { base_url: "http://o".into(), model: None, key_env: None, timeout_ms: Some(400) };
        assert_eq!(parse_decision_service("https://d.example", Some(&kept)).unwrap().timeout_ms, Some(400));
    }
}
