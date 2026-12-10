//! Permission gate — hook enable/disable.
//!
//! PI has no per-tool-call permission popups (see the "No permission
//! popups" line in `packages/coding-agent/README.md`'s Philosophy
//! section). The gate left is project-trust (resolved via `trust.rs`
//! before an agent is built) and hook toggling.
//!
//! See `docs/v0.5-research.md` §4.4 for design.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustLevel {
    /// Project resources loaded unconditionally.
    Trusted,
    /// Project resources skipped (no `.pi/` hooks/skills/etc.).
    Distrusted,
    /// User must be prompted on first encounter.
    Ask,
}

impl Default for TrustLevel {
    fn default() -> Self {
        TrustLevel::Ask
    }
}

/// Centralized decision-making for "should this hook fire?" and "should
/// the user be asked to confirm?". Built once per session.
#[derive(Debug, Clone)]
pub struct PermissionGate {
    pub hooks_enabled: bool,
}

impl PermissionGate {
    pub fn new(hooks_enabled: bool) -> Self {
        Self { hooks_enabled }
    }

    /// Build from CLI args. Hook state comes from `--no-hooks`; project
    /// trust is resolved separately (`trust::check_trust_status`).
    pub fn from_cli(no_hooks: bool, _approve: Option<bool>) -> Self {
        Self::new(!no_hooks)
    }

    /// Decide whether a ToolExecutionStart block decision should be
    /// honored. Always true now that per-call yolo bypass is gone;
    /// `--no-hooks` is the way to opt out of hook enforcement entirely.
    pub fn should_honor_tool_execution_start_block(&self) -> bool {
        true
    }

    /// Should we run any hooks at all?
    pub fn hooks_active(&self) -> bool {
        self.hooks_enabled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_ask_hooks_on() {
        let p = PermissionGate::from_cli(false, None);
        assert!(p.hooks_active());
    }

    #[test]
    fn no_hooks_disables_hooks() {
        let p = PermissionGate::from_cli(true, None);
        assert!(!p.hooks_active());
    }

    #[test]
    fn tool_execution_start_block_always_honored() {
        let p = PermissionGate::from_cli(false, None);
        assert!(p.should_honor_tool_execution_start_block());
    }
}
