//! Run modes: interactive (TUI) and print (-p).

pub mod agent_detail;
pub mod agent_panel;
pub mod model_calls;
pub mod agents_strip;
pub(crate) mod ask_user;
pub(crate) mod backup_import;
pub(crate) mod account_panel;
pub(crate) mod overlay;
pub(crate) mod profile_editor;
pub mod compact_bar;
pub mod brief_watch;
pub mod exit_signal;
mod inline_image;
pub mod print;
pub mod tips;
pub mod tui;
pub(crate) mod worker_pause;
