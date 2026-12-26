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

pub mod actions;
pub mod app;
pub mod app_channels;
pub mod app_commands;
pub mod app_dispatch;
pub mod app_effects;
pub mod app_flow;
pub mod app_host;
pub mod app_keys;
pub mod app_mcp;
pub mod app_questions;
pub mod app_render;
pub mod app_scene;
pub mod app_settings;
pub mod app_shell;
pub mod ask;
pub mod autostart_row;
pub mod boot;
pub mod brain_flow;
pub mod brain_onboarding;
pub mod brain_row;
pub mod brain_test;
pub mod canvas;
pub mod channels_flow;
pub mod channels_row;
pub mod chat;
pub mod chat_session;
pub mod choose;
pub mod chrome;
pub mod configure;
pub mod confirm;
pub mod create_persona;
pub mod create_persona_routes;
pub mod dashboard;
pub mod decision_model_flow;
pub mod decision_model_row;
pub mod doctor;
pub mod doctor_report;
pub mod driver;
pub mod driver_host;
pub mod editor_buffer;
pub mod engine_host;
pub mod entry;
pub mod file_editor;
pub mod frame;
pub mod gate;
pub mod image_drop;
pub mod keypress;
pub mod keys;
pub mod keys_row;
pub mod layout;
pub mod log_buffer;
pub mod log_sources;
pub mod log_viewport;
pub mod markdown;
pub mod mcp;
pub mod mcp_flow;
pub mod mcp_row;
pub mod memory_flow;
pub mod memory_row;
pub mod mount;
pub mod multi_choose;
pub mod new_persona;
pub mod paint;
pub mod persona_import;
pub mod persona_routes;
pub mod prompt_box;
pub mod prompts;
pub mod question_queue;
pub mod reembed;
pub mod repl;
pub mod scroll;
pub mod search_list;
pub mod slash;
pub mod snapshot;
pub mod stable_input;
pub mod standalone;
pub mod start;
pub mod status;
pub mod stdin;
pub mod system;
pub mod terminal;
pub mod terminal_port;
pub mod text_input;
pub mod theme;
pub mod transcript;
pub mod transcript_store;
pub mod turn_runner;
pub mod turn_worker;
pub mod voice_flow;
pub mod voice_row;
pub mod wizard;
