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
    fn no_relays_logs_and_resolves_like_publish_wrap() {
        let keys = Keys::generate();
        let sk = keys.secret_key().to_secret_bytes();
        assert!(RelayOneShotSend
            .send(&sk, &[], &keys.public_key().to_hex(), "x")
            .is_ok());
    }
}
