//! Channel-neutral helpers shared by the chat surfaces and the ACP server.
//! Ported from `src/channels/core/` (R5/R6).

pub mod activity;
pub mod backlog;
pub mod blossom_servers;
pub mod commands;
pub mod file_encrypt;
pub mod group_context;
pub mod group_state;
pub mod media_caption_coalescer;
pub mod message_delete;
pub mod ogg_opus;
pub mod openui;
pub mod phantomchat_profile;
pub mod prompts;
pub mod reactions;
pub mod relay_envelope;
pub mod relays_source;
pub mod status_probes;
pub mod stream_segmenter;
pub mod telegram_format;
pub mod telegram_parse;
pub mod vault_secret;
