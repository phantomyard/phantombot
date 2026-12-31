//! The phantom's side of PhantomChat. What goes over the wire is in the shared
//! crate `phantomyard-chat-protocol`; importing this module opens no store.
pub mod blossom_upload;
pub mod control_link;
pub mod group_control;
pub mod group_notice;
pub mod group_requests;
pub mod ingress;
pub mod local_tools;
pub mod media_fetch;
pub mod one_shot;
pub mod own_handoffs;
pub mod persona_store;
#[allow(dead_code)] // called by the R5 daemon phantomchat turn loop
pub mod reactions;
pub mod relay_catchup;
pub mod relay_pool;
pub mod relay_reader;
pub mod relay_session;
pub mod transport;
pub mod working;

// What the chat app has to do the same way is in a crate both use.
pub use phantomyard_chat_protocol::{crypto, envelope, media, relay_health};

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

/// Sibling bots named in `group_bots`: their names join the group address
/// roster and their keys are never answered in a group.
pub(crate) struct GroupRoster {
    pub names: Vec<String>,
    pub siblings: std::collections::HashSet<PublicKey>,
}

/// Parse `group_bots` the way the legacy store does: skip malformed entries and
/// later duplicates of a key already listed.
#[allow(dead_code)] // called by the R5 daemon phantomchat turn loop
pub(crate) fn group_roster(channel: &Value) -> GroupRoster {
    let mut roster = GroupRoster {
        names: Vec::new(),
        siblings: std::collections::HashSet::new(),
    };
    let entries = channel
        .get("group_bots")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    for entry in entries {
        let (Some(name), Some(npub)) = (
            entry.get("name").and_then(Value::as_str),
            entry.get("npub").and_then(Value::as_str),
        ) else {
            continue;
        };
        if name.is_empty() || npub.is_empty() {
            continue;
        }
        let Some(hex) = crate::persona::decode_npub_to_hex(npub) else {
            continue;
        };
        let Ok(key) = PublicKey::from_hex(&hex) else {
            continue;
        };
        if roster.siblings.insert(key) {
            roster.names.push(name.to_owned());
        }
    }
    roster
}

fn inbox_filter(recipient: PublicKey, since_seconds: u64) -> Filter {
    Filter::new()
        .kinds([Kind::GiftWrap, Kind::Reaction, Kind::EventDeletion])
        .pubkey(recipient)
        .since(Timestamp::from(since_seconds))
}
