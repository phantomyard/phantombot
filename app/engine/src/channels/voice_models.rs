//! Voice settings sent from the app (`src/channels/phantomchat/voiceModels.ts`
//! and the `checkVoice` half of `src/engine/voice.ts`).
//!
//! Authenticated, encrypted model-only configuration: an allow-listed
//! principal reads or changes this persona's voice models over a control
//! rumor. It is never an LLM turn, and credentials never cross the relay.
//!
//! [`voice_models`] returns the handler the receive path calls and the worker
//! future that answers, one request at a time. Dropping the handler is the
//! TypeScript `close()`: queued requests are skipped, the one in progress is
//! finished, then the worker ends.

use std::{
    collections::HashSet,
    future::Future,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use nostr::{Event, Keys, PublicKey};
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use super::phantomchat::{
    control_link::{has_tag, CONTROL_TAG},
    crypto::{create_gift_wrap, create_rumor, create_seal, Rumor},
    local_tools::LOCAL_TOOLS_TAG,
};
use crate::{
    audio::{voice_api_key, voice_for_direction},
    config::{
        persona_config::{persona_config_path, set_in, update_config_toml},
        Config,
    },
    voice::{
        elevenlabs_defaults, fetch_open_ai_audio_models, fetch_open_ai_voice_options,
        open_ai_voice_menu_options, validate_elevenlabs_key, validate_open_ai_compatible_key,
        validate_open_ai_voice, DeadlineVoiceHttp, ElevenLabsKeyCheck, OpenAIAudioModality,
        OpenAIAudioModelOption, OpenAIVoiceCheck, OpenAiKeyCheck, VoiceHttp, VoiceHttpReply,
        ELEVENLABS_KEY_ENV,
    },
};

pub const VOICE_MODELS_TAG: [&str; 2] = ["phantomchat-voice-models", "1"];
const VOICE_MODELS_TYPE: &str = VOICE_MODELS_TAG[0];
const MAX_AGE_MS: f64 = 60_000.0;
const MAX_CONTENT: usize = 8192;
const MAX_PENDING: usize = 4;
/// One provider check may take this long in total.
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const FAILED: &str =
    "Remote voice configuration failed; check provider compatibility and the remote engine's vault";

/// `isVoiceModelsRumor(rumor)`: decided on the tags alone, so a malformed body
/// never falls through to the chat path.
pub fn is_voice_models_rumor(tags: &[Vec<String>]) -> bool {
    has_tag(tags, VOICE_MODELS_TAG) && has_tag(tags, CONTROL_TAG)
}

/// What a request needs from the persona's host. Runs on a blocking thread.
pub trait VoiceModelsHost: Send + Sync + 'static {
    /// `loadConfig(persona)`, read fresh for every request.
    fn load(&self) -> Result<Config, String>;
    /// `getPersonaSecret(config, name)`.
    fn secret(&self, config: &Config, name: &str) -> Option<String>;
    /// A client for one provider check, bounded by `deadline`.
    fn http(&self, deadline: Instant) -> Box<dyn VoiceHttp>;
}

/// The persona's real config, vault and network.
pub struct LiveVoiceModelsHost {
    pub persona: String,
}

impl VoiceModelsHost for LiveVoiceModelsHost {
    fn load(&self) -> Result<Config, String> {
        crate::config::load(Some(&self.persona)).map_err(|e| e.to_string())
    }
    fn secret(&self, config: &Config, name: &str) -> Option<String> {
        crate::audio::persona_secret(config, name)
    }
    fn http(&self, deadline: Instant) -> Box<dyn VoiceHttp> {
        Box::new(DeadlineVoiceHttp(deadline))
    }
}

struct Request {
    sender: PublicKey,
    created_at: u64,
    id: String,
    set: bool,
    models: Value,
}

#[derive(Default)]
struct State {
    closed: AtomicBool,
    pending: AtomicUsize,
}

/// Takes voice-model rumors off the receive path.
pub struct VoiceModels {
    allowed: HashSet<String>,
    state: Arc<State>,
    queue: mpsc::UnboundedSender<Request>,
}

impl Drop for VoiceModels {
    fn drop(&mut self) {
        self.state.closed.store(true, Ordering::SeqCst);
    }
}

fn fresh(created_at: u64) -> bool {
    (crate::js::now_ms() - created_at as f64 * 1000.0).abs() <= MAX_AGE_MS
}

impl VoiceModels {
    /// Queue one request. Anything not from an allow-listed principal, stale,
    /// oversized, malformed or over the queue bound is dropped in silence.
    pub fn handle(&self, rumor: &Rumor) {
        if !self.allowed.contains(&rumor.pubkey.to_lowercase())
            || !fresh(rumor.created_at)
            || rumor.content.encode_utf16().count() > MAX_CONTENT
        {
            return;
        }
        let Ok(sender) = PublicKey::from_hex(&rumor.pubkey) else {
            return;
        };
        let Ok(mut body) = serde_json::from_str::<Value>(&rumor.content) else {
            return;
        };
        let text = |key: &str| body.get(key).and_then(Value::as_str);
        let (Some(id), Some(method)) = (text("id"), text("method")) else {
            return;
        };
        if text("type") != Some(VOICE_MODELS_TYPE)
            || !(1..=64).contains(&id.len())
            || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || !matches!(method, "get" | "set")
        {
            return;
        }
        let (id, set) = (id.to_owned(), method == "set");
        if self.state.pending.load(Ordering::SeqCst) >= MAX_PENDING {
            return;
        }
        self.state.pending.fetch_add(1, Ordering::SeqCst);
        // The worker outlives this handler, unless the daemon is going down.
        let _ = self.queue.send(Request {
            sender,
            created_at: rumor.created_at,
            id,
            set,
            models: body.get_mut("models").map(Value::take).unwrap_or_default(),
        });
    }
}

/// `createVoiceModelsHandler(input)`. `allowed_npubs` is the persona's own
/// allowlist. `on_voice` receives the reloaded `voice` block after a change,
/// for the running daemon's config; `publish` sends the encrypted answer.
pub fn voice_models(
    persona: String,
    allowed_npubs: &[String],
    keys: Keys,
    host: Arc<dyn VoiceModelsHost>,
    mut on_voice: impl FnMut(Value),
    mut publish: impl AsyncFnMut(Event),
) -> (VoiceModels, impl Future<Output = ()>) {
    let (queue, mut requests) = mpsc::unbounded_channel::<Request>();
    let state = Arc::new(State::default());
    let handler = VoiceModels {
        allowed: allowed_npubs
            .iter()
            .filter_map(|n| crate::persona::decode_npub_to_hex(n))
            .map(|hex| hex.to_lowercase())
            .collect(),
        state: state.clone(),
        queue,
    };
    let worker = async move {
        while let Some(request) = requests.recv().await {
            if !state.closed.load(Ordering::SeqCst) {
                let (sender, id) = (request.sender, request.id.clone());
                let (host, persona, state) = (host.clone(), persona.clone(), state.clone());
                // Vault, file and provider calls all block.
                let answer = tokio::task::spawn_blocking(move || {
                    apply(&*host, &persona, &request, &state.closed)
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                let reply = match answer {
                    Ok(None) => None,
                    Ok(Some((value, voice))) => {
                        if let Some(voice) = voice {
                            on_voice(voice);
                        }
                        Some(
                            json!({"type": VOICE_MODELS_TYPE, "id": id, "ok": true, "value": value}),
                        )
                    }
                    Err(_) => Some(
                        json!({"type": VOICE_MODELS_TYPE, "id": id, "ok": false, "error": FAILED}),
                    ),
                };
                if let Some(event) = reply.and_then(|r| wrap_reply(&keys, &sender, &r)) {
                    publish(event).await;
                }
            }
            state.pending.fetch_sub(1, Ordering::SeqCst);
        }
    };
    (handler, worker)
}

/// To the sender only: a control rumor never gets a self copy.
fn wrap_reply(keys: &Keys, to: &PublicKey, reply: &Value) -> Option<Event> {
    let tag = |t: [&str; 2]| t.map(str::to_owned).to_vec();
    let tags = vec![
        vec!["p".to_owned(), to.to_hex()],
        tag(VOICE_MODELS_TAG),
        tag(LOCAL_TOOLS_TAG),
        tag(CONTROL_TAG),
    ];
    let now = crate::js::now_ms() as u64;
    let rumor = create_rumor(keys, reply.to_string(), tags, now).ok()?;
    let seal = create_seal(&rumor, keys, to, now).ok()?;
    create_gift_wrap(&seal, to, now).ok()
}

/// The answer's `value`, plus the reloaded `voice` block after a `set`.
type Applied = (Value, Option<Value>);

/// Answer one request. `Ok(None)` = closed before the write: no reply. The
/// error text stays here; the sender only ever sees [`FAILED`].
fn apply(
    host: &dyn VoiceModelsHost,
    persona: &str,
    request: &Request,
    closed: &AtomicBool,
) -> Result<Option<Applied>, String> {
    if !fresh(request.created_at) {
        return Err("Voice request expired".into());
    }
    let config = host.load()?;
    let mut state = Map::new();
    let mut changes = Vec::new();
    for d in ["tts", "stt"] {
        let selected = request.models.get(d).filter(|v| crate::js::truthy(Some(v)));
        let (value, settings) = direction(host, &config, d, request.set, selected)?;
        state.insert(d.into(), value);
        changes.extend(settings.map(|s| (d, s)));
    }
    if !request.set {
        return Ok(Some((Value::Object(state), None)));
    }
    if changes.is_empty() {
        return Err("No compatible voice models to apply".into());
    }
    if closed.load(Ordering::SeqCst) {
        return Ok(None);
    }
    update_config_toml(
        &persona_config_path(&config.personas_dir, persona),
        |toml| {
            for (d, settings) in changes {
                for (key, value) in settings {
                    set_in(toml, &["voice", d, key], value);
                }
            }
        },
    )
    .map_err(|e| e.to_string())?;
    Ok(Some((Value::Object(state), Some(host.load()?.voice))))
}

type Settings = Vec<(&'static str, toml::Value)>;

/// One direction: what the app is told, and what a `set` writes.
fn direction(
    host: &dyn VoiceModelsHost,
    config: &Config,
    d: &str,
    set: bool,
    selected: Option<&Value>,
) -> Result<(Value, Option<Settings>), String> {
    let tts = d == "tts";
    let current = config.voice.get(d).filter(|v| v.is_object());
    // A direction that is switched off still names its provider and key.
    let mut voice = config.voice.clone();
    if current.is_some() {
        voice[d]["enabled"] = json!(true);
    }
    let effective = voice_for_direction(&voice, d);
    let at = |path: &str| effective.pointer(path).and_then(Value::as_str);
    let own = |key: &str| current.and_then(|c| c.get(key)).and_then(Value::as_str);
    let provider = at("/provider").unwrap_or("none");
    let compatible = provider == "openai-compatible";
    let key = voice_api_key(config, &effective, &|c, name| host.secret(c, name))
        .filter(|k| !k.is_empty() && (compatible || provider == "elevenlabs"));
    let base_url = at("/openaiCompatible/baseUrl").unwrap_or("");
    let key_env = at("/keyEnv")
        .or_else(|| at("/openaiCompatible/keyEnv"))
        .unwrap_or(ELEVENLABS_KEY_ENV);
    let existing_voice = at(if compatible {
        "/openaiCompatible/voice"
    } else {
        "/elevenlabs/voiceId"
    });
    let model = match (compatible, tts) {
        (true, true) => at("/openaiCompatible/ttsModel"),
        (true, false) => at("/openaiCompatible/sttModel"),
        (false, true) => at("/elevenlabs/modelId"),
        (false, false) => Some(own("model").unwrap_or("scribe_v1")),
    }
    .unwrap_or("");
    let text = |s: &str| toml::Value::String(s.to_owned());
    let enabled = selected.and_then(|s| s.get("enabled"));

    if set && enabled == Some(&Value::Bool(false)) {
        let mut retained: Settings = vec![("enabled", false.into())];
        // First split away from the one-provider block: keep its choices, so
        // the app can switch this direction on again.
        if current.is_none() && key.is_some() {
            retained.push(("provider", text(provider)));
            retained.push(("key_env", text(key_env)));
            retained.push(("model", text(model)));
            if compatible {
                retained.push(("base_url", text(base_url)));
            }
            if tts {
                retained.push(("voice", text(existing_voice.unwrap_or(""))));
            }
        }
        let state = json!({"available": key.is_some(), "enabled": false});
        return Ok((state, Some(retained)));
    }
    let Some(key) = key else {
        if set && crate::js::truthy(enabled) {
            return Err("Remote voice provider needs configuring".into());
        }
        return Ok((json!({"available": false}), None));
    };

    let wanted = match selected.and_then(|s| s.get("model")) {
        None | Some(Value::Null) => model,
        Some(Value::String(m)) => m,
        Some(_) => return Err("Invalid model".into()),
    };
    let check = |model: &str, voice: Option<&str>| {
        let mut http = host.http(Instant::now() + CHECK_TIMEOUT);
        check_voice(tts, provider, base_url, &key, model, voice, &mut *http)
    };
    let found = check(wanted, None)?;
    let models: Vec<Value> = (found.models.iter())
        .map(|m| json!({"id": m.id, "voices": m.voices}))
        .collect();
    let mut state = json!({
        "available": found.error.is_none(),
        "enabled": current.map_or(Value::Bool(true), |c| c["enabled"].clone()),
        "provider": provider, "baseUrl": base_url, "model": model,
        "models": models, "voices": found.voices,
    });
    let Some(selected) = selected.filter(|_| set) else {
        return Ok((state, None));
    };

    let same_url = (selected.get("baseUrl").and_then(Value::as_str))
        .is_some_and(|url| url.trim_end_matches('/') == base_url.trim_end_matches('/'));
    if enabled != Some(&Value::Bool(true))
        || found.error.is_some()
        || selected.get("provider").and_then(Value::as_str) != Some(provider)
        || !same_url
    {
        return Err("Incompatible remote voice settings".into());
    }
    let offered = found.models.iter().find(|m| m.id == wanted);
    if selected.get("model").and_then(Value::as_str).is_none()
        || (offered.is_none() && wanted != model)
    {
        return Err("Remote engine does not offer this model".into());
    }
    let mut settings: Settings = vec![
        ("enabled", true.into()),
        ("provider", text(provider)),
        ("model", text(wanted)),
        ("key_env", text(own("keyEnv").unwrap_or(key_env))),
    ];
    if !base_url.is_empty() {
        settings.push(("base_url", text(base_url)));
    }
    if tts {
        let voice = existing_voice
            .filter(|v| found.voices.iter().any(|o| o == v))
            .or(found.voices.first().map(String::as_str))
            .filter(|v| !v.is_empty())
            .ok_or("Remote model has no supported voice")?;
        // The menu may be the offline fallback: prove a voice the catalogue
        // does not list for this model.
        if !offered.is_some_and(|m| m.voices.iter().any(|v| v == voice))
            && check(wanted, Some(voice))?.error.is_some()
        {
            return Err("Remote model rejected this voice".into());
        }
        settings.push(("voice", text(voice)));
    }
    state["model"] = json!(wanted);
    state["enabled"] = json!(true);
    Ok((state, Some(settings)))
}

/// `VoiceCheck`; `error` is unset when the provider accepted the key.
#[derive(Debug, Default, PartialEq)]
struct VoiceCheck {
    error: Option<String>,
    models: Vec<OpenAIAudioModelOption>,
    voices: Vec<String>,
}

/// `checkVoice(input)` for the two transports a stored config can name. The
/// provider presets are resolved to one of these before they are saved.
fn check_voice(
    tts: bool,
    provider: &str,
    base_url: &str,
    api_key: &str,
    model: &str,
    voice: Option<&str>,
    http: &mut dyn VoiceHttp,
) -> Result<VoiceCheck, String> {
    let failed = |error: String| {
        Ok(VoiceCheck {
            error: Some(error),
            ..Default::default()
        })
    };
    if api_key.encode_utf16().count() > 65_536 {
        return Err("invalid voice apiKey".into());
    }
    let key = crate::js::trim(api_key);
    if key.is_empty() {
        return failed("Enter an API key".into());
    }
    if provider == "elevenlabs" {
        if let ElevenLabsKeyCheck::Invalid { error } = validate_elevenlabs_key(key, http) {
            return failed(error);
        }
        let one = |id: &str, voices: Vec<String>| {
            Ok(VoiceCheck {
                error: None,
                models: vec![OpenAIAudioModelOption {
                    id: id.to_owned(),
                    voices: voices.clone(),
                }],
                voices,
            })
        };
        if !tts {
            return one("scribe_v1", Vec::new());
        }
        let url = "https://api.elevenlabs.io/v1/voices";
        let body = match http.get(url, &[("xi-api-key", key)]) {
            VoiceHttpReply::Failed { message } => return Err(message),
            VoiceHttpReply::Response { status, .. } if !(200..300).contains(&status) => {
                return failed(format!("Voice catalogue HTTP {status}"));
            }
            VoiceHttpReply::Response { json, .. } => json.ok_or("Voice catalogue is not JSON")?,
        };
        let voices = (body.get("voices").and_then(Value::as_array).into_iter())
            .flatten()
            .filter_map(|v| v.get("voice_id")?.as_str().map(str::to_owned))
            .collect();
        return one(&elevenlabs_defaults().model_id, voices);
    }
    validate_voice_endpoint(base_url)?;
    if let OpenAiKeyCheck::Invalid { error } = validate_open_ai_compatible_key(key, base_url, http)
    {
        return failed(error);
    }
    let modality = if tts {
        OpenAIAudioModality::Speech
    } else {
        OpenAIAudioModality::Transcription
    };
    let models = fetch_open_ai_audio_models(key, base_url, modality, http);
    if !tts || model.is_empty() {
        return Ok(VoiceCheck {
            models,
            ..Default::default()
        });
    }
    let live = match models.iter().find(|m| m.id == model) {
        Some(m) => m.voices.clone(),
        None => fetch_open_ai_voice_options(key, model, base_url, http),
    };
    if let Some(voice) = voice.filter(|v| !v.is_empty() && !live.iter().any(|l| l == v)) {
        if let OpenAIVoiceCheck::Rejected { error, supported } =
            validate_open_ai_voice(key, model, voice, base_url, http)
        {
            return Ok(VoiceCheck {
                error: Some(error),
                models,
                voices: supported,
            });
        }
    }
    let voices = open_ai_voice_menu_options(model, &live);
    Ok(VoiceCheck {
        error: None,
        models,
        voices,
    })
}

/// `validateVoiceEndpoint(baseUrl)`.
fn validate_voice_endpoint(base_url: &str) -> Result<(), String> {
    let some = |part: Option<&str>| part.is_some_and(|p| !p.is_empty());
    let valid = base_url.encode_utf16().count() <= 2048
        && reqwest::Url::parse(base_url).is_ok_and(|u| {
            matches!(u.scheme(), "https" | "http")
                && u.username().is_empty()
                && !some(u.password())
                && !some(u.query())
                && !some(u.fragment())
        });
    valid.then_some(()).ok_or_else(|| {
        "voice.baseUrl must be an http(s) endpoint without credentials, query or fragment".into()
    })
}

#[cfg(test)]
#[path = "voice_models_tests.rs"]
mod tests;
