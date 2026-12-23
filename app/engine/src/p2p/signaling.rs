//! The WebRTC handshake over Nostr, and the advert that says this persona
//! accepts one (`src/p2p/signaling.ts`, `src/p2p/capability.ts`).
//!
//! Signals use their own ephemeral kind, so the chat subscription never sees
//! them and relays do not keep them. They are NIP-44 encrypted, and signed with
//! the persona's real key because the reader needs it to decrypt.

use std::collections::HashSet;
use std::time::Duration;

use nostr::{nips::nip44, Event, EventBuilder, Filter, Keys, Kind, PublicKey, Tag, Timestamp};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::channels::phantomchat::relay_reader::{ReaderTiming, RelayReader, Subscription};
use crate::channels::phantomchat::relay_session::{Error, Incoming, RelaySession};
use crate::log;

/// `NOSTR_KIND_P2P_SIGNAL`.
pub const SIGNAL_KIND: u16 = 21050;
/// `SIGNAL_SINCE_WINDOW_SEC`: a relay may briefly hold even an ephemeral event.
const SIGNAL_SINCE_WINDOW_SEC: u64 = 30;
/// NIP-78 app data, replaced by the next advert.
pub const CAPABILITY_KIND: u16 = 30078;
pub const CAPABILITY_D_TAG: &str = "phantomchat-p2p";

const MAX_SEEN: usize = 4096;
/// A handshake is a burst of signals; between bursts no socket is kept.
const SENDER_IDLE: Duration = Duration::from_secs(20);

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
pub fn encode_signal(keys: &Keys, recipient: &PublicKey, signal: &Signal) -> Option<Event> {
    let plaintext = serde_json::to_string(signal).ok()?;
    let version = nip44::Version::V2;
    let content = nip44::encrypt(keys.secret_key(), recipient, plaintext, version).ok()?;
    EventBuilder::new(Kind::from(SIGNAL_KIND), content)
        .tag(Tag::public_key(*recipient))
        // A nudge to our own key is a no-op, not an error.
        .allow_self_tagging()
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
pub fn capability_event(keys: &Keys) -> Option<Event> {
    EventBuilder::new(Kind::from(CAPABILITY_KIND), r#"{"webrtc":true}"#)
        .tag(Tag::identifier(CAPABILITY_D_TAG))
        .sign_with_keys(keys)
        .ok()
}

/// `NostrSignaling`: reads signals to us from every relay, and publishes ours to
/// every relay. Dropping it closes the sockets.
pub struct Signaling {
    keys: Keys,
    reader: RelayReader,
    seen: HashSet<nostr::EventId>,
    outboxes: Vec<UnboundedSender<Event>>,
    _senders: JoinSet<()>,
}

impl Signaling {
    pub fn start(keys: Keys, relays: &[String], timing: ReaderTiming) -> Result<Self, Error> {
        let since = Timestamp::now() - SIGNAL_SINCE_WINDOW_SEC;
        let inbox = Subscription {
            id: "p2p".into(),
            filters: vec![Filter::new()
                .kind(Kind::from(SIGNAL_KIND))
                .pubkey(keys.public_key())
                .since(since)],
        };
        let reader = RelayReader::start(relays.to_vec(), keys.clone(), vec![inbox], 64, timing)?;
        let mut senders = JoinSet::new();
        let outboxes = relays
            .iter()
            .map(|relay| {
                let (outbox, events) = unbounded_channel();
                senders.spawn(publish_all(relay.clone(), keys.clone(), events));
                outbox
            })
            .collect();
        Ok(Self {
            keys,
            reader,
            seen: HashSet::new(),
            outboxes,
            _senders: senders,
        })
    }

    pub fn publish(&self, event: Event) {
        for outbox in &self.outboxes {
            let _ = outbox.send(event.clone());
        }
    }

    pub fn send(&self, recipient: &str, signal: &Signal) {
        let recipient = PublicKey::from_hex(recipient).ok();
        if let Some(event) = recipient.and_then(|r| encode_signal(&self.keys, &r, signal)) {
            self.publish(event);
        }
    }

    /// The next signal to us and who sent it, once however many relays carry it.
    pub async fn next(&mut self) -> (String, Signal) {
        loop {
            let notice = match self.reader.next(Duration::from_secs(60)).await {
                Ok(notice) => notice.result,
                Err(Error::Timeout) => continue,
                // No reader is left, so no signal can arrive any more.
                Err(_) => std::future::pending().await,
            };
            let Ok(Incoming::Event { event, .. }) = notice else {
                continue;
            };
            if self.seen.len() >= MAX_SEEN {
                self.seen.clear();
            }
            if !self.seen.insert(event.id) {
                continue;
            }
            if let Some(signal) = decode_signal(&self.keys, &event) {
                return (event.pubkey.to_hex(), signal);
            }
        }
    }
}

/// Publishes to one relay in order, over one socket per burst.
async fn publish_all(relay: String, keys: Keys, mut events: UnboundedReceiver<Event>) {
    let mut session: Option<RelaySession> = None;
    loop {
        let event = match (&session, timeout(SENDER_IDLE, events.recv()).await) {
            (_, Ok(Some(event))) => event,
            (_, Ok(None)) => return,
            (None, Err(_)) => continue,
            (Some(_), Err(_)) => {
                session = None;
                continue;
            }
        };
        // A kept socket may have died since the last signal: try once more on a
        // new one.
        let kept = session.is_some();
        let mut result = publish(&relay, &keys, &mut session, &event).await;
        if kept && matches!(result, Err(Error::Closed | Error::Io | Error::Timeout)) {
            result = publish(&relay, &keys, &mut session, &event).await;
        }
        if let Err(error) = result {
            log::debug(
                "[p2p] relay did not take an event",
                &[
                    ("relay", relay.clone().into()),
                    ("error", format!("{error:?}").into()),
                ],
            );
        }
    }
}

async fn publish(
    relay: &str,
    keys: &Keys,
    session: &mut Option<RelaySession>,
    event: &Event,
) -> Result<(), Error> {
    let mut live = match session.take() {
        Some(live) => live,
        None => RelaySession::connect(relay, keys.clone()).await?,
    };
    let result = live.publish(event).await;
    if matches!(result, Ok(()) | Err(Error::PublishRejected)) {
        *session = Some(live);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    fn candidate(mid: Option<&str>) -> Signal {
        Signal::Candidate {
            candidate: "candidate:1 1 udp 1 127.0.0.1 9 typ host".into(),
            sdp_mid: mid.map(str::to_string),
            sdp_m_line_index: mid.map(|_| 0),
        }
    }

    #[test]
    fn signals_round_trip_between_two_personas_only() {
        let (a, b, eve) = (Keys::generate(), Keys::generate(), Keys::generate());
        for signal in [
            Signal::Offer { sdp: "v=0".into() },
            Signal::Answer { sdp: "v=0".into() },
            candidate(Some("0")),
            Signal::Bye,
            Signal::Hello,
        ] {
            let event = encode_signal(&a, &b.public_key(), &signal).unwrap();
            assert_eq!(event.kind.as_u16(), 21050);
            assert!(!event.content.contains("v=0"));
            assert_eq!(decode_signal(&b, &event), Some(signal));
            assert_eq!(decode_signal(&eve, &event), None);
        }
        let chat = EventBuilder::new(Kind::from(1059), "x")
            .sign_with_keys(&a)
            .unwrap();
        assert_eq!(decode_signal(&b, &chat), None);
    }

    #[test]
    fn signals_have_the_app_json_shape() {
        let text = |signal: &Signal| serde_json::to_string(signal).unwrap();
        assert_eq!(text(&Signal::Hello), r#"{"t":"hello"}"#);
        assert_eq!(
            text(&candidate(None)),
            r#"{"t":"candidate","candidate":"candidate:1 1 udp 1 127.0.0.1 9 typ host","sdpMid":null,"sdpMLineIndex":null}"#
        );
        let parse = |text: &str| serde_json::from_str::<Signal>(text).ok();
        let line = "candidate:1 1 udp 1 127.0.0.1 9 typ host";
        let short = json!({"t": "candidate", "candidate": line}).to_string();
        assert_eq!(parse(&short), Some(candidate(None)));
        let full = json!({"t": "candidate", "candidate": line, "sdpMid": "0",
            "sdpMLineIndex": 0, "usernameFragment": "x"});
        assert_eq!(parse(&full.to_string()), Some(candidate(Some("0"))));
        for bad in [
            r#"{"t":"offer"}"#,
            r#"{"t":"offer","sdp":1}"#,
            r#"{"t":"candidate"}"#,
            r#"{"t":"nope"}"#,
            "null",
            "\"offer\"",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_advert_is_public_signed_and_replaceable() {
        let keys = Keys::generate();
        let event = capability_event(&keys).unwrap();
        event.verify().unwrap();
        assert_eq!(event.kind.as_u16(), 30078);
        assert_eq!(event.pubkey, keys.public_key());
        assert_eq!(event.content, r#"{"webrtc":true}"#);
        let tags = serde_json::to_value(&event.tags).unwrap();
        assert_eq!(tags, json!([["d", "phantomchat-p2p"]]));
    }

    /// A relay that hands every published event to every matching subscriber.
    async fn relay() -> (String, UnboundedReceiver<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (log, frames) = unbounded_channel();
        tokio::spawn(async move {
            let (events, _) = tokio::sync::broadcast::channel::<Value>(64);
            while let Ok((socket, _)) = listener.accept().await {
                let (log, events) = (log.clone(), events.clone());
                tokio::spawn(async move {
                    let mut live = events.subscribe();
                    let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                    let mut reader = String::new();
                    loop {
                        tokio::select! {
                            frame = ws.next() => {
                                let Some(Ok(Message::Text(text))) = frame else { return };
                                let frame: Value = serde_json::from_str(&text).unwrap();
                                let _ = log.send(frame.clone());
                                if frame[0] == "REQ" {
                                    reader = frame[2]["#p"][0].as_str().unwrap().into();
                                } else if frame[0] == "EVENT" {
                                    let ok = json!(["OK", frame[1]["id"], true, ""]);
                                    let _ = events.send(frame[1].clone());
                                    ws.send(Message::Text(ok.to_string().into())).await.unwrap();
                                }
                            }
                            Ok(event) = live.recv() => {
                                if !reader.is_empty() && event["tags"][0][1] == reader.as_str() {
                                    let frame = json!(["EVENT", "p2p", event]).to_string();
                                    // Twice, as two relays would deliver it.
                                    ws.send(Message::Text(frame.clone().into())).await.unwrap();
                                    ws.send(Message::Text(frame.into())).await.unwrap();
                                }
                            }
                        }
                    }
                });
            }
        });
        (url, frames)
    }

    #[tokio::test]
    async fn a_signal_crosses_a_relay_once() {
        let (url, mut frames) = relay().await;
        let (a, b) = (Keys::generate(), Keys::generate());
        let start = |keys: &Keys| {
            Signaling::start(
                keys.clone(),
                std::slice::from_ref(&url),
                ReaderTiming::default(),
            )
            .unwrap()
        };
        let mut reader = start(&b);
        let req = frames.recv().await.unwrap();
        assert_eq!(req[2]["kinds"], json!([21050]));
        assert_eq!(req[2]["#p"], json!([b.public_key().to_hex()]));
        assert!(req[2]["since"].as_u64().unwrap() <= Timestamp::now().as_secs() - 30);

        let writer = start(&a);
        // Neither a stranger's event nor a repeat reaches the node.
        writer.publish(
            EventBuilder::new(Kind::from(SIGNAL_KIND), "garbage")
                .tag(Tag::public_key(b.public_key()))
                .sign_with_keys(&a)
                .unwrap(),
        );
        for signal in [Signal::Hello, candidate(Some("0"))] {
            writer.send(&b.public_key().to_hex(), &signal);
            let got = timeout(Duration::from_secs(10), reader.next())
                .await
                .unwrap();
            assert_eq!(got, (a.public_key().to_hex(), signal));
        }
    }
}
