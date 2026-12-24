//! Native channel implementations and shared channel helpers.
//! These are built alongside the live TypeScript engine until R9.

pub mod activity;
pub mod backlog;
pub mod blossom_servers;
pub mod commands;
pub mod file_encrypt;
pub mod group_catchup;
pub mod group_context;
pub mod group_state;
pub mod hosted;
pub mod indicator;
pub mod live_reply;
pub mod media_caption_coalescer;
pub mod message_delete;
pub mod ogg_opus;
pub mod openui;
pub mod phantomchat;
pub mod phantomchat_greet;
pub mod phantomchat_profile;
pub mod prompts;
pub mod reactions;
pub mod relay_envelope;
pub mod relays_source;
pub mod routing;
pub mod status_probes;
pub mod stream_segmenter;
pub mod streaming;
pub mod telegram_format;
pub mod telegram_parse;
pub mod telegram_poll;
pub mod turn_reply;
pub mod turn_workers;
pub mod vault_secret;
pub mod voice_models;

// The native channel daemon; `run_cli` starts it through `daemon_supervisor`.
mod daemon_facts;
mod daemon_interrupt;
mod daemon_lifecycle;
mod daemon_phantomchat;
mod daemon_phantomchat_intake;
mod daemon_phantomchat_live;
mod daemon_plan;
mod daemon_queue;
mod daemon_slash;
mod daemon_startup;
pub(crate) mod daemon_supervisor;
mod daemon_telegram;
pub(crate) mod daemon_turn;
mod telegram_admission;
mod telegram_bot;
mod telegram_turn;
pub mod voice_turn;
