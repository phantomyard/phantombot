//! R8 — the TUI in Rust.
//!
//! Same screens, keys and flows as the Ink TUI (`src/tui/`), checked against
//! the frames recorded from it in `app/tui-frames/` (R8a). The frames are the
//! contract: each screen renders the same text at the same size (100x40),
//! with the same keys and flows reaching it.
//!
//! Layout is done with the small Ink/Yoga arithmetic in [`layout`]: no layout
//! engine, no GUI crates, no terminal library — the engine stays lean and the
//! frames stay reproducible.

pub mod ask;
pub mod brain_flow;
pub mod brain_onboarding;
pub mod brain_test;
pub mod canvas;
pub mod chat;
pub mod choose;
pub mod configure;
pub mod confirm;
pub mod create_persona;
pub mod dashboard;
pub mod decision_model_flow;
pub mod doctor;
pub mod editor_buffer;
pub mod file_editor;
pub mod frame;
pub mod keys;
pub mod layout;
pub mod log_buffer;
pub mod log_viewport;
pub mod mcp;
pub mod mcp_flow;
pub mod multi_choose;
pub mod new_persona;
pub mod reembed;
pub mod search_list;
pub mod slash;
pub mod system;
pub mod system_snapshot;
pub mod theme;
pub mod transcript_store;
pub mod turn_runner;
pub mod wizard;
