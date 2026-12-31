//! Input fixtures are recorded from the existing TS engine using synthetic
//! keys 01..20 / 02..21. Never use these keys for an actual identity.
use super::{crypto::*, media};
use nostr::{Event, Keys, SecretKey};
use serde_json::Value;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen_test::wasm_bindgen_test as test;

fn fixture() -> Value {
    serde_json::from_str(include_str!("../tests/fixtures/phantomchat-ts.json")).unwrap()
}
fn keys(f: &Value, name: &str) -> Keys {
    Keys::new(SecretKey::from_hex(f[name].as_str().unwrap()).unwrap())
}
fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}
fn event(f: &Value) -> Event {
    serde_json::from_value(f.clone()).unwrap()
}

#[test]
fn reads_typescript_nip17_recipient_and_self_wraps() {
    let f = fixture();
    for (index, key) in [(0, "recipientSk"), (1, "senderSk")] {
        let rumor = unwrap_nip17(&event(&f["nip17"]["wraps"][index]), &keys(&f, key)).unwrap();
        assert_eq!(rumor.content, f["plaintext"].as_str().unwrap());
        assert_eq!(rumor.id, f["nip17"]["rumorId"].as_str().unwrap());
        assert_eq!(
            rumor.tags.last().unwrap(),
            &build_ms_tag(f["nowMs"].as_u64().unwrap())
        );
    }
}

#[test]
fn reads_typescript_v2_and_preserves_canonical_rumor() {
    let f = fixture();
    let recipient = keys(&f, "recipientSk");
    let sender = keys(&f, "senderSk");
    let context = V2Context::new(recipient);
    let wrapped = event(&f["v2"]["event"]);
    assert!(matches!(
        context.unwrap(&wrapped),
        Err(Error::NoMatchingKey)
    ));
    context.warm(&sender.public_key()).unwrap();
    let rumor = context.unwrap(&wrapped).unwrap();
    assert_eq!(serde_json::to_value(&rumor).unwrap(), f["v2"]["rumor"]);
    assert!(is_v2(&wrapped));
    context.clear();
    assert!(matches!(
        context.unwrap(&wrapped),
        Err(Error::NoMatchingKey)
    ));
}

#[test]
fn native_v2_has_the_same_cross_repo_key_and_rumor_id() {
    let f = fixture();
    let sender = keys(&f, "senderSk");
    let recipient = keys(&f, "recipientSk");
    let context = V2Context::new(sender);
    let (wrapped, rumor) = context
        .wrap(
            &recipient.public_key(),
            f["plaintext"].as_str().unwrap(),
            Some((&"a".repeat(64), "wss://example.test")),
            f["nowMs"].as_u64().unwrap(),
        )
        .unwrap();
    assert_eq!(rumor.id, f["v2"]["rumorId"].as_str().unwrap());
    let raw_key: [u8; 32] = hex(f["symmetricKey"].as_str().unwrap()).try_into().unwrap();
    let decrypted = decrypt_v2(&wrapped.content, &raw_key).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&decrypted).unwrap(),
        f["v2"]["rumor"]
    );
    assert_ne!(wrapped.pubkey.to_hex(), rumor.pubkey);
    let retried = context
        .rewrap(
            &recipient.public_key(),
            &rumor,
            f["nowMs"].as_u64().unwrap() + 1000,
        )
        .unwrap();
    assert_ne!(wrapped.id, retried.id);
    assert_ne!(wrapped.pubkey, retried.pubkey);
    assert_eq!(
        serde_json::from_slice::<Value>(&decrypt_v2(&retried.content, &raw_key).unwrap()).unwrap(),
        f["v2"]["rumor"]
    );
}

#[test]
fn group_members_and_self_read_the_same_rumor_and_retry() {
    let f = fixture();
    let sender = keys(&f, "senderSk");
    let recipient = keys(&f, "recipientSk");
    let group = wrap_group(
        &sender,
        &[recipient.public_key()],
        f["plaintext"].as_str().unwrap(),
        "test-group",
        f["nowMs"].as_u64().unwrap(),
    )
    .unwrap();
    assert_eq!(group.rumor.id, f["group"]["rumorId"].as_str().unwrap());
    for (index, key) in [(0, &recipient), (1, &sender)] {
        let rumor = unwrap_nip17(&group.wraps[index], key).unwrap();
        assert_eq!(rumor.id, group.rumor.id);
        let from_ts = unwrap_nip17(&event(&f["group"]["wraps"][index]), key).unwrap();
        assert_eq!(from_ts.id, rumor.id);
    }
    let (pk, seal) = &group.member_seals[0];
    let retried = create_gift_wrap(seal, pk, f["nowMs"].as_u64().unwrap() + 1000).unwrap();
    assert_ne!(retried.id, group.wraps[0].id);
    assert_eq!(
        unwrap_nip17(&retried, &recipient).unwrap().id,
        group.rumor.id
    );
}

#[test]
fn media_reads_node_and_webcrypto_layout_with_encrypted_content_address() {
    let f = fixture();
    let file = &f["file"];
    let ciphertext = hex(file["ciphertext"].as_str().unwrap());
    let key: [u8; 32] = hex(file["key"].as_str().unwrap()).try_into().unwrap();
    let iv: [u8; 12] = hex(file["iv"].as_str().unwrap()).try_into().unwrap();
    let plaintext = hex(file["plaintext"].as_str().unwrap());
    assert_eq!(
        media::decrypt_file(&ciphertext, &key, &iv, file["sha256"].as_str()).unwrap(),
        plaintext
    );
    assert_eq!(media::encrypt(&plaintext, &key, &iv).unwrap(), ciphertext);
    assert!(matches!(
        media::decrypt_file(&ciphertext, &key, &iv, Some(&"0".repeat(64))),
        Err(Error::ContentHash)
    ));
    assert!(media::decrypt_file(&ciphertext, &[0; 32], &iv, None).is_err());
    let fresh = media::encrypt_file(&plaintext).unwrap();
    assert_eq!(
        media::decrypt_file(
            &fresh.ciphertext,
            &fresh.key,
            &fresh.iv,
            Some(&fresh.sha256_hex)
        )
        .unwrap(),
        plaintext
    );
}

#[test]
fn identity_scoped_cache_and_empty_payloads() {
    let f = fixture();
    let sender = V2Context::new(keys(&f, "senderSk"));
    let recipient = keys(&f, "recipientSk");
    let (wrapped, rumor) = sender
        .wrap(&recipient.public_key(), "", None, 1000)
        .unwrap();
    let receiver = V2Context::new(recipient);
    receiver.warm(&keys(&f, "senderSk").public_key()).unwrap();
    assert_eq!(receiver.unwrap(&wrapped).unwrap().id, rumor.id);
    assert!(matches!(
        V2Context::new(Keys::generate()).unwrap(&wrapped),
        Err(Error::NoMatchingKey)
    ));
    for short in ["", "AAAA", "%%%"] {
        assert!(decrypt_v2(short, &[0; 32]).is_err());
    }
}

#[test]
fn nip17_checks_sender_binding_and_rumor_id_before_returning_plaintext() {
    let f = fixture();
    let sender = keys(&f, "senderSk");
    let recipient = keys(&f, "recipientSk");
    let mut rumor = create_rumor(&sender, "fixture", vec![], 1000).unwrap();
    rumor.id = "0".repeat(64);
    let seal = create_seal(&rumor, &sender, &recipient.public_key(), 1000).unwrap();
    let wrap = create_gift_wrap(&seal, &recipient.public_key(), 1000).unwrap();
    assert!(matches!(
        unwrap_nip17(&wrap, &recipient),
        Err(Error::RumorId)
    ));

    rumor.pubkey = recipient.public_key().to_hex();
    rumor.id = rumor.canonical_id().unwrap();
    let seal = create_seal(&rumor, &sender, &recipient.public_key(), 1000).unwrap();
    let wrap = create_gift_wrap(&seal, &recipient.public_key(), 1000).unwrap();
    assert!(matches!(
        unwrap_nip17(&wrap, &recipient),
        Err(Error::PubkeyBinding)
    ));

    let mut value = serde_json::to_value(wrap).unwrap();
    value["content"] = Value::String("invalid".into());
    assert!(matches!(
        unwrap_nip17(&event(&value), &recipient),
        Err(Error::WrapSignature)
    ));
}

/// Random numbers come from the system or the browser. Without them the same
/// message would look the same twice, or nothing could be sent at all.
#[test]
fn fresh_messages_and_files_open_and_never_look_the_same_twice() {
    let [alice, bob] = std::array::from_fn(|_| Keys::generate());
    let reader = V2Context::new(bob.clone());
    reader.warm(&alice.public_key()).unwrap();
    let writer = V2Context::new(alice.clone());
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..3 {
        let (v2, _) = writer.wrap(&bob.public_key(), "hi", None, 1000).unwrap();
        assert_eq!(reader.unwrap(&v2).unwrap().content, "hi");
        let (legacy, _) = wrap_nip17(&alice, &bob.public_key(), "hi", vec![], 1000).unwrap();
        for (wrap, key) in legacy.iter().zip([&bob, &alice]) {
            assert_eq!(unwrap_nip17(wrap, key).unwrap().content, "hi");
        }
        let file = media::encrypt_file(b"photo").unwrap();
        let address = Some(&*file.sha256_hex);
        let plain = media::decrypt_file(&file.ciphertext, &file.key, &file.iv, address).unwrap();
        assert_eq!(plain, b"photo");
        seen.extend([v2, legacy[0].clone(), legacy[1].clone()].map(|event| event.content));
        seen.extend([file.sha256_hex, format!("{:?}", file.key)]);
    }
    assert_eq!(seen.len(), 15);
}
