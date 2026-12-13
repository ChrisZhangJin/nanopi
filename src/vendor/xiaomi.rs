//! Xiaomi (xiaomimimo) vendor — OpenAI transport, default reasoning_effort.
//!
//! MiMo exposes both protocols on the same hosts, split by path:
//! `…/v1` (OpenAI-compat) and `…/anthropic` (Anthropic-native, used by
//! Token Plan for Claude Code). `transport()` names the primary; the
//! trait's `transport_for()` switches on a `/anthropic` base_url.

use super::Vendor;
use crate::provider::ApiKind;

#[derive(Debug)]
pub struct XiaomiVendor;

impl Vendor for XiaomiVendor {
    fn id(&self) -> &'static str {
        "xiaomi"
    }
    fn transport(&self) -> ApiKind {
        ApiKind::Openai
    }
    /// `…/v1` and `…/anthropic` on the same hosts — see the module
    /// docs above.
    fn dual_surface(&self) -> bool {
        true
    }
    fn anthropic_max_tokens(&self, model: &str) -> Option<u32> {
        // Xiaomi's Messages API documents a 131,072-token ceiling for
        // this model. Request 32K to leave room for thinking and output
        // without routinely allowing generation up to the model limit.
        // https://mimo.mi.com/docs/api/chat/anthropic-api-post
        model
            .eq_ignore_ascii_case("mimo-v2.6-flash")
            .then_some(32_768)
    }
    fn supports_thinking(&self, model: &str) -> bool {
        let m = model.to_ascii_lowercase();
        m.contains("mimo") || m.contains("thinking")
    }
}
