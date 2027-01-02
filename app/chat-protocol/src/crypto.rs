//! Port of src/lib/nostrCrypto.ts. NIP-44 and Schnorr are provided by nostr;
//! AES-GCM and HKDF by RustCrypto. No handwritten cryptographic primitives.
//!
//! Time is supplied by the caller so rumor seconds and the ms ordering tag
//! always come from the same clock reading. Keys are never persisted here.
use std::collections::{btree_map::Entry, BTreeMap};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use base64::{
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
    Engine,
};
use hkdf::Hkdf;
use nostr::secp256k1::rand::{rngs::OsRng, CryptoRng, Rng};
use nostr::{nips::nip44, Event, Keys, PublicKey, UnsignedEvent, SECP256K1};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Sha256;
use zeroize::Zeroizing;

use super::media;

/// NIP-16 ephemeral kind for activity updates.
pub const ACTIVITY_KIND: u16 = 20002;

pub type Result<T> = std::result::Result<T, Error>;

/// Fixed errors never include plaintext, keys, or the received payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    WrapSignature,
    SealSignature,
    PubkeyBinding,
    RumorId,
    NoMatchingKey,
    InvalidEvent,
    InvalidKey,
    Encryption,
    Decryption,
    ContentHash,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::WrapSignature => "wrap_sig",
            Self::SealSignature => "seal_sig",
            Self::PubkeyBinding => "pubkey_binding",
            Self::RumorId => "rumor_id",
            Self::NoMatchingKey => "no_matching_key",
            Self::InvalidEvent => "invalid_event",
            Self::InvalidKey => "invalid_key",
            Self::Encryption => "encryption_failed",
            Self::Decryption => "decryption_failed",
            Self::ContentHash => "content_hash_mismatch",
        })
    }
}
impl std::error::Error for Error {}

/// Same member order as TS's createRumor/wrapV2. Hashing uses the NIP-01
/// canonical array, independent of JSON object member order.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Rumor {
    pub kind: u16,
    pub created_at: u64,
    pub tags: Vec<Vec<String>>,
    pub content: String,
    pub pubkey: String,
    pub id: String,
}

impl Rumor {
    pub fn canonical_id(&self) -> Result<String> {
        let canonical = json!([
            0,
            self.pubkey,
            self.created_at,
            self.kind,
            self.tags,
            self.content
        ]);
        let bytes = serde_json::to_vec(&canonical).map_err(|_| Error::InvalidEvent)?;
        Ok(media::sha256_hex(&bytes))
    }

    fn verify_id(&self) -> Result<()> {
        if self.canonical_id()? != self.id {
            return Err(Error::RumorId);
        }
        Ok(())
    }
}

pub fn build_ms_tag(now_ms: u64) -> Vec<String> {
    vec!["ms".into(), (now_ms % 1000).to_string()]
}

pub fn create_rumor(
    keys: &Keys,
    content: impl Into<String>,
    mut tags: Vec<Vec<String>>,
    now_ms: u64,
) -> Result<Rumor> {
    if !tags
        .iter()
        .any(|tag| tag.first().is_some_and(|s| s == "ms"))
    {
        tags.push(build_ms_tag(now_ms));
    }
    let mut rumor = Rumor {
        kind: 14,
        created_at: now_ms / 1000,
        tags,
        content: content.into(),
        pubkey: keys.public_key().to_hex(),
        id: String::new(),
    };
    rumor.id = rumor.canonical_id()?;
    Ok(rumor)
}

fn signed<R: Rng + CryptoRng>(
    random: &mut R,
    keys: &Keys,
    kind: u16,
    content: String,
    tags: Vec<Vec<String>>,
    now_ms: u64,
) -> Result<Event> {
    // Deserialize directly rather than using EventBuilder, which can normalize
    // tags. The protocol keeps tag order and duplicates exactly as supplied.
    let event: UnsignedEvent = serde_json::from_value(json!({
        "pubkey": keys.public_key().to_hex(), "created_at": now_ms / 1000,
        "kind": kind, "tags": tags, "content": content,
    }))
    .map_err(|_| Error::InvalidEvent)?;
    event
        .sign_with_ctx(SECP256K1, random, keys)
        .map_err(|_| Error::InvalidEvent)
}

/// For [`hand_over`] and [`leaving`]: data of one app (NIP-78). It is never published.
pub const HAND_OVER: u16 = 78;

/// The proof that an admin made `to` the admin of a group. A new member needs it: the
/// id of the group names only the first admin. `after` is the id of the proof before it, or
/// empty for the first.
pub fn hand_over<R: Rng + CryptoRng>(
    random: &mut R,
    admin: &Keys,
    group: &str,
    to: &PublicKey,
    after: &str,
    now_ms: u64,
) -> Result<Event> {
    let tags = vec![
        vec!["p".into(), to.to_hex()],
        vec!["after".into(), after.into()],
        vec!["at".into(), now_ms.to_string()],
    ];
    signed(random, admin, HAND_OVER, group.into(), tags, now_ms)
}

/// The proof that somebody left a group, and who is admin after them if they were it. `after`
/// is the last proof they knew: they may not have heard of others, also of those that made
/// them admin.
pub fn leaving<R: Rng + CryptoRng>(
    random: &mut R,
    keys: &Keys,
    group: &str,
    next: &PublicKey,
    after: &str,
    now_ms: u64,
) -> Result<Event> {
    let tags = vec![
        vec!["left".into(), now_ms.to_string()],
        vec!["p".into(), next.to_hex()],
        vec!["after".into(), after.into()],
    ];
    signed(random, keys, HAND_OVER, group.into(), tags, now_ms)
}

/// `sendTyping` / `sendRecording`: who is told, and in which group. Relays pass
/// it on without storing it, so it is signed but not encrypted.
pub fn typing_event(
    keys: &Keys,
    group_id: Option<&str>,
    readers: &[PublicKey],
    marker: &str,
    now_ms: u64,
) -> Result<Event> {
    let tags = reader_tags(group_id, readers);
    signed(&mut OsRng, keys, 20001, marker.into(), tags, now_ms)
}

/// `sendActivity`: the activity bubble's state, readable by one person.
pub fn activity_event(
    keys: &Keys,
    group_id: Option<&str>,
    reader: &PublicKey,
    payload: &str,
    now_ms: u64,
) -> Result<Event> {
    let content = nip44::encrypt(keys.secret_key(), reader, payload, nip44::Version::V2)
        .map_err(|_| Error::Encryption)?;
    signed(
        &mut OsRng,
        keys,
        ACTIVITY_KIND,
        content,
        reader_tags(group_id, &[*reader]),
        now_ms,
    )
}

fn reader_tags(group_id: Option<&str>, readers: &[PublicKey]) -> Vec<Vec<String>> {
    let group = group_id.map(|id| vec!["group".into(), id.into()]);
    let readers = readers.iter().map(|key| vec!["p".into(), key.to_hex()]);
    group.into_iter().chain(readers).collect()
}

/// The permission slip a Blossom server wants with an upload (NIP-24242).
pub fn upload_authorization(
    keys: &Keys,
    sha256_hex: &str,
    valid_secs: u64,
    now_ms: u64,
) -> Result<Event> {
    let expires = (now_ms / 1000 + valid_secs).to_string();
    let tags = [["t", "upload"], ["x", sha256_hex], ["expiration", &expires]];
    let tags = tags.map(|tag| tag.map(str::to_owned).to_vec()).to_vec();
    signed(
        &mut OsRng,
        keys,
        24242,
        "Upload voice note".into(),
        tags,
        now_ms,
    )
}

pub fn create_seal(
    rumor: &Rumor,
    sender: &Keys,
    recipient: &PublicKey,
    now_ms: u64,
) -> Result<Event> {
    seal(&mut OsRng, rumor, sender, recipient, now_ms)
}

fn seal<R: Rng + CryptoRng>(
    random: &mut R,
    rumor: &Rumor,
    sender: &Keys,
    recipient: &PublicKey,
    now_ms: u64,
) -> Result<Event> {
    let plaintext = serde_json::to_string(rumor).map_err(|_| Error::InvalidEvent)?;
    let encrypted = nip44::encrypt_with_rng(
        random,
        sender.secret_key(),
        recipient,
        plaintext,
        nip44::Version::V2,
    )
    .map_err(|_| Error::Encryption)?;
    signed(random, sender, 13, encrypted, vec![], now_ms)
}

pub fn create_gift_wrap(seal: &Event, recipient: &PublicKey, now_ms: u64) -> Result<Event> {
    gift_wraps(&mut OsRng, seal, recipient, &[now_ms]).map(|mut all| all.remove(0))
}

/// The same one with each of these dates. Its key is gone after this.
fn gift_wraps<R: Rng + CryptoRng>(
    random: &mut R,
    seal: &Event,
    recipient: &PublicKey,
    dates_ms: &[u64],
) -> Result<Vec<Event>> {
    let ephemeral = Keys::generate_with_rng(random);
    let plaintext = serde_json::to_string(seal).map_err(|_| Error::InvalidEvent)?;
    let encrypted = nip44::encrypt_with_rng(
        random,
        ephemeral.secret_key(),
        recipient,
        plaintext,
        nip44::Version::V2,
    )
    .map_err(|_| Error::Encryption)?;
    let tags = vec![vec!["p".into(), recipient.to_hex()]];
    let wraps = dates_ms.iter().map(|at| {
        let (content, tags) = (encrypted.clone(), tags.clone());
        signed(random, &ephemeral, 1059, content, tags, *at)
    });
    wraps.collect()
}

/// One reader's envelope around a message, with the caller's random numbers:
/// the same input gives the same envelope. Every attempt to send makes a new one.
pub fn envelope<R: Rng + CryptoRng>(
    random: &mut R,
    rumor: &Rumor,
    sender: &Keys,
    reader: &PublicKey,
    now_ms: u64,
) -> Result<Event> {
    envelopes(random, rumor, sender, reader, &[now_ms]).map(|mut all| all.remove(0))
}

/// One envelope with each of these dates, the first of which is now: only the id and the signature
/// differ. It is for what goes out later and cannot be made again then.
pub fn envelopes<R: Rng + CryptoRng>(
    random: &mut R,
    rumor: &Rumor,
    sender: &Keys,
    reader: &PublicKey,
    dates_ms: &[u64],
) -> Result<Vec<Event>> {
    let seal = seal(random, rumor, sender, reader, dates_ms[0])?;
    gift_wraps(random, &seal, reader, dates_ms)
}

/// Recipient and self wraps share one rumor id for multi-device recovery.
pub fn wrap_nip17(
    sender: &Keys,
    recipient: &PublicKey,
    content: impl Into<String>,
    extra_tags: Vec<Vec<String>>,
    now_ms: u64,
) -> Result<(Vec<Event>, Rumor)> {
    let mut tags = vec![vec!["p".into(), recipient.to_hex()]];
    tags.extend(extra_tags);
    let rumor = create_rumor(sender, content, tags, now_ms)?;
    let mut wraps = Vec::with_capacity(2);
    for pk in [*recipient, sender.public_key()] {
        wraps.push(envelope(&mut OsRng, &rumor, sender, &pk, now_ms)?);
    }
    Ok((wraps, rumor))
}

pub fn unwrap_nip17(event: &Event, recipient: &Keys) -> Result<Rumor> {
    event.verify().map_err(|_| Error::WrapSignature)?;
    let seal_json = nip44::decrypt(recipient.secret_key(), &event.pubkey, &event.content)
        .map_err(|_| Error::Decryption)?;
    let seal: Event = serde_json::from_str(&seal_json).map_err(|_| Error::InvalidEvent)?;
    seal.verify().map_err(|_| Error::SealSignature)?;
    let rumor_json = nip44::decrypt(recipient.secret_key(), &seal.pubkey, &seal.content)
        .map_err(|_| Error::Decryption)?;
    let rumor: Rumor = serde_json::from_str(&rumor_json).map_err(|_| Error::InvalidEvent)?;
    if rumor.pubkey != seal.pubkey.to_hex() {
        return Err(Error::PubkeyBinding);
    }
    rumor.verify_id()?;
    Ok(rumor)
}

/// Keep each recipient's original seal for retries. Re-enveloping a seal makes
/// a fresh outer event, while retaining the original rumor id.
pub struct GroupWrap {
    pub wraps: Vec<Event>,
    pub rumor: Rumor,
    pub member_seals: Vec<(PublicKey, Event)>,
}

pub fn wrap_group(
    sender: &Keys,
    members: &[PublicKey],
    content: impl Into<String>,
    group_id: &str,
    now_ms: u64,
) -> Result<GroupWrap> {
    let mut tags: Vec<Vec<String>> = members
        .iter()
        .map(|pk| vec!["p".into(), pk.to_hex()])
        .collect();
    tags.push(vec!["group".into(), group_id.into()]);
    let rumor = create_rumor(sender, content, tags, now_ms)?;
    let mut wraps = Vec::with_capacity(members.len() + 1);
    let mut member_seals = Vec::with_capacity(members.len());
    for member in members {
        let seal = create_seal(&rumor, sender, member, now_ms)?;
        wraps.push(create_gift_wrap(&seal, member, now_ms)?);
        member_seals.push((*member, seal));
    }
    let self_pk = sender.public_key();
    wraps.push(envelope(&mut OsRng, &rumor, sender, &self_pk, now_ms)?);
    Ok(GroupWrap {
        wraps,
        rumor,
        member_seals,
    })
}

/// Mirrors TS's shared_secret_x + HKDF-SHA256(info="pc-v2"). Using
/// secp256k1::SharedSecret::new would hash the point and change every key.
fn derive_v2_key(local: &Keys, peer: &PublicKey) -> Result<[u8; 32]> {
    let shared_x = nostr::util::generate_shared_key(local.secret_key(), peer)
        .map_err(|_| Error::InvalidKey)?;
    let mut key = [0; 32];
    Hkdf::<Sha256>::new(None, &shared_x)
        .expand(b"pc-v2", &mut key)
        .map_err(|_| Error::InvalidKey)?;
    Ok(key)
}

/// Context is identity-scoped. Replacing it on logout drops the entire peer
/// cache; a key from another persona can never participate in unwrap. Clones
/// share the cache, so a peer one of them wrote to can be read by the others.
#[derive(Clone)]
pub struct V2Context {
    local: Keys,
    peers: Arc<Mutex<PeerKeys>>,
}
type PeerKeys = BTreeMap<String, Zeroizing<[u8; 32]>>;

impl V2Context {
    pub fn new(local: Keys) -> Self {
        Self {
            local,
            peers: Arc::default(),
        }
    }
    pub fn keys(&self) -> &Keys {
        &self.local
    }
    fn peers(&self) -> MutexGuard<'_, PeerKeys> {
        self.peers.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub fn warm(&self, peer: &PublicKey) -> Result<()> {
        if let Entry::Vacant(unknown) = self.peers().entry(peer.to_hex()) {
            unknown.insert(Zeroizing::new(derive_v2_key(&self.local, peer)?));
        }
        Ok(())
    }
    pub fn clear(&self) {
        self.peers().clear();
    }
    pub fn wrap(
        &self,
        recipient: &PublicKey,
        content: impl Into<String>,
        reply_to: Option<(&str, &str)>,
        now_ms: u64,
    ) -> Result<(Event, Rumor)> {
        let mut tags = vec![
            vec!["p".into(), recipient.to_hex()],
            vec!["v".into(), "pc-v2".into()],
            build_ms_tag(now_ms),
        ];
        if let Some((id, relay)) = reply_to {
            tags.push(vec!["e".into(), id.into(), relay.into(), "reply".into()]);
        }
        let rumor = create_rumor(&self.local, content, tags, now_ms)?;
        let event = self.rewrap(recipient, &rumor, now_ms)?;
        Ok((event, rumor))
    }
    pub fn rewrap(&self, recipient: &PublicKey, rumor: &Rumor, now_ms: u64) -> Result<Event> {
        self.warm(recipient)?;
        let peers = self.peers();
        let key = peers.get(&recipient.to_hex()).ok_or(Error::InvalidKey)?;
        let plaintext = serde_json::to_vec(rumor).map_err(|_| Error::InvalidEvent)?;
        let encrypted = encrypt_v2(&plaintext, key)?;
        signed(
            &mut OsRng,
            &Keys::generate(),
            1059,
            encrypted,
            rumor.tags.clone(),
            now_ms,
        )
    }
    pub fn unwrap(&self, event: &Event) -> Result<Rumor> {
        event.verify().map_err(|_| Error::WrapSignature)?;
        for (peer, key) in self.peers().iter() {
            if let Ok(plaintext) = decrypt_v2(&event.content, key) {
                let rumor: Rumor =
                    serde_json::from_slice(&plaintext).map_err(|_| Error::InvalidEvent)?;
                if rumor.pubkey != *peer && rumor.pubkey != self.local.public_key().to_hex() {
                    return Err(Error::PubkeyBinding);
                }
                rumor.verify_id()?;
                return Ok(rumor);
            }
        }
        Err(Error::NoMatchingKey)
    }
}

pub fn is_v2(event: &Event) -> bool {
    event.tags.iter().any(|tag| {
        let t = tag.as_slice();
        t.first().is_some_and(|s| s == "v") && t.get(1).is_some_and(|s| s == "pc-v2")
    })
}

pub fn encrypt_v2(plaintext: &[u8], key: &[u8; 32]) -> Result<String> {
    use rand::RngCore;
    let mut iv = [0; 12];
    rand::rng().fill_bytes(&mut iv);
    let mut payload = iv.to_vec();
    payload.extend(media::encrypt(plaintext, key, &iv)?);
    Ok(URL_SAFE_NO_PAD.encode(payload))
}

pub fn decrypt_v2(payload: &str, key: &[u8; 32]) -> Result<Vec<u8>> {
    // TS accepts standard and URL-safe alphabets, with or without padding.
    let normalized = payload.replace('+', "-").replace('/', "_");
    let bytes = URL_SAFE_NO_PAD
        .decode(normalized.trim_end_matches('='))
        .or_else(|_| URL_SAFE.decode(&normalized))
        .map_err(|_| Error::Decryption)?;
    if bytes.len() < 28 {
        return Err(Error::Decryption);
    }
    let iv: &[u8; 12] = bytes[..12].try_into().map_err(|_| Error::Decryption)?;
    media::decrypt_file(&bytes[12..], key, iv, None)
}
