//! PhantomChat wire protocol. Storage and channel orchestration are separate
//! from these pure protocol operations; importing this module opens no store.
pub mod crypto;
pub mod group_control;
pub mod ingress;
pub mod media;
pub mod relay_catchup;
pub mod relay_health;
pub mod relay_pool;
pub mod relay_reader;
pub mod relay_session;
pub mod transport;

#[cfg(test)]
mod tests;

use std::path::Path;

use nostr::{Filter, Keys, Kind, PublicKey, SecretKey, Timestamp};
use serde_json::Value;

pub(crate) fn load_channel_config(persona_dir: &Path) -> Option<Value> {
    let bytes = std::fs::read(persona_dir.join("phantomchat.json")).ok()?;
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .filter(Value::is_object)
}

pub(crate) fn channel_keys(persona_dir: &Path, channel: &Value) -> Option<Keys> {
    let secret = crate::vault::identity::read_secret(persona_dir)
        .and_then(|key| SecretKey::from_slice(&key).ok())
        .or_else(|| SecretKey::parse(channel.get("nsec")?.as_str()?.trim()).ok())?;
    Some(Keys::new(secret))
}

pub(crate) fn channel_relays(channel: &Value) -> Vec<String> {
    let mut relays: Vec<String> = channel["relays"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
        .collect();
    if relays.is_empty() {
        relays = [
            "wss://relay.damus.io",
            "wss://nos.lol",
            "wss://relay.primal.net",
            "wss://nostr.mom",
            "wss://nostr.data.haus",
        ]
        .map(str::to_owned)
        .to_vec();
    }
    relays
}

fn inbox_filter(recipient: PublicKey, since_seconds: u64) -> Filter {
    Filter::new()
        .kinds([Kind::GiftWrap, Kind::Reaction, Kind::EventDeletion])
        .pubkey(recipient)
        .since(Timestamp::from(since_seconds))
}
