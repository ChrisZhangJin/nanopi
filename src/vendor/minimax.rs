//! MiniMax vendor — dual transport with model-specific Messages controls.

use super::Vendor;
use crate::agent::thinking::ThinkingLevel;
use crate::provider::ApiKind;
use serde_json::{json, Value};

#[derive(Debug)]
pub struct MinimaxVendor;

impl Vendor for MinimaxVendor {
    fn id(&self) -> &'static str {
        "minimax"
    }
    fn transport(&self) -> ApiKind {
        ApiKind::Anthropic
    }
    /// Both surfaces on both hosts: `/anthropic/v1/messages` and
    /// `/v1/chat/completions`. `transport()` above names only the
    /// DEFAULT (what `default_base_url` points at) — a `base_url`
    /// ending in `/v1` is the OpenAI surface and is equally valid.
    fn dual_surface(&self) -> bool {
        true
    }
    /// MiniMax answers on two hosts — the older `api.minimax.chat` and
    /// the current `api.minimaxi.com` (the one behind the
    /// `platform.minimaxi.com` console). Both still serve
    /// `/anthropic/v1/messages`; we default to the current one. An
    /// explicit `base_url` for either host keeps working, since
    /// `pick_vendor` sniffs on the substring "minimax".
    fn default_base_url(&self) -> Option<&'static str> {
        Some("https://api.minimaxi.com/anthropic")
    }
    fn anthropic_max_tokens(&self, model: &str) -> Option<u32> {
        // The Messages spec recommends 128K and accepts up to 512K for
        // these two models. Use 32K to give thinking and output room
        // without adopting the much larger service recommendation.
        // https://platform.minimax.io/docs/api-reference/text-chat-anthropic
        (model.eq_ignore_ascii_case("MiniMax-M3")
            || model.eq_ignore_ascii_case("MiniMax-M3.1-Flash"))
        .then_some(32_768)
    }
    fn write_anthropic_thinking(&self, body: &mut Value, level: ThinkingLevel, model: &str) {
        if self.anthropic_max_tokens(model).is_some() {
            body["thinking"] = json!({"type": "adaptive"});
            // M3 only has an on/off control; Flash also accepts depth.
            if model.eq_ignore_ascii_case("MiniMax-M3.1-Flash") {
                body["output_config"] = json!({"effort": level.effort()});
            }
        } else {
            self.write_thinking(body, level, model);
        }
    }
    fn supports_thinking(&self, model: &str) -> bool {
        let m = model.to_ascii_lowercase();
        m.starts_with("minimax-m")
    }
    fn write_thinking(&self, body: &mut Value, level: ThinkingLevel, _model: &str) {
        let budget = level.budget_tokens();
        body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
    }
}
