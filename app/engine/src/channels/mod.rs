//! Native channel implementations and shared channel helpers.
//! These are built alongside the live TypeScript engine until R9.

pub mod activity;
pub mod backlog;
pub mod blossom_servers;
pub mod commands;
pub mod file_encrypt;
pub mod group_context;
pub mod group_state;
pub mod indicator;
pub mod live_reply;
pub mod media_caption_coalescer;
pub mod message_delete;
pub mod ogg_opus;
pub mod openui;
pub mod phantomchat;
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
pub mod vault_secret;
pub mod voice_turn;
