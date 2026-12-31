//! Setting up a direct connection: the signals two sides exchange, and the
//! advert that says a phantom accepts one. Signals have their own ephemeral
//! kind, so relays do not keep them and the chat subscription never sees them.
use nostr::{nips::nip44, Event, EventBuilder, Keys, Kind, PublicKey, Tag, Timestamp};
use serde::{Deserialize, Serialize};

/// `NOSTR_KIND_P2P_SIGNAL`.
pub const SIGNAL_KIND: u16 = 21050;
/// NIP-78 app data, replaced by the next advert.
pub const CAPABILITY_KIND: u16 = 30078;
pub const CAPABILITY_D_TAG: &str = "phantomchat-p2p";

/// `SignalMessage`, as the PhantomChat app reads and writes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Signal {
    Offer {
        sdp: String,
    },
    Answer {
        sdp: String,
    },
    #[serde(rename_all = "camelCase")]
    Candidate {
        candidate: String,
        sdp_mid: Option<String>,
        #[serde(rename = "sdpMLineIndex")]
        sdp_m_line_index: Option<u16>,
    },
    Bye,
    /// "You offer": sent by the side that never offers itself.
    Hello,
}

/// `encodeSignal`.
pub fn encode_signal(
    keys: &Keys,
    recipient: &PublicKey,
    signal: &Signal,
    now: Timestamp,
) -> Option<Event> {
    let plaintext = serde_json::to_string(signal).ok()?;
    let version = nip44::Version::V2;
    let content = nip44::encrypt(keys.secret_key(), recipient, plaintext, version).ok()?;
    EventBuilder::new(Kind::from(SIGNAL_KIND), content)
        .tag(Tag::public_key(*recipient))
        // A nudge to our own key is a no-op, not an error.
        .allow_self_tagging()
        .custom_created_at(now)
        .sign_with_keys(keys)
        .ok()
}

/// `decodeSignal`: `None` for anything that is not a signal to us.
pub fn decode_signal(keys: &Keys, event: &Event) -> Option<Signal> {
    if event.kind != Kind::from(SIGNAL_KIND) {
        return None;
    }
    let plaintext = nip44::decrypt(keys.secret_key(), &event.pubkey, &event.content).ok()?;
    serde_json::from_str(&plaintext).ok()
}

/// `buildCapabilityEvent`. Plaintext on purpose: a contact reads it before the
/// two share any encrypted channel.
pub fn capability_event(keys: &Keys, now: Timestamp) -> Option<Event> {
    EventBuilder::new(Kind::from(CAPABILITY_KIND), r#"{"webrtc":true}"#)
        .tag(Tag::identifier(CAPABILITY_D_TAG))
        .custom_created_at(now)
        .sign_with_keys(keys)
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_arch = "wasm32")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn a_signal_carries_the_callers_time_and_opens_only_for_its_reader() {
        let [a, b, eve] = std::array::from_fn(|_| Keys::generate());
        let sent = Signal::Offer { sdp: "v=0".into() };
        let now = Timestamp::from(1_797_863_000);
        let event = encode_signal(&a, &b.public_key(), &sent, now).unwrap();
        event.verify().unwrap();
        assert_eq!(event.created_at, now);
        assert_eq!(decode_signal(&b, &event), Some(sent));
        assert_eq!(decode_signal(&eve, &event), None);
        assert_eq!(capability_event(&a, now).unwrap().created_at, now);
    }
}
