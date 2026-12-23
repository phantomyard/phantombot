//! The short-lived relay session `phantombot device` and `phantombot group`
//! open as the persona: the inbox subscription and the wrap/unwrap half shared
//! by src/channels/phantomchat/localTools.ts and groupRequests.ts, plus the
//! identity gate both CLI commands start with (src/cli/device.ts).
//!
//! Control rumors go to the other party only: the protocol forbids a self copy.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::Duration;

use nostr::{EventId, Filter, Keys, Kind, PublicKey, Timestamp};
use tokio::time::Instant;

use super::crypto::{self, Rumor, V2Context};
use super::relay_pool::{OutboundRelayPool, ReadbackTiming};
use super::relay_reader::{ReaderTiming, RelayReader, Subscription};
use super::relay_session::{Error, Incoming};
use crate::config::Config;

pub const CONTROL_TAG: [&str; 2] = ["control", "true"];

const INBOX: &str = "control";
/// NIP-59 lets a wrap's `created_at` sit up to two days in the past, so the
/// relay filter is wide and callers check the rumor's own time instead.
const WRAP_BACKDATE_S: u64 = 2 * 86_400;

/// `hasTag(tags, tag)`.
pub fn has_tag(tags: &[Vec<String>], tag: [&str; 2]) -> bool {
    tags.iter()
        .any(|t| t.first().is_some_and(|k| k == tag[0]) && t.get(1).is_some_and(|v| v == tag[1]))
}

/// JavaScript `setTimeout(fn, ms)`: NaN, a value under 1 and one past the
/// signed 32-bit range all fire at once.
pub fn timer(ms: f64) -> Duration {
    if (1.0..=2_147_483_647.0).contains(&ms) {
        Duration::from_millis(ms as u64)
    } else {
        Duration::from_millis(1)
    }
}

/// 24 url-safe characters (`randomBytes(18).toString("base64url")`).
pub fn new_id() -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 18]>())
}

/// `/^[\w-]{1,64}$/`.
pub fn is_id(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `groupIdForConversation`: the group a PhantomChat group turn runs in.
pub fn group_id_for_conversation(conversation: Option<&str>) -> Option<&str> {
    conversation?
        .strip_prefix("phantomchat:group:")
        .filter(|id| !id.is_empty())
}

/// `untrustedReason(env)`: why this caller may not act for the principal.
///
/// Fail-closed inside a harness turn: the tier must be stated POSITIVELY by
/// the orchestrator (`PHANTOMBOT_TRUSTED=1`). Missing evidence of untrust is
/// not trust. A plain human shell carries no turn context and still works.
pub fn untrusted_reason(env: &BTreeMap<String, String>) -> Option<&'static str> {
    let set = |name: &str| env.get(name).is_some_and(|v| !v.is_empty());
    let in_turn = set("PHANTOMBOT_TURN_ID") || set("PHANTOMBOT_CONVERSATION");
    (in_turn && env.get("PHANTOMBOT_TRUSTED").map(String::as_str) != Some("1"))
        .then_some("this is not a trusted turn")
}

/// `input.persona || env.PHANTOMBOT_PERSONA || config.defaultPersona`.
pub fn persona_name(
    explicit: Option<&str>,
    env: &BTreeMap<String, String>,
    config: &Config,
) -> String {
    explicit
        .filter(|p| !p.is_empty())
        .or_else(|| {
            env.get("PHANTOMBOT_PERSONA")
                .map(String::as_str)
                .filter(|p| !p.is_empty())
        })
        .unwrap_or(&config.default_persona)
        .to_string()
}

/// `npubEncode(hex)`.
pub fn npub(hex: &str) -> String {
    use nostr::nips::nip19::ToBech32;
    match PublicKey::from_hex(hex).map(|key| key.to_bech32()) {
        Ok(Ok(npub)) => npub,
        _ => hex.to_string(),
    }
}

/// Who the persona is on the wire and whom it may address.
#[derive(Clone)]
pub struct Identity {
    pub keys: Keys,
    pub relays: Vec<String>,
    /// Allow-listed principals (lowercase hex). Only they are addressed and heard.
    pub principals: Vec<String>,
}

impl Identity {
    /// `loadPhantomchatPersonaConfig` plus the two refusals both commands make.
    pub fn load(config: &Config, persona: &str) -> Result<Self, String> {
        let dir = config.personas_dir.join(persona);
        let (keys, relays) = load_channel(&dir).ok_or_else(|| no_channel(persona))?;
        let mut principals = Vec::new();
        for hex in crate::persona::phantomchat_allowed_hex(&dir) {
            if !principals.contains(&hex) {
                principals.push(hex);
            }
        }
        if principals.is_empty() {
            return Err(format!("persona '{persona}' has no allowed principal npub"));
        }
        Ok(Self {
            keys,
            relays,
            principals,
        })
    }
}

pub fn no_channel(persona: &str) -> String {
    format!("persona '{persona}' has no PhantomChat channel (no phantomchat.json)")
}

/// The persona's channel identity and relays; `None` when the channel is absent,
/// unparseable or has no usable key.
pub fn load_channel(dir: &Path) -> Option<(Keys, Vec<String>)> {
    let channel = match super::read_channel_config(dir) {
        Ok(channel) => channel?,
        Err(_) => {
            crate::log::warn(
                "phantomchat: failed to parse phantomchat.json — skipping",
                &[(
                    "path",
                    dir.join("phantomchat.json").to_string_lossy().into(),
                )],
            );
            return None;
        }
    };
    Some((
        super::channel_keys(dir, &channel)?,
        super::channel_relays(&channel),
    ))
}

/// Run one command's relay work to completion on its own runtime. Dropping the
/// runtime drops every socket, so a slow relay cannot outlive the command (#770).
pub fn block_on<T>(work: impl std::future::Future<Output = T>) -> Result<T, String> {
    crate::telegram_send::ensure_crypto_provider();
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(work))
}

/// One session: our inbox on every relay, and a pool to send with.
pub struct ControlLink {
    identity: Identity,
    tag: [&'static str; 2],
    reader: RelayReader,
    pool: OutboundRelayPool,
    v2: V2Context,
    seen: HashSet<EventId>,
}

impl ControlLink {
    /// Subscribe to our inbox for control rumors carrying `tag`, from `since_s`.
    pub fn open(identity: Identity, tag: [&'static str; 2], since_s: u64) -> Result<Self, String> {
        let invalid = |_: Error| "invalid relay list in phantomchat.json".to_string();
        let filter = Filter::new()
            .kind(Kind::GiftWrap)
            .pubkey(identity.keys.public_key())
            .since(Timestamp::from(since_s.saturating_sub(WRAP_BACKDATE_S)));
        let reader = RelayReader::start(
            identity.relays.clone(),
            identity.keys.clone(),
            vec![Subscription {
                id: INBOX.into(),
                filters: vec![filter],
            }],
            256,
            ReaderTiming::default(),
        )
        .map_err(invalid)?;
        let pool = OutboundRelayPool::new(
            identity.relays.clone(),
            identity.keys.clone(),
            ReadbackTiming::default(),
        )
        .map_err(invalid)?;
        let mut v2 = V2Context::new(identity.keys.clone());
        for hex in &identity.principals {
            if let Ok(peer) = PublicKey::from_hex(hex) {
                let _ = v2.warm(&peer);
            }
        }
        Ok(Self {
            identity,
            tag,
            reader,
            pool,
            v2,
            seen: HashSet::new(),
        })
    }

    pub fn principals(&self) -> &[String] {
        &self.identity.principals
    }

    /// Gift-wrap one control rumor for `recipient_hex` ONLY and publish it.
    /// True once a relay accepted it, like the channel's sends.
    pub async fn send(&mut self, recipient_hex: &str, content: String) -> bool {
        let Ok(recipient) = PublicKey::from_hex(recipient_hex) else {
            return false;
        };
        let now = crate::js::now_ms() as u64;
        let keys = &self.identity.keys;
        let tags = [["p", recipient_hex], self.tag, CONTROL_TAG]
            .map(|tag| tag.map(str::to_string).to_vec())
            .to_vec();
        let wrap = crypto::create_rumor(keys, content, tags, now)
            .and_then(|rumor| crypto::create_seal(&rumor, keys, &recipient, now))
            .and_then(|seal| crypto::create_gift_wrap(&seal, &recipient, now));
        match wrap {
            Ok(wrap) => self.pool.publish(wrap).await.unwrap_or(false),
            Err(_) => false,
        }
    }

    /// The next rumor a principal sent us, or `None` at `deadline`. Relay
    /// failures are not answers: the reader reconnects behind this call.
    /// Safe to drop between polls.
    pub async fn next(&mut self, deadline: Instant) -> Option<Rumor> {
        loop {
            let wait = deadline.saturating_duration_since(Instant::now());
            let incoming = match self.reader.next(wait).await {
                Ok(notice) => notice.result,
                Err(Error::Timeout) => return None,
                // No reader left to hear from: silence until the deadline.
                Err(_) => {
                    tokio::time::sleep_until(deadline).await;
                    return None;
                }
            };
            let Ok(Incoming::Event { event, .. }) = incoming else {
                continue;
            };
            if !self.seen.insert(event.id) {
                continue;
            }
            let rumor = if crypto::is_v2(&event) {
                self.v2.unwrap(&event)
            } else {
                crypto::unwrap_nip17(&event, &self.identity.keys)
            };
            let Ok(rumor) = rumor else {
                continue; // unverifiable or not for us
            };
            if self.identity.principals.contains(&rumor.pubkey) {
                return Some(rumor);
            }
        }
    }

    pub async fn close(&mut self) {
        self.reader.close().await;
        self.pool.close().await;
    }
}

/// A loopback relay with one principal's app attached, for the command tests:
/// real sockets and real gift wraps in both directions.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use nostr::Event;
    use serde_json::{json, Value};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use tokio_tungstenite::tungstenite::{accept, Message, WebSocket};

    /// `(signer, tags, content, clock skew in seconds)` for one app rumor.
    pub type Reply = (Keys, Vec<Vec<String>>, String, i64);
    type Answer = dyn Fn(&Rumor) -> Vec<Reply> + Send + Sync;

    #[derive(Default)]
    struct State {
        stored: Vec<Event>,
        received: Vec<Rumor>,
        published: usize,
    }

    pub struct FakeApp {
        pub url: String,
        pub owner: Keys,
        pub persona: Keys,
        pub dir: tempfile::TempDir,
        state: Arc<Mutex<State>>,
    }

    pub fn tagged(tag: [&str; 2]) -> Vec<Vec<String>> {
        [tag, CONTROL_TAG]
            .map(|t| t.map(str::to_string).to_vec())
            .to_vec()
    }

    fn wrap(reply: Reply, to: &PublicKey) -> Event {
        let (from, mut tags, content, skew) = reply;
        tags.insert(0, vec!["p".into(), to.to_hex()]);
        let now = crate::js::now_ms() as i64;
        let rumor = crypto::create_rumor(&from, content, tags, (now + skew * 1000) as u64).unwrap();
        let seal = crypto::create_seal(&rumor, &from, to, now as u64).unwrap();
        crypto::create_gift_wrap(&seal, to, now as u64).unwrap()
    }

    fn serve(mut ws: WebSocket<TcpStream>, state: Arc<Mutex<State>>, app: Arc<App>) {
        let mut sub: Option<(String, Vec<Filter>)> = None;
        let mut sent = 0;
        loop {
            match ws.read() {
                Ok(Message::Text(text)) => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    match frame[0].as_str() {
                        Some("REQ") => {
                            let id = frame[1].as_str().unwrap().to_string();
                            let filters = frame.as_array().unwrap()[2..]
                                .iter()
                                .map(|f| serde_json::from_value(f.clone()).unwrap())
                                .collect();
                            sub = Some((id, filters));
                            sent = 0;
                        }
                        Some("EVENT") => {
                            let event: Event = serde_json::from_value(frame[1].clone()).unwrap();
                            let ok = json!(["OK", event.id.to_hex(), app.accepts, ""]);
                            ws.send(Message::Text(ok.to_string().into())).unwrap();
                            if app.accepts {
                                app.take(event, &state);
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Message::Close(_)) => return,
                Ok(_) => {}
                Err(tokio_tungstenite::tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return,
            }
            let Some((id, filters)) = &sub else { continue };
            let stored = state.lock().unwrap().stored.clone();
            for event in &stored[sent..] {
                if filters
                    .iter()
                    .any(|f| f.match_event(event, Default::default()))
                {
                    let frame = json!(["EVENT", id, event]).to_string();
                    if ws.send(Message::Text(frame.into())).is_err() {
                        return;
                    }
                }
            }
            sent = stored.len();
        }
    }

    struct App {
        owner: Keys,
        persona: PublicKey,
        accepts: bool,
        answer: Box<Answer>,
    }

    impl App {
        fn take(&self, event: Event, state: &Mutex<State>) {
            let mut state = state.lock().unwrap();
            state.published += 1;
            if let Ok(rumor) = crypto::unwrap_nip17(&event, &self.owner) {
                let replies = (self.answer)(&rumor);
                state.received.push(rumor);
                for reply in replies {
                    state.stored.push(wrap(reply, &self.persona));
                }
            }
            state.stored.push(event);
        }
    }

    impl FakeApp {
        pub fn start(
            accepts: bool,
            answer: impl Fn(&Keys, &Rumor) -> Vec<Reply> + Send + Sync + 'static,
        ) -> Self {
            let (owner, persona) = (Keys::generate(), Keys::generate());
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            let state = Arc::new(Mutex::new(State::default()));
            let signer = owner.clone();
            let app = Arc::new(App {
                owner: owner.clone(),
                persona: persona.public_key(),
                accepts,
                answer: Box::new(move |rumor| answer(&signer, rumor)),
            });
            let shared = state.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let (state, app) = (shared.clone(), app.clone());
                    std::thread::spawn(move || {
                        let Ok(ws) = accept(stream) else { return };
                        ws.get_ref()
                            .set_read_timeout(Some(Duration::from_millis(5)))
                            .unwrap();
                        serve(ws, state, app);
                    });
                }
            });
            let fake = Self {
                url,
                owner,
                persona,
                dir: tempfile::tempdir().unwrap(),
                state,
            };
            fake.allow(&[fake.owner.public_key()]);
            fake
        }

        pub fn allow(&self, principals: &[PublicKey]) {
            let dir = self.dir.path().join("ana");
            std::fs::create_dir_all(&dir).unwrap();
            let allowed: Vec<String> = principals.iter().map(PublicKey::to_hex).collect();
            std::fs::write(
                dir.join("phantomchat.json"),
                json!({
                    "nsec": self.persona.secret_key().to_secret_hex(),
                    "relays": [self.url],
                    "allowed_npubs": allowed,
                })
                .to_string(),
            )
            .unwrap();
        }

        pub fn config(&self) -> Config {
            Config {
                default_persona: "ana".into(),
                personas_dir: self.dir.path().to_path_buf(),
                ..crate::notify::tests::bare_config()
            }
        }

        /// What the app read, as `(tags, body)`.
        pub fn received(&self) -> Vec<(Vec<Vec<String>>, Value)> {
            let state = self.state.lock().unwrap();
            state
                .received
                .iter()
                .map(|r| (r.tags.clone(), serde_json::from_str(&r.content).unwrap()))
                .collect()
        }

        pub fn published(&self) -> usize {
            self.state.lock().unwrap().published
        }
    }

    pub fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_must_be_marked_trusted_and_a_plain_shell_need_not() {
        let why = |pairs: &[(&str, &str)]| untrusted_reason(&fake::env(pairs)).is_some();
        assert!(!why(&[]));
        assert!(why(&[("PHANTOMBOT_TURN_ID", "t-1")]));
        assert!(why(&[("PHANTOMBOT_CONVERSATION", "telegram:1")]));
        assert!(why(&[
            ("PHANTOMBOT_TURN_ID", "t"),
            ("PHANTOMBOT_TRUSTED", "0")
        ]));
        assert!(!why(&[
            ("PHANTOMBOT_TURN_ID", "t"),
            ("PHANTOMBOT_TRUSTED", "1")
        ]));
    }

    #[test]
    fn timers_follow_set_timeout() {
        assert_eq!(timer(300.0), Duration::from_millis(300));
        for odd in [f64::NAN, -5.0, 0.0, f64::INFINITY, 3e9] {
            assert_eq!(timer(odd), Duration::from_millis(1));
        }
    }

    #[test]
    fn ids_and_group_conversations() {
        assert_eq!(new_id().len(), 24);
        assert!(is_id(&new_id()));
        assert!(!is_id("bad id!") && !is_id("") && !is_id(&"x".repeat(65)));
        assert_eq!(
            group_id_for_conversation(Some("phantomchat:group:abc")),
            Some("abc")
        );
        assert_eq!(group_id_for_conversation(Some("phantomchat:group:")), None);
        assert_eq!(group_id_for_conversation(Some("telegram:1")), None);
    }
}
