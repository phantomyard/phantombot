//! PhantomChat wire protocol. Storage and channel orchestration are separate
//! from these pure protocol operations; importing this module opens no store.
pub mod control_link;
pub mod crypto;
pub mod group_control;
pub mod group_requests;
pub mod ingress;
pub mod local_tools;
pub mod media;
pub mod one_shot;
pub mod persona_store;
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

/// `DEFAULT_PHANTOMCHAT_RELAYS` (src/config.ts): the seed when the canonical
/// list was never fetched.
pub const DEFAULT_PHANTOMCHAT_RELAYS: [&str; 5] = [
    "wss://relay.damus.io",
    "wss://nos.lol",
    "wss://relay.primal.net",
    "wss://nostr.mom",
    "wss://nostr.data.haus",
];

pub(crate) fn load_channel_config(persona_dir: &Path) -> Option<Value> {
    read_channel_config(persona_dir).ok().flatten()
}

pub(crate) fn read_channel_config(
    persona_dir: &Path,
) -> Result<Option<Value>, relay_session::Error> {
    use relay_session::Error;

    let bytes = match std::fs::read(persona_dir.join("phantomchat.json")) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Error::Io),
    };
    let config: Value = serde_json::from_slice(&bytes).map_err(|_| Error::InvalidRequest)?;
    if !config.is_object() {
        return Err(Error::InvalidRequest);
    }
    Ok(Some(config))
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
        relays = DEFAULT_PHANTOMCHAT_RELAYS.map(str::to_owned).to_vec();
    }
    relays
}

fn inbox_filter(recipient: PublicKey, since_seconds: u64) -> Filter {
    Filter::new()
        .kinds([Kind::GiftWrap, Kind::Reaction, Kind::EventDeletion])
        .pubkey(recipient)
        .since(Timestamp::from(since_seconds))
}
