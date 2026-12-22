//! Colours shared across the TUI and the markdown renderer.

use ratatui::style::Color;

/// Section / success green (256-colour index 108): headings, "ok" lines and
/// the success outcome. The one place the index is spelled out.
pub const SECTION: Color = Color::Indexed(108);
