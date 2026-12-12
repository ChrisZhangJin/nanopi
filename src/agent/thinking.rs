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
            return ThinkingWire::Effort { effort: "high", clamped: true };
        }
        return ThinkingWire::Effort { effort: level.effort(), clamped: false };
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
                if clamped { format!(" ({l} is not available on this model)") } else { String::new() }
            ),
            ThinkingWire::Budget(b) => format!("thinking.budget_tokens = {b}"),
            ThinkingWire::Unsupported => "nothing — this model takes no thinking setting".to_string(),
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
fn glm_vision(m: &str) -> bool {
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
mod tests {
    use super::*;

    #[test]
    fn effort_models_get_adaptive_thinking_and_effort() {
        use serde_json::json;
        for m in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5", "claude-fable-5-2", "claude-opus-4-7"] {
            assert!(uses_effort(m), "{m}");
            let mut b = json!({"max_tokens": 4096});
            write_anthropic(&mut b, ThinkingLevel::Xhigh, m);
            assert_eq!(b["thinking"], json!({"type": "adaptive"}), "{m}");
            assert_eq!(b["output_config"]["effort"], "xhigh", "{m}");
            assert!(b["thinking"].get("budget_tokens").is_none(), "{m}: budget_tokens 400s here");
            assert_eq!(b["max_tokens"], ADAPTIVE_MAX_TOKENS);
        }
        // Minimal has no effort of its own.
        assert_eq!(wire("claude-opus-5-5", ThinkingLevel::Minimal), ThinkingWire::Effort { effort: "low", clamped: false });
        // 4.6 has no xhigh.
        assert_eq!(wire("claude-opus-4-6", ThinkingLevel::Xhigh), ThinkingWire::Effort { effort: "high", clamped: true });
        assert_eq!(wire("claude-sonnet-4-6", ThinkingLevel::Max), ThinkingWire::Effort { effort: "max", clamped: false });
        // An existing output_config (e.g. a format) is kept.
        let mut b = json!({"output_config": {"format": {"type": "json_schema"}}});
        write_anthropic(&mut b, ThinkingLevel::Low, "claude-opus-5-5");
        assert_eq!(b["output_config"]["format"]["type"], "json_schema");
        assert_eq!(b["output_config"]["effort"], "low");
    }

    #[test]
    fn older_models_keep_budget_tokens_and_others_get_nothing() {
        use serde_json::json;
        for m in ["claude-opus-4-5", "claude-sonnet-4-5", "claude-opus-4-1", "claude-3-7-sonnet-latest"] {
            assert!(!uses_effort(m), "{m}");
            assert_eq!(wire(m, ThinkingLevel::Medium), ThinkingWire::Budget(8192), "{m}");
        }
        let mut b = json!({"max_tokens": 4096});
        write_anthropic(&mut b, ThinkingLevel::Medium, "claude-opus-4-5");
        assert_eq!(b["thinking"], json!({"type": "enabled", "budget_tokens": 8192}));
        assert!(b.get("output_config").is_none());
        let mut b = json!({});
        write_anthropic(&mut b, ThinkingLevel::High, "gpt-4o");
        assert_eq!(b, json!({}));
        assert_eq!(wire("gpt-4o", ThinkingLevel::High), ThinkingWire::Unsupported);
    }

    #[test]
    fn describe_says_what_is_sent() {
        assert!(describe("claude-opus-5-5", Some(ThinkingLevel::High)).contains("output_config.effort = \"high\""));
        assert!(describe("claude-opus-4-6", Some(ThinkingLevel::Xhigh)).contains("not available"));
        assert!(describe("claude-opus-4-5", Some(ThinkingLevel::Medium)).contains("budget_tokens = 8192"));
        assert!(describe("claude-opus-5-5", None).contains("own default"));
        assert!(describe("gpt-4o", Some(ThinkingLevel::High)).contains("no thinking setting"));
    }

    #[test]
    fn budget_tokens_match_pi_defaults() {
        assert_eq!(ThinkingLevel::Minimal.budget_tokens(), 1024);
        assert_eq!(ThinkingLevel::Low.budget_tokens(), 2048);
        assert_eq!(ThinkingLevel::Medium.budget_tokens(), 8192);
        assert_eq!(ThinkingLevel::High.budget_tokens(), 16384);
    }

    #[test]
    fn xhigh_and_max_clamp_to_high() {
        // Claude token-based providers clamp above High — matches PI.
        assert_eq!(ThinkingLevel::Xhigh.budget_tokens(), 16384);
        assert_eq!(ThinkingLevel::Max.budget_tokens(), 16384);
    }

    #[test]
    fn display_and_parse_roundtrip() {
        for &lvl in ThinkingLevel::all() {
            let s = lvl.to_string();
            let back: ThinkingLevel = s.parse().unwrap();
            assert_eq!(back, lvl, "roundtrip broken for {lvl}");
        }
    }

    #[test]
    fn from_str_accepts_common_aliases() {
        assert_eq!(
            "MEDIUM".parse::<ThinkingLevel>().unwrap(),
            ThinkingLevel::Medium
        );
        assert_eq!(
            "med".parse::<ThinkingLevel>().unwrap(),
            ThinkingLevel::Medium
        );
        assert_eq!(
            "x-high".parse::<ThinkingLevel>().unwrap(),
            ThinkingLevel::Xhigh
        );
        assert!("nonsense".parse::<ThinkingLevel>().is_err());
    }

    #[test]
    fn supports_thinking_allows_current_claude_family() {
        // Claude 5. These four lines are the regression: the gate in
        // `provider/anthropic.rs` reads this function to decide whether
        // to send `thinking` at all, so a missing family here disables
        // extended thinking outright while the UI still reports a level.
        assert!(supports_thinking("claude-opus-5"));
        assert!(supports_thinking("claude-sonnet-5"));
        assert!(supports_thinking("claude-fable-5"));
        assert!(supports_thinking("claude-sonnet-5-20260501"));
        assert!(supports_thinking("claude-opus-4-7"));
        assert!(supports_thinking("claude-opus-4-7-20260101"));
        assert!(supports_thinking("claude-sonnet-4-6"));
        assert!(supports_thinking("claude-3-7-sonnet-latest"));
    }

    #[test]
    fn supports_thinking_rejects_older_and_unknown() {
        assert!(!supports_thinking("claude-3-5-sonnet"));
        assert!(!supports_thinking("claude-haiku-4-5"));
        assert!(!supports_thinking("gpt-4o"));
        assert!(!supports_thinking("unknown-model"));
    }

    #[test]
    fn supports_vision_claude_5_family() {
        // Regression: Claude 5 ids were missing from the allowlist, so
        // images from `read` were stripped before reaching the model.
        assert!(supports_vision("claude-opus-5-5"));
        assert!(supports_vision("claude-sonnet-5"));
        assert!(supports_vision("claude-haiku-5-5"));
        assert!(supports_vision("claude-fable-5-1"));
        assert!(supports_vision("Claude-Opus-5-5"));
        assert!(!supports_vision("unknown-model"));
    }

    #[test]
    fn normalize_model_id_strips_routing_prefixes() {
        assert_eq!(normalize_model_id("anthropic/claude-opus-5-5"), "claude-opus-5-5");
        assert_eq!(normalize_model_id("office/anthropic/claude-haiku-5-5"), "claude-haiku-5-5");
        assert_eq!(normalize_model_id("Anthropic/Claude-Sonnet-5"), "claude-sonnet-5");
        assert_eq!(normalize_model_id("anthropic/claude-opus-5-5/"), "claude-opus-5-5");
        assert_eq!(normalize_model_id("claude-opus-5-5"), "claude-opus-5-5");
        assert_eq!(normalize_model_id(""), "");
    }

    #[test]
    fn supports_vision_routed_ids() {
        // Regression: routed workers use provider/account-qualified ids,
        // and both providers stripped images because the prefix match ran
        // on the full id.
        assert!(supports_vision("anthropic/claude-opus-5-5"));
        assert!(supports_vision("office/anthropic/claude-haiku-5-5"));
        assert!(supports_vision("Anthropic/Claude-Sonnet-5"));
        assert!(supports_vision("openai/gpt-4o-mini"));
        assert!(!supports_vision("openai/unknown-model"));
        assert!(!supports_vision("office/openai/unknown-model"));
    }

    /// The catalogue answers first, including `models.json`-style
    /// entries, and a catalogue `false` overrides a matching name
    /// pattern — so one user config line settles a model's vision.
    #[test]
    fn supports_vision_catalogue_answer_wins_over_names() {
        // `models.json` custom entries are merged into the catalogue;
        // this closure stands in for `models::lookup` so the test does
        // not install a process-global catalogue.
        let catalogue = |id: &str| match id {
            "office/acme/acme-omni-2" => Some(true),
            "acme-inline-art" => Some(false),
            "qwen-vl-max" => Some(false),
            _ => None,
        };
        assert!(supports_vision_with("office/acme/acme-omni-2", catalogue));
        assert!(!supports_vision_with("acme-inline-art", catalogue));
        // Catalogue `false` beats the `-vl` name pattern.
        assert!(!supports_vision_with("qwen-vl-max", catalogue));
        // No catalogue opinion for this id: the name pattern still applies.
        assert!(supports_vision_with("qwen-vl-max-extra", catalogue));
        // Catalogue `true` beats a name the patterns don't know.
        assert!(!vision_by_name("acme-omni-2"));
    }

    /// The catalogue consulted by the real entry point is
    /// `models::lookup`, which resolves routed ids and the merged
    /// catalogue (builtin tags here, `models.json` at runtime).
    #[test]
    fn supports_vision_reads_catalogue_tags() {
        // FRONTIER entries carry `vision: Some(true)`, and the name
        // patterns don't know these ids at all — so a true here can only
        // come from the catalogue.
        assert!(supports_vision("claude-opus-4-5"));
        assert!(supports_vision("claude-opus-4-5-20251101"));
        assert!(supports_vision("office/anthropic/claude-opus-4-5"));
        // Entries that leave vision unrated (BALANCED here) hand the
        // decision to the name patterns: MiniMax-M2.5 has no `-vl`.
        assert!(crate::models::lookup("MiniMax-M2.5").is_some());
        assert!(!supports_vision("MiniMax-M2.5"));
        // An id the catalogue has no entry for falls through to names.
        assert!(crate::models::lookup("acme-mystery-model-1").is_none());
        assert!(!supports_vision("acme-mystery-model-1"));
    }

    /// Families absent from the catalogue are recognised by name, on the
    /// normalized id (routing prefixes stripped).
    #[test]
    fn supports_vision_name_patterns() {
        for m in [
            // Vision SKUs from DeepSeek, GLM, Qwen, MiniMax, InternVL.
            "deepseek-v4-flash-vision-exp",
            "deepseek/deepseek-v4-flash-vision-exp",
            "office/deepseek/deepseek-v4-flash-vision-exp",
            "glm-4.6v-flash",
            "glm-4v",
            "glm-4-6v-flash",
            "glm-5v-turbo",
            "qwen-vl-max",
            "qwen2-5-vl-72b-instruct",
            "qwen3-vl-235b-a22b",
            "MiniMax-VL-01",
            "internvl2.5-78b",
            // Hosted multimodal families.
            "gemini-2.5-pro",
            "gemini/gemini-2-flash",
            "gpt-5",
            "gpt-4.1-mini",
            "o3",
            "o4-mini",
            "pixtral-12b",
            "llava-1.6-7b",
            "molmo-72b",
        ] {
            assert!(supports_vision(m), "{m}");
        }
    }

    /// Text-only and unknown ids stay false — the placeholder text is a
    /// far better outcome than a 400 from a 5MB base64 payload.
    #[test]
    fn supports_vision_text_only_and_unknown_are_false() {
        for m in [
            "deepseek-v4-flash",
            "glm-4.7-flash",
            "glm-4.7",
            "qwen3-coder-480b-a35b-instruct",
            "qwen3-coder",
            "MiniMax-M2.5",
            "minimax/MiniMax-M2.5",
            "text-embedding-3-large",
            "unknown-model",
            "",
        ] {
            assert!(!supports_vision(m), "{m}");
        }
    }

    #[test]
    fn supports_thinking_and_effort_routed_ids() {
        assert!(supports_thinking("anthropic/claude-opus-5-5"));
        assert!(supports_thinking("office/anthropic/claude-haiku-5-5"));
        assert!(supports_thinking("Anthropic/Claude-Sonnet-5"));
        assert!(supports_thinking("anthropic/claude-opus-4-5"));
        assert!(!supports_thinking("openai/unknown-model"));
        assert!(!supports_thinking("anthropic/claude-3-5-sonnet"));
        assert!(uses_effort("office/anthropic/claude-opus-5-5"));
        assert!(!uses_effort("anthropic/claude-opus-4-5"));
        assert_eq!(
            wire("anthropic/claude-opus-4-6", ThinkingLevel::Xhigh),
            ThinkingWire::Effort { effort: "high", clamped: true }
        );
        assert_eq!(wire("anthropic/claude-opus-4-5", ThinkingLevel::Medium), ThinkingWire::Budget(8192));
        assert_eq!(wire("openai/unknown-model", ThinkingLevel::High), ThinkingWire::Unsupported);
    }

    #[test]
    fn thinking_level_lowercase_roundtrip() {
        // settings.toml serialises as lowercase — any casing change
        // would silently break existing user files. Assert both the
        // exact string and roundtrip integrity.
        for lvl in ThinkingLevel::all() {
            let s = serde_json::to_string(lvl).unwrap();
            let parsed: ThinkingLevel = serde_json::from_str(&s).unwrap();
            assert_eq!(*lvl, parsed);
            assert!(
                s.chars().all(|c| !c.is_ascii_uppercase()),
                "expected lowercase serialisation, got {s}"
            );
        }
    }
}
