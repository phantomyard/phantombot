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
// Reaches the PhantomChat onboarding greeting through the R5 daemon loop.
#[allow(dead_code)]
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

// The R5 native channel daemon (turn loops, recovery replies, the #1075
// shutdown guard). `phantombot run` reaches it through
// `daemon_supervisor::run`; that entry point is R5/R7 run-route work still in
// review, so the daemon has no caller in this build yet.
#[allow(dead_code)]
mod daemon_facts;
#[allow(dead_code)]
mod daemon_interrupt;
mod daemon_lifecycle;
#[allow(dead_code)]
mod daemon_phantomchat;
#[allow(dead_code)]
mod daemon_phantomchat_intake;
#[allow(dead_code)]
mod daemon_phantomchat_live;
#[allow(dead_code)]
mod daemon_plan;
#[allow(dead_code)]
mod daemon_queue;
#[allow(dead_code)]
mod daemon_slash;
#[allow(dead_code)]
pub(crate) mod daemon_supervisor;
#[allow(dead_code)]
mod daemon_telegram;
#[allow(dead_code)]
pub(crate) mod daemon_turn;
#[allow(dead_code)]
mod telegram_admission;
#[allow(dead_code)]
mod telegram_bot;
#[allow(dead_code)]
mod telegram_turn;
pub mod voice_turn;
