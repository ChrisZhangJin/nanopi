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

/// The six canonical presets, in display order.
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
        label: "Anthropic direct",
        base_url: "https://api.anthropic.com",
        api_kind: "anthropic",
        default_model: "claude-sonnet-4-5",
        is_custom: false,
    },
    ProviderPreset {
        label: "Gemini via gateway",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        api_kind: "openai",
        default_model: "gemini-2.5-flash",
        is_custom: false,
    },
    ProviderPreset {
        label: "Ollama (local)",
        base_url: "http://localhost:11434/v1",
        api_kind: "openai",
        default_model: "llama3.2",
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
        };
        let r = f.provider_menu();
        (f, r)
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
                            Reply::ask(vec![], prompt_default("base_url", self.draft.base_url.as_deref()))
                        } else {
                            self.step = Step::Model;
                            Reply::ask(vec![], format!("model [{}]: ", p.default_model))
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
                self.step = Step::Model;
                Reply::ask(vec![], prompt_default("model", self.draft.model.as_deref()))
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
                        vec!["api key is required (or pick Ollama/localhost to skip).".to_string()],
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
        Reply::ask(
            vec![format!("probe failed: {err}")],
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
        vendor: (a.base_url == PROVIDER_PRESETS[4].base_url).then(|| "ollama".into()),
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

pub async fn run_account_wizard(home: &Path, id: &str) -> Result<(), String> {
    check_new_account(home, id)?;
    let (mut flow, mut reply) = Flow::start(WizardDraft::default());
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
                        finish_account(home, id, &a)?;
                        println!("Probe OK. {}", discover_new_account(home, id).await);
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
    fn flow_preset_path_asks_model_then_key_then_probes() {
        let (mut f, r) = Flow::start(WizardDraft::default());
        assert!(r.lines.iter().any(|l| l.contains("1) OpenAI")));
        assert_eq!(ask(&r), "Choice [1]: ");
        assert!(f.answer("9").lines[0].contains("invalid"));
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
        let r = f.answer("6");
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
    fn presets_has_six_entries_with_custom_last() {
        assert_eq!(PROVIDER_PRESETS.len(), 6);
        assert!(PROVIDER_PRESETS.last().unwrap().is_custom);
        // Non-Custom entries have non-empty fields and valid api_kind.
        for p in &PROVIDER_PRESETS[..5] {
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
        assert_eq!(labels[2], "Anthropic direct");
        assert_eq!(labels[3], "Gemini via gateway");
        assert!(labels[4].starts_with("Ollama"));
        assert_eq!(labels[5], "Custom");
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

/// Two- or three-step, offline setup for the active profile: the
/// orchestrator model, the worker pool it may pick from, and (only when the
/// pool offers a real choice) the routing mode. There is no worker default:
/// workers run on the orchestrator's own model unless it picks a pool model.
/// Account numbers stay stable even if discovery refreshes in the background.
///
/// Gateways list hundreds of ids, so the flow keeps a *view*: dated
/// snapshots whose undated alias exists in the same account are hidden
/// (still selectable by typing the full id), and typing text that is not
/// a number or an exact id narrows the view to matching ids. Numbers
/// always refer to the view last printed by [`Self::lines`].
pub struct OrchestratorSetup {
    /// Every candidate, grouped by account with annotated/frontier first.
    pub models: Vec<crate::worker_routing::WorkerModel>,
    /// Indices into `models` hidden by default (dated duplicates).
    hidden: Vec<bool>,
    /// Indices into `models` currently numbered 1..=view.len().
    view: Vec<usize>,
    filter: Option<String>,
    reprint: bool,
    orchestrator: Option<Option<usize>>,
    pool: Option<Option<Vec<String>>>,
    judge_step: bool,
    current: Option<OrchestratorCurrent>,
}

pub(crate) struct OrchestratorCurrent {
    pub model: String,
    pub routing: crate::config::RoutingMode,
    pub judge_model: Option<String>,
    pub first_setup: bool,
}

pub struct OrchestratorAnswers {
    pub model: Option<String>,
    /// None keeps the stored pool untouched; Some(empty) clears it.
    pub pool: Option<Vec<String>>,
    pub routing: &'static str,
    pub judge_model: Option<String>,
    pub reconfigure: bool,
}

pub fn needs_orchestrator_setup(cfg: &crate::config::Config) -> bool {
    cfg.workers.is_none() && cfg.orchestrator.as_ref().is_none_or(|o| o.legacy_compat)
}

fn tier_rank(m: &crate::worker_routing::WorkerModel) -> u8 {
    use crate::models::{Tags, Tier};
    match m.tags.tier {
        Some(Tier::Frontier) => 0,
        Some(Tier::Mid) => 1,
        Some(Tier::Small) => 2,
        None if m.tags != Tags::EMPTY => 3,
        None => 4,
    }
}

/// One token of a numeric selection: `3` or `1-5` (1-based, inclusive).
fn parse_range(tok: &str) -> Option<(usize, usize)> {
    let (a, b) = tok.split_once('-').unwrap_or((tok, tok));
    let (a, b) = (a.trim().parse::<usize>().ok()?, b.trim().parse::<usize>().ok()?);
    (a >= 1 && a <= b).then_some((a, b))
}

impl OrchestratorSetup {
    pub fn new(mut models: Vec<crate::worker_routing::WorkerModel>) -> Self {
        // Group by account (stable, as configured), best tier first, then id.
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
        let view = (0..models.len()).filter(|&i| !hidden[i]).collect();
        Self { models, hidden, view, filter: None, reprint: false, orchestrator: None, pool: None, judge_step: false, current: None }
    }

    pub(crate) fn with_current(mut self, current: OrchestratorCurrent) -> Self {
        self.current = Some(current);
        self
    }

    pub fn prompt(&self) -> String {
        use crate::mode::agents_strip::sanitize;
        if self.judge_step {
            return match self.current.as_ref().and_then(|c| c.judge_model.as_ref()) {
                Some(id) => format!("Judge model: number/id/filter; Enter keeps {}", sanitize(id)),
                None => "Judge model: number, id, or text to filter".into(),
            };
        }
        let Some(current) = &self.current else {
            return if self.orchestrator.is_none() { "Orchestrator model: number, id, or text to filter" }
            else if self.pool.is_none() { "Worker pool: numbers/ranges/ids (1-5,8), text to filter, Enter = orchestrator model only" }
            else { "Routing: 1 = orchestrator chooses (default), 2 = fixed, 3 = judge" }.into();
        };
        if self.orchestrator.is_none() {
            format!("Orchestrator model: number/id/filter; Enter keeps {}", sanitize(&current.model))
        } else if self.pool.is_none() {
            if current.first_setup { "Worker pool: numbers/ranges/ids/filter; Enter = no alternatives".into() }
            else { "Worker pool: numbers/ranges/ids/filter; Enter keeps current pool; none clears it".into() }
        } else {
            format!("Routing: 1 = orchestrator, 2 = fixed, 3 = judge; Enter keeps {}", current.routing.as_str())
        }
    }

    pub(crate) fn judge_step(&self) -> bool { self.judge_step }

    /// Number shown for `id` in the current view.
    pub fn number_of(&self, id: &str) -> Option<usize> {
        self.view.iter().position(|&i| self.models[i].id == id).map(|n| n + 1)
    }

    /// Whether the view changed since the last call (caller reprints [`Self::lines`]).
    pub fn take_reprint(&mut self) -> bool {
        std::mem::take(&mut self.reprint)
    }

    /// The numbered view, grouped under one header per account.
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        let hidden = self.hidden.iter().filter(|h| **h).count();
        match &self.filter {
            Some(f) => out.push(format!("  {} of {} models match \"{f}\" (* shows all)", self.view.len(), self.models.len())),
            None if hidden > 0 => out.push(format!("  {} models; {hidden} dated snapshots hidden (type the full id to pick one)", self.view.len())),
            None => {}
        }
        out.push("  #   model | tier | relative cost | speed | context | tags".into());
        let mut account: Option<&str> = None;
        for (n, &i) in self.view.iter().enumerate() {
            let m = &self.models[i];
            if account != Some(m.account.as_str()) {
                account = Some(&m.account);
                let count = self.view.iter().filter(|&&j| self.models[j].account == m.account).count();
                out.push(format!("  [{}] {count} models", crate::mode::agents_strip::sanitize(&m.account)));
            }
            out.push(format!("  {:>3}. {} | {}", n + 1, crate::mode::agents_strip::sanitize(&m.id), crate::worker_routing::describe(m)));
        }
        out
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
        self.reprint = true;
        Ok(())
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

    /// Pool selection: numbers, ranges, exact ids and account wildcards.
    /// A lone text token filters the view instead (`Ok(None)`).
    fn pick_many(&mut self, answer: &str, implicit: Option<usize>) -> Result<Option<Vec<String>>, String> {
        let tokens: Vec<&str> = answer.split(|c: char| c == ',' || c.is_whitespace()).filter(|s| !s.is_empty()).collect();
        let mut out = Vec::new();
        let mut wildcards = Vec::new();
        for tok in &tokens {
            if let Some((a, b)) = parse_range(tok) {
                if b > self.view.len() {
                    return Err(format!("Enter model numbers from 1 to {}", self.view.len()));
                }
                out.extend(self.view[a - 1..b].iter().copied());
            } else if let Some(i) = self.exact(tok) {
                out.push(i);
            } else if tok.strip_suffix("/*").is_some_and(|account| self.models.iter().any(|m| m.account == account)) {
                if !wildcards.contains(tok) { wildcards.push(*tok); }
            } else if tokens.len() == 1 && !tok.bytes().all(|c| c.is_ascii_digit() || c == b'-') {
                return self.set_filter(tok).map(|_| None);
            } else {
                return Err(format!("\"{tok}\" is not a model number, range (1-5) or id in this list"));
            }
        }
        out.retain(|&i| Some(i) != implicit);
        out.sort_unstable();
        out.dedup();
        Ok(Some(out.into_iter().map(|i| self.models[i].id.clone()).chain(wildcards.into_iter().map(str::to_owned)).collect()))
    }

    pub fn answer(&mut self, answer: &str) -> Result<Option<OrchestratorAnswers>, String> {
        let answer = answer.trim();
        if self.judge_step {
            if answer.is_empty() && self.current.as_ref().is_some_and(|c| c.judge_model.is_some()) {
                return Ok(Some(self.finish("judge", None)));
            }
            return Ok(self.pick_endpoint(answer)?.map(|i| self.finish("judge", Some(self.models[i].id.clone()))));
        }
        let Some(orchestrator) = self.orchestrator else {
            if answer.is_empty() && self.current.is_some() {
                self.orchestrator = Some(None);
            } else if let Some(i) = self.pick_endpoint(answer)? {
                self.orchestrator = Some(Some(i));
            }
            if self.orchestrator.is_some() && self.filter.is_some() { self.set_filter("")?; }
            return Ok(None);
        };
        if self.pool.is_none() {
            if answer == "*" {
                self.set_filter("")?;
                return Ok(None);
            }
            if answer.is_empty() && self.current.is_some() {
                self.pool = Some(self.current.as_ref().filter(|c| c.first_setup).map(|_| Vec::new()));
            } else {
                // Fresh setup need not pin the inherited model into the pool.
                let implicit = if self.current.is_none() { orchestrator } else { None };
                let Some(refs) = self.pick_many(if answer == "none" { "" } else { answer }, implicit)? else { return Ok(None) };
                let empty = refs.is_empty();
                self.pool = Some(Some(refs));
                if empty && self.current.is_none() {
                    return Ok(Some(self.finish("orchestrator", None)));
                }
            }
            return Ok(None);
        }
        let routing = match answer {
            "" => self.current.as_ref().map_or("orchestrator", |c| c.routing.as_str()),
            "1" | "orchestrator" => "orchestrator",
            "2" | "fixed" => "fixed",
            "3" | "judge" => "judge",
            _ => return Err("Choose 1 (orchestrator), 2 (fixed), or 3 (judge)".into()),
        };
        if routing == "judge" {
            self.judge_step = true;
            self.set_filter("")?;
            return Ok(None);
        }
        Ok(Some(self.finish(routing, None)))
    }

    fn pick_endpoint(&mut self, answer: &str) -> Result<Option<usize>, String> {
        if answer.is_empty() || answer == "*" {
            if self.filter.is_some() || answer == "*" { self.set_filter("")?; return Ok(None); }
            return Err("Enter a model number, id, or text to filter".into());
        }
        self.pick_one(answer)
    }

    fn finish(&self, routing: &'static str, judge_model: Option<String>) -> OrchestratorAnswers {
        OrchestratorAnswers {
            model: self.orchestrator.flatten().map(|i| self.models[i].id.clone()),
            pool: self.pool.clone().flatten(),
            routing,
            judge_model,
            reconfigure: self.current.is_some(),
        }
    }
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

pub fn save_orchestrator_setup(home: &Path, path: &Path, a: &OrchestratorAnswers) -> Result<(), String> {
    use toml_edit::{value, Array};
    edit_routing_profile(home, path, |cfg, doc| {
        if !a.reconfigure && !needs_orchestrator_setup(cfg) { return Err("The profile already configures routing; use /orchestrator setup".into()); }
        let write_mode = cfg.routing_mode().as_str() != a.routing || cfg.workers.is_none();
        if a.model.is_some() || a.judge_model.is_some() || write_mode {
            let orch = routing_table(doc, "orchestrator")?;
            if let Some(model) = &a.model {
                set_routing_key(orch, "model", value(model));
                // Selecting a named endpoint opts out of legacy endpoint settings.
                orch.remove("legacy_compat");
            }
            if write_mode { set_routing_key(orch, "routing", value(a.routing)); }
            if let Some(judge) = &a.judge_model { set_routing_key(orch, "judge_model", value(judge)); }
        }
        // A dormant judge_model and any hand-written worker default stay intact.
        let workers = routing_table(doc, "workers")?;
        if let Some(pool) = &a.pool {
            set_routing_key(workers, "pool", value(pool.iter().map(String::as_str).collect::<Array>()));
        }
        Ok(())
    })
}

/// Edit an exact TOML array entry, not the expansions of any wildcard.
/// Return whether the add started a new explicit allowlist.
pub(crate) fn edit_worker_pool(home: &Path, path: &Path, entry: &crate::account::ModelRef, add: bool, validate_add: impl FnOnce() -> Result<(), String>) -> Result<bool, String> {
    edit_routing_profile(home, path, |cfg, doc| {
        let old_pool = cfg.workers.as_ref().and_then(|w| w.pool.as_ref());
        if add {
            if old_pool.is_some_and(|pool| pool.contains(entry)) { return Err(format!("`{entry}` is already an exact pool entry")); }
            validate_add()?;
        } else if !old_pool.is_some_and(|pool| pool.contains(entry)) {
            return Err(format!("`{entry}` is not an exact profile pool entry; use /orchestrator show"));
        }
        if cfg.workers.is_none() {
            // The absence of [workers] means fixed routing, irrespective of the
            // stored mode. Do not activate a dormant non-fixed mode as a side effect.
            match cfg.orchestrator.as_ref().and_then(|o| o.routing) {
                None => set_routing_key(routing_table(doc, "orchestrator")?, "routing", toml_edit::value("fixed")),
                Some(crate::config::RoutingMode::Fixed) => {}
                _ => return Err("Adding [workers] would activate a different routing mode; run /orchestrator setup first".into()),
            }
        }
        let workers = routing_table(doc, "workers")?;
        if workers.get("pool").is_none() { workers.insert("pool", toml_edit::value(toml_edit::Array::new())); }
        let pool = workers.get_mut("pool").and_then(toml_edit::Item::as_array_mut).ok_or("[workers] pool must be an array")?;
        let entry = entry.to_string();
        if add {
            pool.push(entry);
        } else {
            for i in (0..pool.len()).rev() {
                if pool.get(i).and_then(toml_edit::Value::as_str) == Some(entry.as_str()) { pool.remove(i); }
            }
        }
        Ok(old_pool.is_none())
    })
}

#[cfg(test)]
mod orchestrator_setup_tests {
    use super::*;

    #[test]
    fn reconfigure_can_keep_values_cancel_and_enable_judge_outside_pool() {
        use crate::config::{Config, RoutingMode};
        let (home, _, _, _) = crate::worker_routing::tests::fixture();
        let path = home.path().join("config.toml");
        let original = r#"# profile comment
[orchestrator]
model = 'office/claude-opus-4-6'
routing = 'fixed' # keep this comment
thinking = 'high'
legacy_compat = false
[workers]
# hand-written default
default = 'office/claude-sonnet-4-5'
pool = ['office/*']
fallback = ['office/gpt-4.1']
[workers.overrides]
reviewer = 'office/claude-sonnet-4-5'
[budget]
max_tokens_per_run = 2000
[verify]
command = 'true'
"#;
        std::fs::write(&path, original).unwrap();
        let configure = |routing, judge_model| sample().with_current(OrchestratorCurrent {
            model: "office/session-only".into(), routing, judge_model, first_setup: false,
        });
        let mut flow = configure(RoutingMode::Fixed, None);
        assert!(flow.prompt().contains("office/session-only"));
        for input in ["", "", "3"] { assert!(flow.answer(input).unwrap().is_none()); }
        assert!(flow.judge_step());
        drop(flow); // Esc discards the staged answers.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(!path.with_extension("toml.bak").exists());

        let mut flow = configure(RoutingMode::Fixed, None);
        for input in ["", ""] { assert!(flow.answer(input).unwrap().is_none()); }
        let unchanged = flow.answer("").unwrap().unwrap();
        save_orchestrator_setup(home.path(), &path, &unchanged).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(!path.with_extension("toml.bak").exists());

        let mut flow = configure(RoutingMode::Fixed, None);
        for input in ["", "", "judge", "qwen"] { assert!(flow.answer(input).unwrap().is_none()); }
        let answers = flow.answer("1").unwrap().unwrap();
        save_orchestrator_setup(home.path(), &path, &answers).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let cfg: Config = toml::from_str(&text).unwrap();
        let before: Config = toml::from_str(original).unwrap();
        assert_eq!(cfg.workers, before.workers);
        assert_eq!(cfg.budget, before.budget);
        assert_eq!(cfg.verify, before.verify);
        assert_eq!(cfg.routing_mode(), RoutingMode::Judge);
        let orch = cfg.orchestrator.unwrap();
        assert_eq!(orch.judge_model.as_ref().unwrap().to_string(), "home/qwen3-max");
        assert_eq!(orch.model, before.orchestrator.unwrap().model);
        assert!(text.contains("# keep this comment") && text.contains("thinking = 'high'") && text.contains("legacy_compat = false"));
        assert_eq!(std::fs::read_to_string(path.with_extension("toml.bak")).unwrap(), original);

        let mut flow = configure(RoutingMode::Judge, Some("home/qwen3-max".into()));
        for input in ["", "none", ""] { assert!(flow.answer(input).unwrap().is_none()); }
        assert!(flow.prompt().contains("Enter keeps home/qwen3-max"));
        let answers = flow.answer("").unwrap().unwrap();
        assert_eq!(answers.routing, "judge");
        assert!(answers.judge_model.is_none());
        assert_eq!(answers.pool, Some(vec![]));
    }

    #[test]
    fn pool_edits_are_exact_preserve_mode_and_refuse_invalid_writes() {
        use crate::config::{Config, RoutingMode};
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.toml");
        let original = "[orchestrator]\nrouting='judge'\njudge_model='office/judge'\n[workers]\npool=['office/*', 'office/gpt']\n";
        std::fs::write(&path, original).unwrap();
        let edit = |raw: &str, add| edit_worker_pool(home.path(), &path, &raw.parse().unwrap(), add, || Ok(()));
        assert!(edit("office/other", false).unwrap_err().contains("exact"));
        assert!(edit("office/gpt", true).unwrap_err().contains("already"));
        assert!(edit_worker_pool(home.path(), &path, &"blocked/x".parse().unwrap(), true, || Err("excluded".into())).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(!edit("office/gpt", false).unwrap());
        assert!(!edit("home/*", true).unwrap());
        let cfg: Config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(cfg.routing_mode(), RoutingMode::Judge);
        assert_eq!(cfg.workers.unwrap().pool.unwrap(), ["office/*".parse().unwrap(), "home/*".parse().unwrap()]);
        assert_eq!(std::fs::read_to_string(path.with_extension("toml.bak")).unwrap(), original);

        std::fs::write(&path, "[orchestrator]\nrouting='judge'\n").unwrap();
        assert!(edit("home/*", true).unwrap_err().contains("different routing mode"));
        std::fs::write(&path, "").unwrap();
        assert!(edit("home/*", true).unwrap());
        let cfg: Config = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(cfg.routing_mode(), RoutingMode::Fixed);
    }

    #[test]
    fn wizard_saves_only_active_profile_and_keeps_backup() {
        let (home, store, _, _) = crate::worker_routing::tests::fixture();
        let mut flow = OrchestratorSetup::new(crate::worker_routing::discovered(home.path(), &store));
        assert!(flow.answer("0").is_err());
        let n = |id| flow.number_of(id).unwrap().to_string();
        let (alpha, beta) = (n("alpha/gpt-5.4"), n("beta/claude-sonnet-4-5"));
        assert!(flow.answer(&alpha).unwrap().is_none());
        assert!(flow.prompt().starts_with("Worker pool"));
        assert!(flow.answer(&format!("{alpha},{beta},{beta}")).unwrap().is_none());
        assert!(flow.prompt().starts_with("Routing"));
        let answers = flow.answer("2").unwrap().unwrap();
        assert_eq!(answers.pool.as_deref().unwrap(), ["beta/claude-sonnet-4-5"], "orchestrator model is implicit");
        let path = crate::profile::config_path_in(home.path(), "work");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "# keep this comment\n[agent]\nmax_turns = 12\n[orchestrator]\nlegacy_compat = true\nmodel='alpha/gpt-5.4'\n";
        std::fs::write(&path, original).unwrap();
        save_orchestrator_setup(home.path(), &path, &answers).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let cfg: crate::config::Config = toml::from_str(&text).unwrap();
        assert!(text.contains("# keep this comment") && !text.contains("legacy_compat"));
        assert_eq!(cfg.agent.max_turns, Some(12));
        assert_eq!(cfg.routing_mode(), crate::config::RoutingMode::Fixed);
        assert!(!text.contains("default"), "{text}");
        let workers = cfg.workers.clone().unwrap();
        assert!(workers.default.is_none());
        assert_eq!(workers.pool.unwrap().len(), 1);
        assert!(!needs_orchestrator_setup(&cfg));
        assert_eq!(std::fs::read_to_string(path.with_extension("toml.bak")).unwrap(), original);
        assert!(!home.path().join("config.toml").exists());
        assert!(save_orchestrator_setup(home.path(), &path, &answers).is_err());
    }

    fn wm(id: &str, tier: Option<crate::models::Tier>) -> crate::worker_routing::WorkerModel {
        let (account, model) = id.split_once('/').unwrap();
        let mut tags = crate::models::Tags::EMPTY;
        tags.tier = tier;
        crate::worker_routing::WorkerModel { id: id.into(), account: account.into(), model: model.into(), tags, context: None }
    }

    fn sample() -> OrchestratorSetup {
        use crate::models::Tier;
        OrchestratorSetup::new(vec![
            wm("office/zz-unknown", None),
            wm("office/claude-opus-4-6-20260205", Some(Tier::Frontier)),
            wm("office/claude-opus-4-6", Some(Tier::Frontier)),
            wm("office/gpt-4.1-2025-04-14", Some(Tier::Mid)),
            wm("office/gpt-4.1", Some(Tier::Mid)),
            wm("office/claude-sonnet-4-5", Some(Tier::Mid)),
            wm("office/claude-haiku-4-5-20251001", Some(Tier::Small)),
            wm("home/qwen3-max", Some(Tier::Mid)),
        ])
    }

    #[test]
    fn dated_snapshots_collapse_and_sort_groups_by_account() {
        let flow = sample();
        // Dated with alias hidden; dated without alias kept.
        assert!(flow.number_of("office/claude-opus-4-6-20260205").is_none());
        assert!(flow.number_of("office/gpt-4.1-2025-04-14").is_none());
        assert!(flow.number_of("office/claude-haiku-4-5-20251001").is_some());
        assert_eq!(flow.number_of("office/claude-opus-4-6"), Some(1));
        assert!(flow.number_of("office/zz-unknown").unwrap() > flow.number_of("office/claude-haiku-4-5-20251001").unwrap());
        assert!(flow.number_of("home/qwen3-max").unwrap() > flow.number_of("office/zz-unknown").unwrap());
        let lines = flow.lines().join("\n");
        assert!(lines.contains("[office]") && lines.contains("[home]") && lines.contains("2 dated snapshots hidden"));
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
        let a = flow.answer("").unwrap().unwrap();
        assert_eq!(a.model.as_deref().unwrap(), "office/claude-sonnet-4-5");
        assert_eq!(a.routing, "orchestrator");
        // 1-3 includes the orchestrator itself (#3), which is implicit.
        assert_eq!(a.pool.as_deref().unwrap().len(), 4, "{:?}", a.pool);
        assert!(!a.pool.as_ref().unwrap().contains(a.model.as_ref().unwrap()));
        assert!(a.pool.as_ref().unwrap().contains(&"office/gpt-4.1-2025-04-14".to_string()));
    }

    #[test]
    fn pool_input_validation() {
        let mut flow = sample();
        flow.answer("1").unwrap();
        assert!(flow.answer("1-99").is_err());
        assert!(flow.answer("3-1").is_err());
        assert!(flow.answer("1, nope").is_err());
        assert!(flow.answer("qwen").unwrap().is_none());
        assert!(flow.take_reprint());
        // Numbers refer to the filtered view; exact ids work regardless.
        assert!(flow.answer("1, office/claude-sonnet-4-5").unwrap().is_none());
        assert!(flow.answer("4").is_err(), "routing accepts only 1, 2 or 3");
        let a = flow.answer("2").unwrap().unwrap();
        assert_eq!(a.model.as_deref().unwrap(), "office/claude-opus-4-6");
        assert_eq!(a.pool.as_deref().unwrap(), ["office/claude-sonnet-4-5", "home/qwen3-max"]);
        assert_eq!(a.routing, "fixed");
    }

    #[test]
    fn enter_on_pool_means_orchestrator_only_and_skips_routing() {
        for input in ["", "1"] {
            let mut flow = sample();
            assert!(flow.answer("1").unwrap().is_none());
            // Enter, or picking only the orchestrator model itself, finishes at once.
            let a = flow.answer(input).unwrap().expect("routing question skipped");
            assert_eq!(a.model.as_deref().unwrap(), "office/claude-opus-4-6");
            assert!(a.pool.as_deref().unwrap().is_empty());
            assert_eq!(a.routing, "orchestrator");
        }
        let mut flow = sample();
        flow.answer("1").unwrap();
        assert!(!flow.prompt().contains("default model"));
    }

    #[test]
    fn empty_pool_saves_without_default_and_stays_configured() {
        let (home, _, _, _) = crate::worker_routing::tests::fixture();
        let path = crate::profile::config_path_in(home.path(), "work");
        let answers = OrchestratorAnswers { model: Some("alpha/gpt-5.4".into()), pool: Some(vec![]), routing: "orchestrator", judge_model: None, reconfigure: false };
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        save_orchestrator_setup(home.path(), &path, &answers).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("default"), "{text}");
        let cfg: crate::config::Config = toml::from_str(&text).unwrap();
        let w = cfg.workers.as_ref().unwrap();
        assert_eq!((w.default.as_ref(), w.pool.as_deref().map(<[_]>::len)), (None, Some(0)));
        assert!(!needs_orchestrator_setup(&cfg));
        assert_eq!(cfg.routing_mode(), crate::config::RoutingMode::Orchestrator);
    }
}
