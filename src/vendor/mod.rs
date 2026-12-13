//! Vendor dispatch layer (spec §2.4–§2.6).

use crate::agent::thinking::ThinkingLevel;
use crate::provider::ApiKind;
use serde_json::{json, Value};

pub mod anthropic;
pub mod deepseek;
pub mod fallback;
pub mod minimax;
pub mod openai;
pub mod qwen;
pub mod xiaomi;
pub mod zai;

pub use anthropic::AnthropicVendor;
pub use deepseek::DeepSeekVendor;
pub use fallback::FallbackVendor;
pub use minimax::MinimaxVendor;
pub use openai::OpenAiVendor;
pub use qwen::QwenVendor;
pub use xiaomi::XiaomiVendor;
pub use zai::ZaiVendor;

pub trait Vendor: Send + Sync + std::fmt::Debug {
    fn id(&self) -> &'static str;
    /// The vendor's native/primary wire protocol, independent of URL.
    fn transport(&self) -> ApiKind;
    /// True when this vendor serves BOTH protocols off one host, split
    /// by base_url path — `/anthropic` for Anthropic-native, anything
    /// else (`/v1`, `/api/paas/v4`) for OpenAI-compat.
    ///
    /// For these the PATH decides the protocol outright; `transport()`
    /// is only the default surface, not a constraint. Vendors that
    /// speak one protocol at any path (api.openai.com,
    /// api.anthropic.com, api.deepseek.com) leave this false.
    fn dual_surface(&self) -> bool {
        false
    }

    /// The protocol to actually speak to `base_url`.
    ///
    /// Dual-surface vendors are decided by the path, in BOTH
    /// directions. Getting only one direction right was a bug: the
    /// match below rerouted an OpenAI-transport vendor onto Anthropic
    /// when the URL said `/anthropic`, but an Anthropic-transport
    /// vendor stayed Anthropic no matter what the URL said. So MiniMax
    /// — whose native surface is `/anthropic` — reported Anthropic even
    /// for `https://api.minimaxi.com/v1`, and a correct, self-consistent
    /// `base_url = ".../v1"` + `api_kind = "openai"` was flagged as
    /// contradicting the vendor.
    ///
    /// Asymmetry was never justified. A host that splits protocols by
    /// path splits them both ways.
    fn transport_for(&self, base_url: &str) -> ApiKind {
        if self.dual_surface() {
            if url_is_anthropic_surface(base_url) {
                return ApiKind::Anthropic;
            }
            // Only a URL that actually HAS a path says anything. A bare
            // host (`https://api.minimaxi.com`) discriminates nothing,
            // so fall through to the vendor's default surface —
            // treating it as OpenAI would send `provider = "minimax"`
            // with no path straight into a 404.
            if url_has_path(base_url) {
                return ApiKind::Openai;
            }
            return self.transport();
        }
        match self.transport() {
            // Kept for the fallback vendor and any single-protocol
            // vendor pointed at an unexpected `/anthropic` surface:
            // better to switch than to POST `/anthropic/chat/completions`.
            ApiKind::Openai if url_is_anthropic_surface(base_url) => ApiKind::Anthropic,
            native => native,
        }
    }
    /// Model-list suffix relative to the configured API surface.
    fn list_models_path(&self, kind: ApiKind) -> Option<&str> {
        Some(match kind {
            ApiKind::Openai => "/models",
            ApiKind::Anthropic => "/v1/models",
        })
    }
    fn parse_models(
        &self,
        kind: ApiKind,
        body: &Value,
    ) -> Result<Vec<crate::discovery::ListedModel>, &'static str> {
        crate::discovery::parse_models(kind, body)
    }
    fn default_base_url(&self) -> Option<&'static str> {
        None
    }
    /// Model-specific request cap for the Anthropic Messages transport.
    fn anthropic_max_tokens(&self, _model: &str) -> Option<u32> {
        None
    }
    fn supports_thinking(&self, _model: &str) -> bool {
        false
    }
    /// Override thinking for the Anthropic Messages transport when its fields differ.
    fn write_anthropic_thinking(&self, body: &mut Value, level: ThinkingLevel, model: &str) {
        self.write_thinking(body, level, model);
    }
    fn write_thinking(&self, body: &mut Value, level: ThinkingLevel, _model: &str) {
        body["reasoning_effort"] = json!(openai_effort_string(level));
    }
}

/// True when a base_url addresses a gateway's Anthropic-protocol
/// surface, i.e. the path component is (or contains) `/anthropic`:
/// `token-plan-cn.xiaomimimo.com/anthropic`, `api.z.ai/api/anthropic`,
/// `api.minimax.chat/anthropic`.
///
/// Host-only URLs like `https://api.anthropic.com` deliberately do NOT
/// match — the name is in the host, not the path, and those vendors
/// already declare an Anthropic transport.
pub fn url_is_anthropic_surface(base_url: &str) -> bool {
    let u = base_url.trim_end_matches('/').to_ascii_lowercase();
    u.ends_with("/anthropic") || u.contains("/anthropic/")
}

/// True when `base_url` carries a path component beyond the host —
/// `https://h/v1` yes, `https://h` and `https://h/` no.
///
/// For a dual-surface vendor the path is what names the protocol
/// surface, so its absence is not "the OpenAI one", it is "unstated".
pub fn url_has_path(base_url: &str) -> bool {
    let after_scheme = base_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(base_url);
    match after_scheme.split_once('/') {
        Some((_host, path)) => !path.trim_matches('/').is_empty(),
        None => false,
    }
}

pub fn openai_effort_string(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => "high",
    }
}

pub(crate) fn named_vendor(name: &str) -> Option<Box<dyn Vendor>> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "anthropic" | "claude" => Box::new(AnthropicVendor),
        "openai" | "gpt" => Box::new(OpenAiVendor),
        "deepseek" => Box::new(DeepSeekVendor),
        "zai" | "z.ai" => Box::new(ZaiVendor),
        "qwen" | "dashscope" => Box::new(QwenVendor),
        "minimax" => Box::new(MinimaxVendor),
        "xiaomi" | "xiaomimimo" => Box::new(XiaomiVendor),
        "ollama" | "fallback" => Box::new(FallbackVendor),
        _ => return None,
    })
}

pub fn pick_vendor(
    cfg_provider: Option<&str>,
    base_url: Option<&str>,
    model: &str,
) -> Box<dyn Vendor> {
    if let Some(p) = cfg_provider {
        if let Some(vendor) = named_vendor(p) {
            return vendor;
        }
        crate::note!(
            "nanopi: unknown provider `{}` — falling through to sniff",
            p
        );
    }
    if let Some(url) = base_url {
        let u = url.to_ascii_lowercase();
        if u.contains("api.deepseek.com") {
            return Box::new(DeepSeekVendor);
        }
        if u.contains("api.z.ai") || u.contains("open.bigmodel.cn") {
            return Box::new(ZaiVendor);
        }
        if u.contains("dashscope") || u.contains("qwen") {
            return Box::new(QwenVendor);
        }
        if u.contains("minimax") {
            return Box::new(MinimaxVendor);
        }
        if u.contains("xiaomimimo") {
            return Box::new(XiaomiVendor);
        }
        if u.contains("anthropic.com") {
            return Box::new(AnthropicVendor);
        }
    }
    let m = model.to_ascii_lowercase();
    if m.starts_with("claude-") {
        return Box::new(AnthropicVendor);
    }
    if m.starts_with("gpt-")
        || m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("chatgpt-")
    {
        return Box::new(OpenAiVendor);
    }
    if m.starts_with("deepseek-") {
        return Box::new(DeepSeekVendor);
    }
    if m.starts_with("glm-") {
        return Box::new(ZaiVendor);
    }
    if m.starts_with("qwen") || m.starts_with("qwq-") {
        return Box::new(QwenVendor);
    }
    if m.starts_with("minimax-") {
        return Box::new(MinimaxVendor);
    }
    Box::new(FallbackVendor)
}

#[cfg(test)]
mod tests;
