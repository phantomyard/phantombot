//! Synthetic outbound fixture for the existing TypeScript receiver. This never
//! reads installed identities, config, stores, or the network.
use nostr::{Keys, SecretKey};
use phantomyard_engine::channels::phantomchat::{crypto::*, media};
use serde_json::{json, Value};

fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let f: Value = serde_json::from_str(include_str!(
        "../../chat-protocol/tests/fixtures/phantomchat-ts.json"
    ))?;
    let sender = Keys::new(SecretKey::from_hex(f["senderSk"].as_str().unwrap())?);
    let recipient = Keys::new(SecretKey::from_hex(f["recipientSk"].as_str().unwrap())?);
    let now = f["nowMs"].as_u64().unwrap();
    let content = f["plaintext"].as_str().unwrap();
    let (nip17, rumor) = wrap_nip17(
        &sender,
        &recipient.public_key(),
        content,
        vec![vec!["caps".into(), "test".into()]],
        now,
    )?;
    let group = wrap_group(
        &sender,
        &[recipient.public_key()],
        content,
        "test-group",
        now,
    )?;
    let context = V2Context::new(sender);
    let (v2, v2_rumor) = context.wrap(
        &recipient.public_key(),
        content,
        Some((&"a".repeat(64), "wss://example.test")),
        now,
    )?;
    let retried = context.rewrap(&recipient.public_key(), &v2_rumor, now + 1000)?;
    let file = media::encrypt_file(&[0, 1, 2, 255, 128, 0])?;
    println!(
        "{}",
        json!({
            "nip17": nip17, "nip17RumorId": rumor.id, "group": group.wraps,
            "groupRumorId": group.rumor.id, "v2": v2, "v2Retry": retried,
            "v2RumorId": v2_rumor.id, "file": {
                "ciphertext": file.ciphertext, "key": file.key, "iv": file.iv,
                "sha256": file.sha256_hex,
            }
        })
    );
    Ok(())
}
