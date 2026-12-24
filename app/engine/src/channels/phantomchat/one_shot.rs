//! `defaultPhantomchatOneShotSend` (src/channels/phantomchat/oneShotSend.ts):
//! one out-of-loop DM — wrap (pc-v2), publish through a throwaway outbound
//! pool, let every relay finish (`flush`), tear the pool down.
//!
//! Like TS `publishWrap`, a publish no relay accepted is logged, not thrown:
//! only a bad key/recipient/relay list or a pool failure is an `Err`.

use nostr::{Keys, PublicKey, SecretKey};
use serde_json::json;

use super::crypto::V2Context;
use super::relay_pool::{OutboundRelayPool, ReadbackTiming};
use crate::lifecycle_broadcast::PhantomchatOneShotSend;
use crate::log::{self, Level};

pub struct RelayOneShotSend;

impl PhantomchatOneShotSend for RelayOneShotSend {
    fn send(
        &self,
        secret_key: &[u8],
        relays: &[String],
        recipient_hex: &str,
        text: &str,
    ) -> Result<(), String> {
        let keys = Keys::new(SecretKey::from_slice(secret_key).map_err(|e| e.to_string())?);
        let recipient = PublicKey::from_hex(recipient_hex).map_err(|e| e.to_string())?;
        let (event, _rumor) = V2Context::new(keys.clone())
            .wrap(&recipient, text, None, crate::js::now_ms() as u64)
            .map_err(|e| e.to_string())?;
        let event_id = event.id.to_hex();
        crate::telegram_send::ensure_crypto_provider();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(async {
            let mut pool = OutboundRelayPool::new(relays.to_vec(), keys, ReadbackTiming::default())
                .map_err(|e| format!("{e:?}"))?;
            let result = async {
                let accepted = pool.publish(event).await.map_err(|e| format!("{e:?}"))?;
                // publish returns on the FIRST accept; let the other relays
                // finish so the one-shot keeps its redundant copies.
                let reports = pool.flush().await.map_err(|e| format!("{e:?}"))?;
                let any_accept = accepted || reports.iter().any(|r| !r.accepted.is_empty());
                if !any_accept {
                    log::emit(
                        Level::Warn,
                        "phantomchat: publish failed on all relays",
                        &[
                            ("relays", json!(relays.len())),
                            ("eventId", json!(event_id)),
                        ],
                    );
                }
                Ok::<(), String>(())
            }
            .await;
            pool.close().await;
            result
        })
    }
}

/// The one-shot transport the PhantomChat post-restart notice publishes
/// through (`transport.sendMessage` in `src/channels/phantomchat/transport.ts`):
/// wrap V2 to the recipient hex and publish through a throwaway outbound pool,
/// drained before returning. Call it from a blocking thread — it drives its own
/// runtime, which panics inside an async task.
pub struct OneShotNotifyTransport {
    pub keys: Keys,
    pub relays: Vec<String>,
}

impl crate::update::PhantomchatNotifyTransport for OneShotNotifyTransport {
    fn send_message(&self, conversation_id: &str, text: &str) -> Result<(), String> {
        let secret_key = self.keys.secret_key().to_secret_bytes();
        RelayOneShotSend.send(&secret_key, &self.relays, conversation_id, text)
    }
}

/// `transport.sendGroupMessage` + `flush` for a one-shot sender: one plain group
/// message, wrapped per member plus ourselves. Like TS, a wrap no relay accepted
/// is logged, not an error, and the delivery retry ladder (cancelled by the
/// one-shot's close) never runs.
pub async fn send_group_message(
    keys: &Keys,
    relays: &[String],
    group_id: &str,
    members: &[String],
    text: &str,
) -> Result<(), String> {
    let mut others: Vec<PublicKey> = Vec::new();
    for member in members {
        let member = PublicKey::from_hex(member).map_err(|e| e.to_string())?;
        if member != keys.public_key() && !others.contains(&member) {
            others.push(member);
        }
    }
    if others.is_empty() {
        return Ok(());
    }
    let now = crate::js::now_ms() as u64;
    let payload = json!({
        "content": text,
        "type": "text",
        "id": format!("grp-{now}-{:06x}", rand::random::<u32>() & 0x00ff_ffff),
        "timestamp": now,
    });
    let group = super::crypto::wrap_group(keys, &others, payload.to_string(), group_id, now)
        .map_err(|e| e.to_string())?;
    let mut pool = OutboundRelayPool::new(relays.to_vec(), keys.clone(), ReadbackTiming::default())
        .map_err(|e| format!("{e:?}"))?;
    let mut sent = Ok(());
    // Small batches: the pool bounds its in-flight publishes.
    for batch in group.wraps.chunks(16) {
        for event in batch {
            match pool.publish(event.clone()).await {
                Ok(true) => {}
                Ok(false) => log::emit(
                    Level::Warn,
                    "phantomchat: publish failed on all relays",
                    &[
                        ("relays", json!(relays.len())),
                        ("eventId", json!(event.id.to_hex())),
                    ],
                ),
                Err(e) => sent = Err(format!("{e:?}")),
            }
        }
        if let Err(e) = pool.flush().await {
            sent = Err(format!("{e:?}"));
        }
    }
    pool.close().await;
    sent
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_inputs_fail_before_any_socket() {
        let keys = Keys::generate();
        let sk = keys.secret_key().to_secret_bytes();
        let s = RelayOneShotSend;
        assert!(s
            .send(&[1, 2, 3], &[], &keys.public_key().to_hex(), "x")
            .is_err());
        assert!(s.send(&sk, &[], "not-hex", "x").is_err());
        assert!(s
            .send(&sk, &["not a url".into()], &keys.public_key().to_hex(), "x")
            .is_err());
    }

    #[test]
    fn the_notify_transport_sends_through_the_one_shot_sender() {
        use crate::update::PhantomchatNotifyTransport;
        let keys = Keys::generate();
        let transport = OneShotNotifyTransport {
            keys,
            relays: Vec::new(),
        };
        assert!(transport.send_message("not-hex", "x").is_err());
        assert!(transport.send_message(&"ab".repeat(32), "hello").is_ok());
    }

    #[test]
    fn no_relays_logs_and_resolves_like_publish_wrap() {
        let keys = Keys::generate();
        let sk = keys.secret_key().to_secret_bytes();
        assert!(RelayOneShotSend
            .send(&sk, &[], &keys.public_key().to_hex(), "x")
            .is_ok());
    }
}
