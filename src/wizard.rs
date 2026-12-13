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
mod account_editor;
#[path = "wizard/io.rs"]
mod file_io;
mod probe;
mod profile_setup;

#[allow(unused_imports)]
use self::{account_editor::*, file_io::*, probe::*, profile_setup::*};

pub use self::account_editor::{
    existing_account_ids, run_account_editor, run_account_wizard, start_account_flow,
};
pub(crate) use self::account_editor::{AccountEditReply, AccountEditor, ACCOUNT_EDIT_SAVED};
pub use self::file_io::{clean_input, write_config_toml, write_key_file, WizardDraft};
pub use self::probe::{
    probe_account, probe_account_url, probe_config, redact_detail, status_hint, ProbeReport,
};
pub(crate) use self::profile_setup::{
    ordered_catalogue, save_profile_setup, ProfileAnswers, ProfileCurrent,
};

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
const CUSTOM_HINT: &str =
    "Any OpenAI- or Anthropic-compatible endpoint. Local backends need no key, \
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
        Self {
            lines,
            next: Next::Ask(prompt),
        }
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
        let c = if c.is_ascii_alphanumeric() || c == '_' {
            c.to_ascii_lowercase()
        } else {
            '-'
        };
        if c == '-' && (out.is_empty() || out.ends_with('-')) {
            continue;
        }
        out.push(c);
    }
    let mut out: String = out.trim_end_matches('-').chars().take(48).collect();
    while out.ends_with('-') {
        out.pop();
    }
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
    let Ok(url) = url::Url::parse(base_url) else {
        return "custom".into();
    };
    if crate::account::localhost(&url) {
        return if url.port() == Some(11434) {
            "ollama"
        } else {
            "local"
        }
        .into();
    }
    let slug = match url.host() {
        Some(url::Host::Domain(host)) => {
            let labels: Vec<&str> = host
                .trim_end_matches('.')
                .split('.')
                .filter(|l| !l.is_empty())
                .collect();
            let body = if labels.len() > 1 {
                &labels[..labels.len() - 1]
            } else {
                &labels[..]
            };
            body.iter()
                .find(|l| !GENERIC.contains(&l.to_ascii_lowercase().as_str()))
                .or(body.last())
                .map(|l| sanitize_id(l))
                .unwrap_or_default()
        }
        _ => String::new(),
    };
    if slug.is_empty() {
        "custom".into()
    } else {
        slug
    }
}

/// `base`, or `base-2`, `base-3`, … whichever is not yet taken.
fn unique_id(base: &str, existing: &[String]) -> String {
    let taken = |id: &str| existing.iter().any(|e| e == id);
    if !taken(base) {
        return base.to_string();
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|id| !taken(id))
        .expect("unbounded")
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
        let base = if p.is_custom {
            custom_slug(&self.base_url)
        } else {
            preset_slug(p)
        };
        let base = if base.is_empty() {
            "account".to_string()
        } else {
            base
        };
        unique_id(&base, existing)
    }

    fn account_id_prompt(&self) -> String {
        prompt_default("account id", Some(&self.default_account_id()))
    }

    /// Ask the account id next (account mode), else the model. Accounts
    /// never ask a model: the probe lists the models instead.
    fn after_endpoint(&mut self) -> Reply {
        let p = &PROVIDER_PRESETS[self.preset];
        let lines = if p.is_custom {
            Vec::new()
        } else {
            vec![format!("default endpoint: {}", p.base_url)]
        };
        if self.account_ids.is_some() {
            self.step = Step::AccountId;
            return Reply::ask(lines, self.account_id_prompt());
        }
        let mut reply = if self.account {
            self.skip_model()
        } else {
            self.ask_model()
        };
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
            return Reply {
                lines: vec![],
                next: Next::Probe,
            };
        }
        self.step = Step::ApiKey;
        Reply::ask(vec![], self.api_key_prompt())
    }

    /// Feed one answer (already trimmed of surrounding quotes by
    /// [`clean_input`]).
    pub fn answer(&mut self, input: &str) -> Reply {
        let or_default = |v: &str, d: Option<&str>| {
            if v.is_empty() {
                d.unwrap_or("").to_string()
            } else {
                v.to_string()
            }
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
                            Reply::ask(
                                vec![CUSTOM_HINT.to_string()],
                                prompt_default("base_url", self.draft.base_url.as_deref()),
                            )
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
                let v = or_default(
                    input,
                    Some(self.draft.api_kind.as_deref().unwrap_or("openai")),
                );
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
                let id = if input.is_empty() {
                    self.default_account_id()
                } else {
                    input.to_string()
                };
                let existing = self.account_ids.as_deref().unwrap_or(&[]);
                let err = match crate::account::validate_id(&id) {
                    Err(e) => Some(e),
                    Ok(()) if existing.contains(&id) => {
                        Some(format!("account `{id}` already exists."))
                    }
                    Ok(()) => None,
                };
                if let Some(e) = err {
                    return Reply::ask(vec![e], self.account_id_prompt());
                }
                self.account_id = id;
                if self.account {
                    self.skip_model()
                } else {
                    self.ask_model()
                }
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
                Reply {
                    lines: vec![],
                    next: Next::Probe,
                }
            }
            Step::ProbeFailed => match input.to_ascii_lowercase().as_str() {
                "r" | "retry" => Reply {
                    lines: vec![],
                    next: Next::Probe,
                },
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
        if err == "HTTP 400"
            && self.base_url.contains("open.bigmodel.cn")
            && self.model.starts_with("glm-")
            && !self.model.contains('.')
        {
            lines.push("Check the model ID: GLM model IDs use dots, e.g. glm-5.4.".into());
        }
        Reply::ask(lines, "retry / edit / abort? [r/e/a]: ".to_string())
    }

    /// Account mode: the model-list probe failed. Shows status, the
    /// redacted response and a hint, then offers retry / edit / save
    /// anyway / abort.
    pub fn account_probe_failed(&mut self, report: &ProbeReport) -> Reply {
        self.step = Step::ProbeFailed;
        Reply::ask(
            report.failure_lines(),
            "retry / edit / save anyway / abort? [r/e/s/a]: ".to_string(),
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
pub async fn run_wizard_at(
    target: &WizardTarget,
    force_overwrite_prompt: bool,
) -> anyhow::Result<()> {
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
    let account = store
        .accounts()
        .get(id)
        .ok_or("account not found after saving")?;
    Ok(crate::discovery::refresh(home, id, account, true).await)
}

pub async fn discover_new_account(home: &Path, id: &str) -> String {
    match account_discovery(home, id).await {
        Ok(list) => format!(
            "account `{id}` created · {} models ({}){}",
            list.models.len(),
            list.source.as_str(),
            list.diagnostic
                .map(|e| format!(" · {e}"))
                .unwrap_or_default()
        ),
        Err(e) => format!("account `{id}` created · discovery: {e}"),
    }
}

pub fn check_new_account(home: &Path, id: &str) -> Result<(), String> {
    crate::account::validate_id(id)?;
    if crate::account::AccountStore::load_in(home)?
        .accounts()
        .contains_key(id)
    {
        return Err("account already exists".into());
    }
    Ok(())
}

fn read_secret(prompt: &str) -> anyhow::Result<String> {
    use crossterm::{
        event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
        terminal,
    };
    use std::io::IsTerminal;
    if !io::stdin().is_terminal() {
        return read_line(prompt);
    }
    print!("{prompt}");
    io::stdout().flush()?;
    terminal::enable_raw_mode()?;
    struct Raw;
    impl Drop for Raw {
        fn drop(&mut self) {
            let _ = terminal::disable_raw_mode();
            println!();
        }
    }
    let _raw = Raw;
    let mut secret = String::new();
    loop {
        match event::read()? {
            Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                KeyCode::Enter => return Ok(clean_input(&secret)),
                KeyCode::Backspace => {
                    secret.pop();
                }
                KeyCode::Esc => anyhow::bail!("wizard cancelled"),
                KeyCode::Char('c' | 'd') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    anyhow::bail!("wizard cancelled")
                }
                KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => secret.push(c),
                _ => {}
            },
            Event::Paste(s) => secret.push_str(&s),
            _ => {}
        }
    }
}

use crate::config::WorkPreference;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod profile_setup_tests;
