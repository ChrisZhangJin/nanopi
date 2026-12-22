//! Thinking depth: one level, sent per model as the right wire field.
//!
//! - Claude 5 and Claude 4.6-4.8: adaptive thinking plus
//!   `output_config.effort` ([`uses_effort`]). These models reject (or,
//!   on 4.6, deprecate) a fixed `budget_tokens`; effort is the control.
//! - Older thinking-capable Claude models (3.7, 4.0-4.5): the original
//!   `thinking: {type: "enabled", budget_tokens}`.
//!
//! The user sets it with `/effort`, Shift+Tab or `/settings`; `None`
//! (`/effort auto`) sends nothing and leaves the model's own default.
//!
//! Mirrors PI's ThinkingLevel enum (see
//! `packages/ai/src/types.ts:79-80`). Token budgets match PI's
//! `simple-options.ts:59-64` defaults; Xhigh and Max clamp to High
//! on token-based Anthropic providers (PI does the same at
//! `bedrock-converse-stream.ts:1119`).

use std::fmt;

/// One of Anthropic's 6 thinking budget levels. `Off` is represented
/// as `Option<ThinkingLevel>::None` at the API surface — no need for
/// a redundant enum variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    /// Token budget the model gets for its private reasoning trace.
    /// Anthropic's public docs cap this at 16384 for Claude Opus 4.x
    /// today; Xhigh and Max are provided for parity with PI but land
    /// on the same value.
    pub fn budget_tokens(self) -> u32 {
        match self {
            ThinkingLevel::Minimal => 1024,
            ThinkingLevel::Low => 2048,
            ThinkingLevel::Medium => 8192,
            ThinkingLevel::High => 16384,
            // Anthropic clamps > High to High for now — mirror that
            // instead of sending values Anthropic will reject or
            // silently clip.
            ThinkingLevel::Xhigh => 16384,
            ThinkingLevel::Max => 16384,
        }
    }

    /// Ordered list for UI pickers — Off (as `None`) then the six
    /// active levels ascending in budget.
    pub fn all() -> &'static [ThinkingLevel] {
        &[
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::Xhigh,
            ThinkingLevel::Max,
        ]
    }
}

impl ThinkingLevel {
    /// The `effort` value for this level. `Minimal` has no effort of its
    /// own and maps to `low`.
    pub fn effort(self) -> &'static str {
        match self {
            ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
            ThinkingLevel::Xhigh => "xhigh",
            ThinkingLevel::Max => "max",
        }
    }
}

/// `max_tokens` for models that think adaptively: they think by default,
/// and the thinking counts against `max_tokens`, so the old 4096 left
/// little room for the answer (a long reply or a whole-file `write` was
/// cut off). Well under their 128K output cap; only generated tokens are
/// billed. Requests stream, so a large value is no timeout risk.
pub const ADAPTIVE_MAX_TOKENS: u32 = 64_000;

/// Reduce a model id to the bare vendor model name used by the
/// capability allowlists below: lowercased, with any routing prefix
/// dropped by taking the last non-empty `/`-separated segment. Routed
/// workers send ids like `anthropic/claude-opus-5-5` or account-qualified
/// `office/anthropic/claude-opus-5-5`; matching those on the full id made
/// every helper here return false (images stripped, thinking disabled).
/// `:tag` / `@version` suffixes are left alone — the lists match by
/// prefix, so they don't stop a match.
pub(crate) fn normalize_model_id(model_id: &str) -> String {
    model_id
        .rsplit('/')
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Claude models whose thinking is controlled by `output_config.effort`
/// with `thinking: {type: "adaptive"}` (Claude 5 family; Opus 4.6-4.8,
/// Sonnet 4.6).
pub fn uses_effort(model_id: &str) -> bool {
    let m = normalize_model_id(model_id);
    [
        "claude-opus-5",
        "claude-sonnet-5",
        "claude-haiku-5",
        "claude-fable-5",
        "claude-mythos-5",
        "claude-opus-4-6",
        "claude-opus-4-7",
        "claude-opus-4-8",
        "claude-sonnet-4-6",
    ]
    .iter()
    .any(|p| m.starts_with(p))
}

/// What a thinking level becomes on the wire for one model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingWire {
    /// `thinking: {type: "adaptive"}` + `output_config.effort`.
    /// `clamped` is set when the model lacks the asked-for level.
    Effort { effort: &'static str, clamped: bool },
    /// `thinking: {type: "enabled", budget_tokens}`.
    Budget(u32),
    /// The model takes no thinking control; nothing is sent.
    Unsupported,
}

pub fn wire(model_id: &str, level: ThinkingLevel) -> ThinkingWire {
    if uses_effort(model_id) {
        let m = normalize_model_id(model_id);
        // 4.6 has low/medium/high/max; `xhigh` arrived with Opus 4.7.
        let no_xhigh = m.starts_with("claude-opus-4-6") || m.starts_with("claude-sonnet-4-6");
        if no_xhigh && level == ThinkingLevel::Xhigh {
            return ThinkingWire::Effort {
                effort: "high",
                clamped: true,
            };
        }
        return ThinkingWire::Effort {
            effort: level.effort(),
            clamped: false,
        };
    }
    if supports_thinking(model_id) {
        return ThinkingWire::Budget(level.budget_tokens());
    }
    ThinkingWire::Unsupported
}

/// One line saying what the model receives — for `/effort` and the
/// confirmation after a change.
pub fn describe(model_id: &str, level: Option<ThinkingLevel>) -> String {
    match level {
        None if uses_effort(model_id) => {
            "nothing — the model uses its own default effort".to_string()
        }
        None => "nothing — thinking off".to_string(),
        Some(l) => match wire(model_id, l) {
            ThinkingWire::Effort { effort, clamped } => format!(
                "thinking: adaptive · output_config.effort = \"{effort}\"{}",
                if clamped {
                    format!(" ({l} is not available on this model)")
                } else {
                    String::new()
                }
            ),
            ThinkingWire::Budget(b) => format!("thinking.budget_tokens = {b}"),
            ThinkingWire::Unsupported => {
                "nothing — this model takes no thinking setting".to_string()
            }
        },
    }
}

/// Write the Anthropic thinking fields for `level` into a request body.
/// Shared by the native Anthropic provider and the Anthropic vendor (the
/// latter also on an OpenAI-compatible gateway, where these fields pass
/// through to the model as-is).
pub fn write_anthropic(body: &mut serde_json::Value, level: ThinkingLevel, model_id: &str) {
    use serde_json::json;
    match wire(model_id, level) {
        ThinkingWire::Effort { effort, .. } => {
            body["thinking"] = json!({"type": "adaptive"});
            if !body["output_config"].is_object() {
                body["output_config"] = json!({});
            }
            body["output_config"]["effort"] = json!(effort);
            let cur = body["max_tokens"].as_u64().unwrap_or(0);
            if cur < u64::from(ADAPTIVE_MAX_TOKENS) {
                body["max_tokens"] = json!(ADAPTIVE_MAX_TOKENS);
            }
        }
        ThinkingWire::Budget(budget) => {
            body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
            // Anthropic requires max_tokens > budget_tokens so the model
            // has room to answer after thinking.
            body["max_tokens"] = json!(budget + 4096);
        }
        ThinkingWire::Unsupported => {}
    }
}

impl fmt::Display for ThinkingLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ThinkingLevel::Minimal => "minimal",
            ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
            ThinkingLevel::Xhigh => "xhigh",
            ThinkingLevel::Max => "max",
        })
    }
}

impl std::str::FromStr for ThinkingLevel {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "minimal" => ThinkingLevel::Minimal,
            "low" => ThinkingLevel::Low,
            "medium" | "med" => ThinkingLevel::Medium,
            "high" => ThinkingLevel::High,
            "xhigh" | "x-high" | "extra-high" => ThinkingLevel::Xhigh,
            "max" => ThinkingLevel::Max,
            _ => return Err(()),
        })
    }
}

/// Whether the given model id accepts multimodal image content.
///
/// Three sources, first definitive answer wins:
///
/// 1. **Catalogue** — [`crate::models::lookup`] resolves routed ids
///    (`office/anthropic/…`, Bedrock `us.anthropic.…`) and the user's
///    `models.json` entries, which are merged over the builtin table at
///    startup. Its `vision` tag is the same field worker routing shows
///    as a capability, so a user can settle a model's answer in one
///    place (`"vision": true` / `false`) without a code change.
/// 2. **Name patterns** for ids the catalogue has nothing to say about
///    (a new DeepSeek/GLM/Qwen vision release, an unreleased gateway
///    alias). Deliberately short and family-level.
/// 3. **False**. Unknown stays false: both providers strip image blocks
///    when this returns false, and the alternative is shipping 5MB of
///    base64 to a text-only model that 400s on it.
///
/// Note the ordering matters in both directions: a catalogue `vision:
/// false` override beats a matching name pattern (the old bug here was
/// purely naming-based, so families absent from the pattern list lost
/// their images silently).
pub fn supports_vision(model_id: &str) -> bool {
    supports_vision_with(model_id, |id| {
        crate::models::lookup(id).and_then(|m| m.metadata.vision)
    })
}

/// [`supports_vision`] with the catalogue injected, so tests can exercise
/// the decision order (including `models.json`-style entries) without
/// installing a process-global catalogue.
fn supports_vision_with(model_id: &str, catalogue: impl Fn(&str) -> Option<bool>) -> bool {
    if let Some(known) = catalogue(model_id) {
        return known;
    }
    vision_by_name(&normalize_model_id(model_id))
}

/// Pattern fallback for ids the catalogue doesn't rate. Case-insensitive
/// (the caller lowercases). Conservative on purpose — only families that
/// are vision-only or vision-by-default are listed.
fn vision_by_name(m: &str) -> bool {
    if m.is_empty() {
        return false;
    }
    // Claude: vision since Claude 3, and every 3.5+ model ships with it.
    // The 5.x arm is not cosmetic — both providers stripped image blocks
    // for Claude 5 ids while the list ended at 4.x.
    if m.starts_with("claude-opus-5")
        || m.starts_with("claude-sonnet-5")
        || m.starts_with("claude-haiku-5")
        || m.starts_with("claude-fable-5")
        || m.starts_with("claude-opus-4")
        || m.starts_with("claude-sonnet-4")
        || m.starts_with("claude-haiku-4")
        || m.starts_with("claude-3-5-sonnet")
        || m.starts_with("claude-3-5-haiku")
        || m.starts_with("claude-3-7-sonnet")
        || m.starts_with("claude-3-opus")
        || m.starts_with("claude-3-sonnet")
        || m.starts_with("claude-3-haiku")
    {
        return true;
    }
    // OpenAI: gpt-4o, gpt-4.1, gpt-4.5, gpt-5+, and the o3/o4 reasoning
    // families all take images. gpt-4 (original) is deprecated.
    if m.starts_with("gpt-4o")
        || m.starts_with("gpt-4.1")
        || m.starts_with("gpt-4.5")
        || m.starts_with("gpt-5")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m == "gpt-4-vision-preview"
    {
        return true;
    }
    // Google Gemini: every 1.5+ revision is multimodal.
    if m.starts_with("gemini-") {
        return true;
    }
    // Vendors that put it in the name: qwen-vl / qwen2-5-vl / qwen3-vl,
    // deepseek-*-vision-*, MiniMax-VL (all `-vl`), InternVL (no dash, so
    // listed). `-vl` also catches `…-vl-max` suffixes without matching
    // `…-vllm`.
    if m.contains("vision") || m.contains("-vl") || m.starts_with("internvl") {
        return true;
    }
    // GLM vision: glm-4v, glm-4.6v, glm-4.6v-flash, glm-5v-turbo — the
    // version digits followed by `v`, as opposed to text-only glm-4.7-flash.
    if glm_vision(m) {
        return true;
    }
    // Other open-weight multimodal families, prefix-level only.
    if m.starts_with("pixtral") || m.starts_with("llava") || m.starts_with("molmo") {
        return true;
    }
    false
}

/// `glm-<version>v…` — the `v` right after the version marks the vision
/// SKU: `glm-4v`, `glm-4.6v-flash`, `glm-4-6v`, `glm-5v-turbo`. The
/// version is consumed as digits/`.`/`-`, so text models such as
/// `glm-4.7-flash` (→ `flash`) and `glm-4-flash` (→ `flash`) don't match.
///
/// `glm-5.3-flash` and its `flashx` / `flashx-legal` variants are the
/// exception: they match by prefix. Z.ai documents GLM-5.3-Flash and
/// FlashX as natively multimodal (image input via `image_url` content
/// parts), so the `v` marker doesn't appear in their ids. Plain
/// `glm-5.3`, `glm-5.4` and `glm-4.7-flash` are not treated as vision.
fn glm_vision(m: &str) -> bool {
    if m.starts_with("glm-5.3-flash") {
        return true;
    }
    let Some(rest) = m.strip_prefix("glm-") else {
        return false;
    };
    let after = rest.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == '-');
    after.len() < rest.len() && after.starts_with('v')
}

/// Whether the given model id accepts Anthropic's `thinking`
/// parameter. Conservative allowlist — Anthropic's extended thinking
/// shipped in Claude 3.7 Sonnet, then rolled into the 4.x family.
///
/// Unknown ids default to false so we don't send `thinking` to a
/// gateway that doesn't recognize it (some proxies 400 on unknown
/// top-level params instead of ignoring them).
pub fn supports_thinking(model_id: &str) -> bool {
    let m = normalize_model_id(model_id);
    // Claude 5 family and Claude 4.6-4.8 take thinking through effort
    // (`uses_effort`): adaptive thinking, no `budget_tokens`.
    if uses_effort(&m) {
        return true;
    }
    // Claude 4.x family — every current member supports thinking.
    if m.starts_with("claude-opus-4") || m.starts_with("claude-sonnet-4") {
        return true;
    }
    // Extended-thinking preview in Claude 3.7 Sonnet.
    if m.starts_with("claude-3-7-sonnet") {
        return true;
    }
    false
}

#[cfg(test)]
mod tests;
