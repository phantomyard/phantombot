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

use nostr::{Filter, Kind, PublicKey, Timestamp};

fn inbox_filter(recipient: PublicKey, since_seconds: u64) -> Filter {
    Filter::new()
        .kinds([Kind::GiftWrap, Kind::Reaction, Kind::EventDeletion])
        .pubkey(recipient)
        .since(Timestamp::from(since_seconds))
}
