//! App-wide Voice Models (`app/host/desktop/voiceModels.ts`).
//!
//! The setting is ONE provider and ONE key, a TTS model and an STT model, and
//! one Enabled switch for both directions. Saving it tests the key and both
//! models and pushes nothing to any Phantom: it only makes the Voice ID picker
//! appear on Provider contacts (contacts on this app's engine). Such a contact
//! gets voice when a Voice ID is picked for it there; only those personas are
//! touched again when the setting changes. npub Phantoms on other engines are
//! never touched.
//!
//! PhantomOps contacts are the exception: their voice models come from their
//! server ([`PlatformModels`]), so this setting never applies to them. Their
//! Voice ID list is the server TTS model's voices, and picking one sets both
//! directions to the server's models.

use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use futures_util::future::join_all;
use nostr::{nips::nip19::ToBech32, PublicKey};
use serde::Serialize;
use serde_json::{json, Map, Value};

use super::{
    call_result_value, is_provider_id, js_len,
    local_access::is_hex_pubkey,
    lock,
    model_sources::Slot,
    own_endpoint,
    platform_models::{provider_name, PlatformModels, PHANTOMOPS_PROVIDER},
    strings, without_trailing_slashes, write_private, CallError, KeyCipher,
};
use crate::js;

const NO_STORAGE: &str = "Encrypted voice storage is unavailable";
const INVALID_SETTINGS: &str = "Invalid voice settings";
const MAX_FIELD_CHARS: usize = 65_536;

/// A failed voice call. A channel that did not come back up still has the new
/// settings, so callers must tell it apart from settings that were refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceError {
    Failed(String),
    ChannelRestart,
}

impl std::fmt::Display for VoiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(message) => f.write_str(message),
            Self::ChannelRestart => f.write_str("Voice settings saved; channel restart failed"),
        }
    }
}

impl From<String> for VoiceError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl From<&str> for VoiceError {
    fn from(message: &str) -> Self {
        Self::Failed(message.to_owned())
    }
}

type VoiceResult<T> = Result<T, VoiceError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Tts,
    Stt,
}

const DIRECTIONS: [Direction; 2] = [Direction::Tts, Direction::Stt];

impl Direction {
    fn id(self) -> &'static str {
        match self {
            Self::Tts => "tts",
            Self::Stt => "stt",
        }
    }

    fn upper(self) -> &'static str {
        match self {
            Self::Tts => "TTS",
            Self::Stt => "STT",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Choice {
    enabled: bool,
    provider: String,
    base_url: String,
    model: String,
    api_key: String,
    /// `{id, voices}` per model, as the provider check listed them.
    models: Vec<Value>,
    voices: Vec<String>,
}

impl Default for Choice {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: "openai-compatible".into(),
            base_url: "https://api.openai.com/v1".into(),
            model: String::new(),
            api_key: String::new(),
            models: Vec::new(),
            voices: Vec::new(),
        }
    }
}

impl Choice {
    fn load(raw: &Value) -> Self {
        let empty = Self::default();
        let text = |key: &str, or: String| raw[key].as_str().map_or(or, str::to_owned);
        Self {
            enabled: raw["enabled"].as_bool().unwrap_or(false),
            provider: text("provider", empty.provider),
            base_url: text("baseUrl", empty.base_url),
            model: text("model", empty.model),
            api_key: text("apiKey", empty.api_key),
            models: raw["models"].as_array().cloned().unwrap_or_default(),
            voices: strings(&raw["voices"]),
        }
    }

    /// What a stored key is tied to.
    fn fingerprint(&self) -> (&str, &str) {
        (&self.provider, without_trailing_slashes(&self.base_url))
    }
}

/// `voice-models.enc`, once decrypted.
#[derive(Debug, Clone, Default, Serialize)]
struct State {
    defaults: Defaults,
    /// Persona -> the Voice ID picked on its Provider contact. No entry = no
    /// voice.
    voices: BTreeMap<String, String>,
    /// Always empty: keeps the file readable by an older build (rollback),
    /// which iterates that map.
    overrides: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize)]
struct Defaults {
    tts: Choice,
    stt: Choice,
}

impl Defaults {
    fn get(&self, direction: Direction) -> &Choice {
        match direction {
            Direction::Tts => &self.tts,
            Direction::Stt => &self.stt,
        }
    }

    fn enabled(&self) -> bool {
        self.tts.enabled && self.stt.enabled
    }
}

/// Reads a stored file, carrying an older layout's per-contact Voice IDs over:
/// `overrides` held `{tts: {endpoint, model, voice}}` per contact, `remote:`
/// ones for npub Phantoms.
fn load(raw: &Value) -> State {
    let mut voices: BTreeMap<String, String> = raw["voices"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(persona, voice)| Some((persona.clone(), voice.as_str()?.to_owned())))
        .collect();
    for (persona, chosen) in raw["overrides"].as_object().into_iter().flatten() {
        let voice = chosen["tts"]["voice"].as_str().unwrap_or("");
        if !persona.starts_with("remote:") && !voice.is_empty() {
            voices
                .entry(persona.clone())
                .or_insert_with(|| voice.to_owned());
        }
    }
    State {
        defaults: Defaults {
            tts: Choice::load(&raw["defaults"]["tts"]),
            stt: Choice::load(&raw["defaults"]["stt"]),
        },
        voices,
        overrides: Map::new(),
    }
}

fn voice_off() -> Value {
    json!({"tts": {"enabled": false}, "stt": {"enabled": false}})
}

fn platform_voice(voice: &str) -> Value {
    json!({
        "tts": {"enabled": true, "provider": PHANTOMOPS_PROVIDER, "voice": voice},
        "stt": {"enabled": true, "provider": PHANTOMOPS_PROVIDER},
    })
}

pub struct VoiceModels {
    file: PathBuf,
    cipher: Arc<dyn KeyCipher>,
    platform: PlatformModels,
    state: Mutex<State>,
    /// Held by whatever changes the state, first come first served.
    changing: tokio::sync::Mutex<()>,
}

impl VoiceModels {
    /// Fails when the file exists and cannot be opened (no OS keystore,
    /// another key, corrupt contents).
    pub fn open(
        file: PathBuf,
        cipher: Arc<dyn KeyCipher>,
        platform: PlatformModels,
    ) -> Result<Self, String> {
        let state = if file.exists() {
            if !cipher.available() {
                return Err(NO_STORAGE.into());
            }
            let sealed = std::fs::read(&file).map_err(|error| error.to_string())?;
            let text = cipher.decrypt(&sealed)?;
            load(&serde_json::from_str(&text).map_err(|error| error.to_string())?)
        } else {
            State::default()
        };
        Ok(Self {
            file,
            cipher,
            platform,
            state: Mutex::new(state),
            changing: tokio::sync::Mutex::new(()),
        })
    }

    async fn value(&self, method: &str, params: Value) -> VoiceResult<Value> {
        (self.platform.call)(method, params)
            .await
            .map_err(|error| VoiceError::Failed(error.message))
    }

    fn write(&self, state: &State) -> VoiceResult<()> {
        if !self.cipher.available() {
            return Err(NO_STORAGE.into());
        }
        let text = serde_json::to_string(state).map_err(|error| error.to_string())?;
        write_private(&self.file, &self.cipher.encrypt(&text)?)
            .map_err(|error| VoiceError::Failed(error.to_string()))
    }

    fn persist(&self) -> VoiceResult<()> {
        self.write(&lock(&self.state))
    }

    /// The Voice ID picked for `persona`.
    fn picked(&self, persona: &str) -> Option<String> {
        lock(&self.state).voices.get(persona).cloned()
    }

    fn pick(&self, persona: &str, voice: Option<&str>) {
        let voices = &mut lock(&self.state).voices;
        match voice {
            Some(voice) => voices.insert(persona.to_owned(), voice.to_owned()),
            None => voices.remove(persona),
        };
    }

    fn defaults(&self) -> Defaults {
        lock(&self.state).defaults.clone()
    }

    /// Only providers that serve BOTH directions: one switch turns both on or
    /// off.
    async fn providers(&self) -> VoiceResult<Value> {
        let list = self.value("voiceModels.providers", json!({})).await?;
        let both = |provider: &Value| {
            let modalities = strings(&provider["modalities"]);
            DIRECTIONS
                .iter()
                .all(|direction| modalities.iter().any(|m| m == direction.id()))
        };
        Ok(list
            .as_array()
            .into_iter()
            .flatten()
            .filter(|provider| both(provider))
            .cloned()
            .collect())
    }

    /// The setting as the page sees it. Never the key.
    pub fn get(&self) -> Value {
        let defaults = self.defaults();
        let visible = |choice: &Choice| {
            json!({
                "enabled": choice.enabled,
                "provider": choice.provider,
                "baseUrl": choice.base_url,
                "model": choice.model,
                "models": choice.models,
                "voices": choice.voices,
                "hasKey": !choice.api_key.is_empty(),
            })
        };
        json!({"tts": visible(&defaults.tts), "stt": visible(&defaults.stt)})
    }

    /// The saved choice with the form's fields over it. An empty key keeps the
    /// stored one, for the same provider and endpoint only.
    fn choice(&self, direction: Direction, raw: &Value) -> VoiceResult<Choice> {
        let form = raw.as_object().ok_or(INVALID_SETTINGS)?;
        let enabled = raw["enabled"].as_bool().ok_or(INVALID_SETTINGS)?;
        let old = self.defaults().get(direction).clone();
        let mut next = Choice {
            enabled,
            ..old.clone()
        };
        if !enabled && form.len() == 1 {
            return Ok(next);
        }
        next.provider = match form.get("provider") {
            None => next.provider,
            Some(id) => id.as_str().ok_or("Unsupported voice provider")?.to_owned(),
        };
        if !is_provider_id(&next.provider) {
            return Err("Unsupported voice provider".into());
        }
        for (name, field) in [
            ("baseUrl", &mut next.base_url),
            ("model", &mut next.model),
            ("apiKey", &mut next.api_key),
        ] {
            if let Some(value) = form.get(name) {
                *field = value
                    .as_str()
                    .filter(|value| js_len(value) <= MAX_FIELD_CHARS)
                    .ok_or_else(|| format!("Invalid voice {name}"))?
                    .to_owned();
            }
        }
        next.base_url = if own_endpoint(&next.provider) {
            without_trailing_slashes(js::trim(&next.base_url)).to_owned()
        } else {
            String::new()
        };
        let typed = js::trim(raw["apiKey"].as_str().unwrap_or(""));
        next.api_key = if !typed.is_empty() {
            typed.to_owned()
        } else if next.fingerprint() == old.fingerprint() {
            old.api_key
        } else {
            String::new()
        };
        if next.enabled && (next.api_key.is_empty() || next.model.is_empty()) {
            return Err(format!("Enter the key and choose a {} model", direction.upper()).into());
        }
        Ok(next)
    }

    /// Asks the engine what a key and model offer. Discovery does not require
    /// the form to already have a model.
    async fn check(&self, direction: Direction, raw: &Value) -> VoiceResult<Value> {
        let mut form = raw.as_object().cloned().unwrap_or_default();
        form.insert("enabled".into(), false.into());
        let choice = self.choice(direction, &Value::Object(form))?;
        self.check_choice(direction, &choice).await
    }

    async fn check_choice(&self, direction: Direction, choice: &Choice) -> VoiceResult<Value> {
        let mut params = json!({
            "modality": direction.id(),
            "provider": choice.provider,
            "apiKey": choice.api_key,
        });
        for (name, value) in [("baseUrl", &choice.base_url), ("model", &choice.model)] {
            if !value.is_empty() {
                params[name] = value.as_str().into();
            }
        }
        self.value("voiceModels.check", params).await
    }

    /// Test and Save: both directions on or both off. On: the key and both
    /// models are checked live, and the TTS model's voices are kept for the
    /// contact Voice ID picker. Nothing is saved when a check fails.
    pub async fn save(&self, raw: &Value) -> VoiceResult<Value> {
        let _turn = self.changing.lock().await;
        if !raw.is_object() {
            return Err(INVALID_SETTINGS.into());
        }
        let mut next = Defaults {
            tts: self.choice(Direction::Tts, &raw["tts"])?,
            stt: self.choice(Direction::Stt, &raw["stt"])?,
        };
        if next.tts.enabled != next.stt.enabled {
            return Err("Text-to-speech and speech-to-text are turned on or off together".into());
        }
        let enabled = next.tts.enabled;
        if enabled {
            if next.tts.fingerprint() != next.stt.fingerprint() {
                return Err("Use one provider for both directions".into());
            }
            for (direction, choice) in [
                (Direction::Tts, &mut next.tts),
                (Direction::Stt, &mut next.stt),
            ] {
                let check = self.check_choice(direction, choice).await?;
                if !js::truthy(check.get("ok")) {
                    let error = check["error"].as_str().filter(|error| !error.is_empty());
                    return Err(error
                        .unwrap_or("Voice provider could not be verified")
                        .into());
                }
                let models = check["models"].as_array().cloned().unwrap_or_default();
                // A typed model is allowed when the Models API has no catalogue.
                if !models.is_empty() && !models.iter().any(|m| m["id"] == *choice.model) {
                    return Err(format!("Choose a current {} model", direction.upper()).into());
                }
                choice.models = models;
                choice.voices = strings(&check["voices"]);
            }
            if next.tts.voices.is_empty() {
                return Err("This text-to-speech model lists no voices".into());
            }
        }

        // PhantomOps contacts keep their server's voice whatever this says.
        let previous = lock(&self.state).voices.clone();
        let names: Vec<String> = previous.keys().cloned().collect();
        let platform = self.platform.personas(&names).await;
        // A pick the new TTS model does not offer is dropped and named in
        // `resets`; that persona's voice is turned off.
        let resets: Vec<&String> = previous
            .iter()
            .filter(|(persona, voice)| {
                enabled && !platform.contains(*persona) && !next.tts.voices.contains(voice)
            })
            .map(|(persona, _)| persona)
            .collect();
        {
            let mut state = lock(&self.state);
            let mut changed = State {
                defaults: next,
                ..state.clone()
            };
            changed.voices.retain(|name, _| !resets.contains(&name));
            self.write(&changed)?;
            *state = changed;
        }

        // Only the Provider contacts that had a Voice ID: new key or models,
        // reset, or off.
        let mut failures = Vec::new();
        let live: HashSet<String> = match self.value("personas.list", json!({})).await {
            Ok(names) => strings(&names).into_iter().collect(),
            Err(_) => {
                failures.push("the Provider contacts could not be listed".to_owned());
                HashSet::new()
            }
        };
        let mut applied = 0;
        for persona in names {
            if !live.contains(&persona) || platform.contains(&persona) {
                continue;
            }
            match self.apply_persona(&persona).await {
                Ok(()) => applied += 1,
                Err(_) => failures.push(persona),
            }
        }
        Ok(json!({
            "settings": self.get(), "applied": applied, "failures": failures, "resets": resets,
        }))
    }

    /// A new persona has no Voice ID, so there is nothing to apply; a stale
    /// entry left by a deleted persona of the same name is dropped. Never
    /// fails persona creation: the entry only matters once a Voice ID is
    /// picked again.
    pub async fn apply_new_persona(&self, persona: &str) {
        let _turn = self.changing.lock().await;
        if self.picked(persona).is_some() {
            self.pick(persona, None);
            let _ = self.persist();
        }
    }

    async fn apply_persona(&self, persona: &str) -> VoiceResult<()> {
        let picked = self.picked(persona).unwrap_or_default();
        self.configure(persona, self.payload(&picked)).await?;
        self.channel_came_back(persona).await
    }

    /// The setting with Voice ID `picked`; off without one, or when it is off.
    pub fn payload(&self, picked: &str) -> Value {
        let defaults = self.defaults();
        if !defaults.enabled() || picked.is_empty() {
            return voice_off();
        }
        let on = |direction: Direction| {
            let choice = defaults.get(direction);
            let mut slot = json!({
                "enabled": true,
                "provider": choice.provider,
                "model": choice.model,
                "apiKey": choice.api_key,
                "keyEnv": format!("PHANTOMBOT_VOICE_{}_API_KEY", direction.upper()),
            });
            if !choice.base_url.is_empty() {
                slot["baseUrl"] = choice.base_url.as_str().into();
            }
            slot
        };
        let mut tts = on(Direction::Tts);
        tts["voice"] = picked.into();
        json!({"tts": tts, "stt": on(Direction::Stt)})
    }

    /// Refuses a Voice ID the setting cannot give. `""` is no voice.
    pub fn offers(&self, voice: &str) -> VoiceResult<()> {
        if voice.is_empty() {
            return Ok(());
        }
        let defaults = self.defaults();
        if !defaults.enabled() {
            return Err("Turn on Voice Models in Settings first".into());
        }
        if !defaults.tts.voices.iter().any(|offered| offered == voice) {
            return Err("This model does not offer that voice".into());
        }
        Ok(())
    }

    /// The phantom has its own voice now: the shared Voice ID is dropped, so
    /// saving the shared setting leaves it alone.
    pub async fn drop_pick(&self, persona: &str) {
        self.apply_new_persona(persona).await;
    }

    /// The Voice ID picked for one of this app's phantoms, `""` for none.
    pub fn voice_of(&self, persona: &str) -> String {
        self.picked(persona).unwrap_or_default()
    }

    async fn configure(&self, persona: &str, voice: Value) -> VoiceResult<()> {
        let params = json!({"persona": persona, "config": {"voice": voice}});
        self.value("persona.configure", params).await.map(drop)
    }

    async fn channel_came_back(&self, persona: &str) -> VoiceResult<()> {
        let status = self
            .value("persona.phantomchat.status", json!({"persona": persona}))
            .await?;
        if status["state"] == "failed" {
            return Err(VoiceError::ChannelRestart);
        }
        Ok(())
    }

    /// The persona behind a contact on this app's engine, or `None` (an npub
    /// Phantom or a human). One persona that cannot say who it is must not
    /// hide every other contact's Voice ID: it only fails when nothing matched.
    async fn persona_of(&self, pubkey: &Value) -> VoiceResult<Option<String>> {
        let npub = pubkey
            .as_str()
            .filter(|pubkey| is_hex_pubkey(pubkey))
            .and_then(|pubkey| PublicKey::from_hex(pubkey).ok()?.to_bech32().ok())
            .ok_or("Invalid contact")?;
        let names = strings(&self.value("personas.list", json!({})).await?);
        let asked =
            join_all(names.iter().map(|persona| {
                self.value("persona.phantomchat.info", json!({"persona": persona}))
            }))
            .await;
        let mut failed = Vec::new();
        for (persona, info) in names.into_iter().zip(asked) {
            match info {
                Ok(info) if info["npub"] == *npub => return Ok(Some(persona)),
                Ok(_) => {}
                Err(error) => failed.push(format!("{persona}: {error}")),
            }
        }
        if failed.is_empty() {
            return Ok(None);
        }
        Err(format!("Could not identify this contact ({})", failed.join("; ")).into())
    }

    /// Whether `persona` takes its voice from a PhantomOps server, from ONE
    /// brain read. `Err` says why that could not be told: a failed read must
    /// not quietly turn a PhantomOps contact into an app-wide one.
    async fn follows_server(&self, persona: &str) -> Result<bool, String> {
        let brain = (self.platform.call)("persona.brain", json!({"persona": persona}))
            .await
            .map_err(|error| {
                let why = or_no_answer(&error);
                format!("Could not read this contact's provider ({why})")
            })?;
        if provider_name(&brain["provider"]) != PHANTOMOPS_PROVIDER {
            return Ok(false);
        }
        let supported = (self.platform.call)("platformModels.supported", json!({}))
            .await
            .map_err(|error| {
                format!(
                    "Could not check PhantomOps support ({})",
                    or_no_answer(&error)
                )
            })?;
        Ok(supported == Value::Bool(true))
    }

    /// What the contact Edit pane needs: whether Voice is on (gates the Voice
    /// ID picker), the voices of the TTS model, and this contact's pick.
    ///
    /// PhantomOps: by default the last known answer, so opening the pane never
    /// waits on the server. With none yet and a slow server it says `pending`,
    /// and the pane asks again with `wait`. Whenever there is no picker,
    /// `unavailable` says why.
    pub async fn contact(&self, pubkey: &Value, wait: bool) -> VoiceResult<Value> {
        let persona = self.persona_of(pubkey).await?;
        let voice = |persona: &str| self.picked(persona).unwrap_or_default();
        if let Some(persona) = &persona {
            match self.follows_server(persona).await {
                Err(why) => {
                    return Ok(json!({
                        "persona": persona, "enabled": false, "voices": [],
                        "voice": voice(persona), "unavailable": why,
                    }));
                }
                Ok(true) => {
                    let models = if wait {
                        self.platform.ask(persona).await
                    } else {
                        self.platform.last(persona).await
                    };
                    let mut answer = json!({
                        "persona": persona, "enabled": models.voice_ready(),
                        "voices": models.voices(), "voice": voice(persona), "phantomops": true,
                    });
                    let why = if !models.available {
                        match models.detail.as_str() {
                            "" => "PhantomOps unavailable",
                            detail => detail,
                        }
                    } else if models.stt.is_none() {
                        "this PhantomOps server has no speech-to-text model"
                    } else if models.voices().is_empty() {
                        "this PhantomOps server has no voices"
                    } else {
                        ""
                    };
                    if models.pending {
                        answer["pending"] = true.into();
                    } else if !why.is_empty() {
                        answer["unavailable"] = why.into();
                    }
                    return Ok(answer);
                }
                Ok(false) => {}
            }
        }
        let defaults = self.defaults();
        Ok(json!({
            "persona": persona,
            "enabled": defaults.enabled(),
            "voices": defaults.tts.voices,
            "voice": persona.as_deref().map(voice).unwrap_or_default(),
        }))
    }

    /// Picks (or clears, with `""`) a Provider contact's Voice ID and applies
    /// it to its persona.
    pub async fn set_contact(&self, pubkey: &Value, voice: &Value) -> VoiceResult<Value> {
        let _turn = self.changing.lock().await;
        let persona = self
            .persona_of(pubkey)
            .await?
            .ok_or("Voice is only for Provider contacts")?;
        let voice = voice.as_str().ok_or("Invalid voice")?;
        let picked = Some(voice).filter(|voice| !voice.is_empty());
        if self.platform.is_platform_persona(&persona).await {
            self.set_platform_voice(&persona, picked).await?;
            return self.contact(pubkey, false).await;
        }
        self.use_shared(&persona, voice).await?;
        self.contact(pubkey, false).await
    }

    /// Puts one of this app's phantoms on the shared setting with `voice`.
    pub async fn set_shared(&self, persona: &str, voice: &str) -> VoiceResult<()> {
        let _turn = self.changing.lock().await;
        self.use_shared(persona, voice).await
    }

    async fn use_shared(&self, persona: &str, voice: &str) -> VoiceResult<()> {
        self.offers(voice)?;
        let previous = self.picked(persona);
        self.pick(persona, Some(voice).filter(|voice| !voice.is_empty()));
        let own = |own| {
            let sources = &self.platform.sources;
            sources
                .set_own(persona, Slot::Voice, own)
                .map_err(|error| VoiceError::Failed(error.to_string()))
        };
        match self.apply_persona(persona).await {
            Ok(()) => {
                self.persist()?;
                own(false)
            }
            // A failed channel restart still applied the config: keep it, say so.
            Err(VoiceError::ChannelRestart) => {
                self.persist()?;
                own(false)?;
                Err(VoiceError::ChannelRestart)
            }
            Err(error) => {
                self.pick(persona, previous.as_deref());
                if !self.platform.sources.owns(persona, Slot::Voice) {
                    let _ = self.apply_persona(persona).await;
                }
                Err(error)
            }
        }
    }

    /// A PhantomOps contact's Voice ID: the server's voices, both directions
    /// on the server's models.
    async fn set_platform_voice(&self, persona: &str, voice: Option<&str>) -> VoiceResult<()> {
        let config = match voice {
            None => voice_off(),
            Some(voice) => {
                let models = self.platform.last(persona).await;
                if !models.available {
                    return Err(format!("PhantomOps unavailable ({})", models.detail).into());
                }
                if !models.voice_ready() {
                    return Err("This PhantomOps server has no voice models".into());
                }
                if !models.voices().iter().any(|offered| offered == voice) {
                    return Err("This model does not offer that voice".into());
                }
                platform_voice(voice)
            }
        };
        self.configure(persona, config).await?;
        self.pick(persona, voice);
        self.persist()?;
        self.channel_came_back(persona).await
    }

    /// The contact's brain moved between PhantomOps and another provider: the
    /// old Voice ID belongs to the other side's model, so it is dropped and
    /// voice is turned off until a new one is picked. A write that fails here
    /// is made good by the next save.
    pub async fn reset_persona(&self, persona: &str) {
        let _turn = self.changing.lock().await;
        if self.picked(persona).is_some() {
            self.pick(persona, None);
            let _ = self.persist();
        }
        if self.platform.sources.owns(persona, Slot::Voice) {
            return;
        }
        let _ = self.configure(persona, voice_off()).await;
    }

    /// Startup move of an existing PhantomOps contact: a Voice ID its server
    /// offers is kept and put on the server's models; any other is dropped and
    /// voice turned off. Fails when the engine refuses, so the move is tried
    /// again next startup.
    pub async fn adopt_platform_voice(&self, persona: &str, voices: &[String]) -> VoiceResult<()> {
        let _turn = self.changing.lock().await;
        let Some(picked) = self.picked(persona).filter(|voice| !voice.is_empty()) else {
            return Ok(());
        };
        if voices.contains(&picked) {
            return self.configure(persona, platform_voice(&picked)).await;
        }
        self.configure(persona, voice_off()).await?;
        self.pick(persona, None);
        self.persist()
    }

    /// One `desktop.voiceModels` request from the page.
    pub async fn handle(&self, method: &Value, params: &Value) -> Value {
        let result = match method.as_str() {
            Some("get") => Ok(self.get()),
            Some("providers") => self.providers().await,
            Some("check") => match DIRECTIONS
                .into_iter()
                .find(|direction| params["modality"] == direction.id())
            {
                Some(direction) => self.check(direction, &params["settings"]).await,
                None => Err("Unknown voice direction".into()),
            },
            Some("save") => self.save(params).await,
            Some("contact") => {
                self.contact(&params["pubkey"], params["wait"] == true)
                    .await
            }
            Some("setContact") => self.set_contact(&params["pubkey"], &params["voice"]).await,
            _ => Err("Unknown voice settings method".into()),
        };
        call_result_value(
            result.map_err(|error| CallError::new("voice_settings", error.to_string())),
        )
    }
}

fn or_no_answer(error: &CallError) -> &str {
    if error.message.is_empty() {
        "no answer"
    } else {
        &error.message
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::test_support::{cipher, no_keystore, FakeEngine, ALPHA, OPS};
    use std::path::Path;

    fn engine() -> Arc<FakeEngine> {
        FakeEngine::new(&[("alpha", "openrouter"), ("beta", "openrouter")])
    }

    fn form(model: &str, key: &str) -> Value {
        json!({
            "enabled": true, "provider": "openai-compatible",
            "baseUrl": "https://audio.example/v1", "model": model, "apiKey": key,
        })
    }

    fn settings() -> Value {
        json!({"tts": form("tts-a", "secret-value"), "stt": form("stt-a", "secret-value")})
    }

    async fn contact(voice: &VoiceModels, pubkey: &str) -> Value {
        voice.contact(&json!(pubkey), false).await.unwrap()
    }

    async fn set(voice: &VoiceModels, pubkey: &str, id: &str) -> Result<Value, String> {
        voice
            .set_contact(&json!(pubkey), &json!(id))
            .await
            .map_err(|error| error.to_string())
    }

    async fn save(voice: &VoiceModels, settings: Value) -> Result<Value, String> {
        voice.save(&settings).await.map_err(|e| e.to_string())
    }

    fn file_text(dir: &Path) -> String {
        cipher()
            .decrypt(&std::fs::read(dir.join("voice.enc")).unwrap())
            .unwrap()
    }

    #[tokio::test]
    async fn test_and_save_checks_both_directions_and_pushes_nothing() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let voice = engine.voice(dir.path());
        let saved = save(&voice, settings()).await.unwrap();
        let checks = engine.asked("voiceModels.check");
        assert_eq!(
            checks[0],
            json!({
                "modality": "tts", "provider": "openai-compatible",
                "baseUrl": "https://audio.example/v1", "apiKey": "secret-value", "model": "tts-a",
            })
        );
        assert_eq!(checks[1]["modality"], "stt");
        assert!(engine.configures().is_empty());
        assert_eq!(saved["applied"], 0);
        assert_eq!(saved["settings"], voice.get());
        assert_eq!(voice.get()["tts"]["voices"], json!(["alloy"]));
        assert_eq!(voice.get()["tts"]["hasKey"], true);
        assert!(!voice.get().to_string().contains("secret-value"));
        // An older build (rollback) iterates `overrides`: it is always there.
        assert!(file_text(dir.path()).ends_with(r#""overrides":{}}"#));
    }

    #[tokio::test]
    async fn refuses_bad_settings_before_changing_state() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let voice = engine.voice(dir.path());
        save(&voice, settings()).await.unwrap();
        let before = voice.get();
        let mut elsewhere = form("stt-a", "k");
        elsewhere["baseUrl"] = "https://other.example/v1".into();
        let stt = form("stt-a", "k");
        for (tts, stt, error) in [
            (form("tts-a", "k"), json!({"enabled": false}), "together"),
            (form("tts-a", "k"), elsewhere, "one provider"),
            (form("tts-a", "bad"), form("stt-a", "bad"), "verified"),
            (form("tts-z", "k"), stt.clone(), "current TTS model"),
            (form("", "k"), stt.clone(), "choose a TTS model"),
            (json!({"enabled": "yes"}), stt.clone(), INVALID_SETTINGS),
            (
                json!({"enabled": true, "provider": null}),
                stt.clone(),
                "Unsupported",
            ),
            (
                json!({"enabled": true, "model": 7}),
                stt,
                "Invalid voice model",
            ),
        ] {
            let refused = save(&voice, json!({"tts": tts, "stt": stt})).await;
            let refused = refused.unwrap_err();
            assert!(refused.contains(error), "{refused} / {error}");
        }
        assert_eq!(voice.get(), before);
    }

    #[tokio::test]
    async fn providers_lists_only_those_serving_both_directions() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let answer = engine
            .voice(dir.path())
            .handle(&json!("providers"), &json!({}))
            .await;
        assert_eq!(answer["value"].as_array().unwrap().len(), 1);
        assert_eq!(answer["value"][0]["id"], "openai");
    }

    #[tokio::test]
    async fn a_voice_id_turns_voice_on_for_its_persona_only_and_clearing_turns_it_off() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let voice = engine.voice(dir.path());
        assert_eq!(
            set(&voice, ALPHA, "alloy").await.unwrap_err(),
            "Turn on Voice Models in Settings first"
        );
        save(&voice, settings()).await.unwrap();
        assert_eq!(
            set(&voice, ALPHA, "alloy").await.unwrap(),
            json!({"persona": "alpha", "enabled": true, "voice": "alloy", "voices": ["alloy"]})
        );
        let slot = |direction: &str, model: &str| {
            json!({
                "enabled": true, "provider": "openai-compatible",
                "baseUrl": "https://audio.example/v1", "model": model, "apiKey": "secret-value",
                "keyEnv": format!("PHANTOMBOT_VOICE_{direction}_API_KEY"),
            })
        };
        let mut tts = slot("TTS", "tts-a");
        tts["voice"] = "alloy".into();
        assert_eq!(
            engine.configures(),
            [(
                "alpha".into(),
                json!({"voice": {"tts": tts, "stt": slot("STT", "stt-a")}})
            )]
        );
        assert!(set(&voice, ALPHA, "nope")
            .await
            .unwrap_err()
            .contains("does not offer"));
        set(&voice, ALPHA, "").await.unwrap();
        assert_eq!(engine.last_config(), json!({ "voice": voice_off() }));
    }

    #[tokio::test]
    async fn npub_phantoms_get_no_voice() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let voice = engine.voice(dir.path());
        save(&voice, settings()).await.unwrap();
        assert_eq!(
            set(&voice, OPS, "alloy").await.unwrap_err(),
            "Voice is only for Provider contacts"
        );
        assert_eq!(contact(&voice, OPS).await["persona"], Value::Null);
        for bad in [Value::Null, json!("AA"), json!("a".repeat(63))] {
            let refused = voice.contact(&bad, false).await.unwrap_err();
            assert_eq!(refused.to_string(), "Invalid contact");
        }
    }

    #[tokio::test]
    async fn a_later_save_updates_only_personas_with_a_voice_id() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let voice = engine.voice(dir.path());
        save(&voice, settings()).await.unwrap();
        set(&voice, ALPHA, "alloy").await.unwrap();
        engine.clear();
        let new_key = json!({"tts": form("tts-a", "new-key"), "stt": form("stt-a", "new-key")});
        assert_eq!(save(&voice, new_key).await.unwrap()["applied"], 1);
        assert_eq!(engine.configured(), ["alpha"]);
        assert_eq!(engine.last_config()["voice"]["tts"]["apiKey"], "new-key");
        // An empty key keeps the stored one, also after a restart.
        let voice = engine.voice(dir.path());
        let no_key = json!({"tts": form("tts-a", ""), "stt": form("stt-a", " ")});
        save(&voice, no_key).await.unwrap();
        assert_eq!(engine.last_config()["voice"]["tts"]["apiKey"], "new-key");

        let off = json!({"tts": {"enabled": false}, "stt": {"enabled": false}});
        save(&voice, off).await.unwrap();
        assert_eq!(engine.last_config(), json!({ "voice": voice_off() }));
        assert!(set(&voice, ALPHA, "alloy").await.is_err());
        // The pick survives the switch and a reload.
        let voice = engine.voice(dir.path());
        assert_eq!(contact(&voice, ALPHA).await["voice"], "alloy");
    }

    #[tokio::test]
    async fn a_model_change_drops_a_voice_id_the_new_model_does_not_offer() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let voice = engine.voice(dir.path());
        save(&voice, settings()).await.unwrap();
        set(&voice, ALPHA, "alloy").await.unwrap();
        engine.clear();
        let other = json!({"tts": form("tts-b", "k"), "stt": form("stt-a", "k")});
        let saved = save(&voice, other).await.unwrap();
        assert_eq!(saved["resets"], json!(["alpha"]));
        assert_eq!(saved["failures"], json!([]));
        assert_eq!(
            engine.configures(),
            [("alpha".into(), json!({ "voice": voice_off() }))]
        );
        for voice in [voice, engine.voice(dir.path())] {
            assert_eq!(contact(&voice, ALPHA).await["voice"], "");
        }
    }

    #[tokio::test]
    async fn a_channel_that_does_not_come_back_keeps_the_pick_and_says_so() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let voice = engine.voice(dir.path());
        save(&voice, settings()).await.unwrap();
        engine.script(|method, _| {
            (method == "persona.phantomchat.status").then(|| Ok(json!({"state": "failed"})))
        });
        assert_eq!(
            set(&voice, ALPHA, "alloy").await.unwrap_err(),
            "Voice settings saved; channel restart failed"
        );
        let voice = engine.voice(dir.path());
        assert_eq!(contact(&voice, ALPHA).await["voice"], "alloy");
    }

    #[tokio::test]
    async fn a_pick_the_engine_refuses_is_rolled_back() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let voice = engine.voice(dir.path());
        save(&voice, settings()).await.unwrap();
        engine.refuse("persona.configure", Some("alpha"), "configure failed");
        assert_eq!(
            set(&voice, ALPHA, "alloy").await.unwrap_err(),
            "configure failed"
        );
        engine.unscript();
        assert_eq!(contact(&voice, ALPHA).await["voice"], "");
    }

    #[tokio::test]
    async fn a_new_persona_drops_a_stale_pick_of_the_same_name() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let voice = engine.voice(dir.path());
        save(&voice, settings()).await.unwrap();
        set(&voice, ALPHA, "alloy").await.unwrap();
        engine.clear();
        voice.apply_new_persona("alpha").await;
        voice.apply_new_persona("brand").await;
        assert!(engine.configures().is_empty());
        let voice = engine.voice(dir.path());
        assert_eq!(contact(&voice, ALPHA).await["voice"], "");
    }

    #[tokio::test]
    async fn carries_an_older_files_per_contact_voices_over_never_remote_ones() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let mut tts = form("tts-a", "k");
        tts["voice"] = "alloy".into();
        tts["voices"] = json!(["alloy"]);
        let old = json!({
            "defaults": {"tts": tts, "stt": form("stt-a", "k")},
            "overrides": {
                "alpha": {"tts": {"endpoint": "x", "model": "tts-a", "voice": "alloy"}},
                "remote:x": {"tts": {"endpoint": "x", "model": "tts-a", "voice": "echo"}},
            },
        });
        let sealed = cipher().encrypt(&old.to_string()).unwrap();
        std::fs::write(dir.path().join("voice.enc"), sealed).unwrap();
        let voice = engine.voice(dir.path());
        assert_eq!(contact(&voice, ALPHA).await["voice"], "alloy");
        assert!(voice.get()["tts"].get("voice").is_none());
        assert_eq!(voice.picked("remote:x"), None);
    }

    #[tokio::test]
    async fn refuses_to_store_without_a_keystore() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let file = dir.path().join("voice.enc");
        let voice =
            VoiceModels::open(file.clone(), no_keystore(), engine.platform_models()).unwrap();
        assert_eq!(save(&voice, settings()).await.unwrap_err(), NO_STORAGE);
        assert_eq!(voice.get()["tts"]["enabled"], false);
        assert!(!file.exists());
    }

    /// Written by the TypeScript host with the app key `[7; 32]`.
    #[tokio::test]
    async fn opens_the_file_the_typescript_host_wrote() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let sealed = "AWrf9Q3tUgYk7klGwArsBaOv+Gr4tAbK4nBHZUCKamBfB/rAkzGvDWv0GjIZ3woWjZ+AnKbE/Tdt0mpGhsDvzKkyqTN4NCN8EcSRbDmyuMWRAbLy1qveg4XC4ANE8/b8Q+kknZxTglqqYnlgTIGQTQniHk/eO1LiSD12cyydP+qNKDB5kV+mdlGpEWD28T7K6Dj7EwmkkRjY14vcPdXpdALEl+pfv7jKvf+ZM5AXNW2NhEpcTg4JfYtMKjjeYAX72LQyICVMNHxBlka5MMVqD7Tex5ilOsFC5PpV65FDyi4kuiW/+1NfzeOf3pIHg6Q7NX/hHQHbeysTMKh6avOFTmZdfE/idWL0ClzEhMunw3nhiq9SFujTapcheaGMT/YkhuYx72CEqPMbSDCUxRX83Qa8FFoYK89YYQHXl7RAUQYfyhRydjo2qxO0p8ssOM7zg5W+H5eOQE3Rg7kBZTdAEgymXi+x3ve5eUcMXmdYk8pRr785cz3zGeMb/Np/V0/6EDkJlntu0I7zhUXtehwRyPB5fBSAZfqQGuB83cN+pH35Eoj2ZHpGO+D5JSMvvNiA0if0qg7lrbmKTBnnoZgfjTYM7lu0LFq9Klg6FV+A8eJWNog=";
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let file = dir.path().join("voice-models.enc");
        std::fs::write(&file, STANDARD.decode(sealed).unwrap()).unwrap();
        let cipher = Arc::new(crate::desktop::cipher::AppKeyCipher::new(Some(&[7; 32])));
        let voice =
            VoiceModels::open(file.clone(), cipher.clone(), engine.platform_models()).unwrap();
        assert_eq!(contact(&voice, ALPHA).await["voice"], "alloy");
        voice.apply_persona("alpha").await.unwrap();
        assert_eq!(engine.last_config()["voice"]["tts"]["apiKey"], "sk-voice");
        // And what is written back has the same layout.
        let text = |file: &Path| cipher.decrypt(&std::fs::read(file).unwrap()).unwrap();
        let before = text(&file);
        voice.persist().unwrap();
        assert_eq!(text(&file), before);
    }

    // PhantomOps contacts.

    fn ops_picker(voice: &str) -> Value {
        json!({
            "persona": "ops", "enabled": true, "voices": ["nova", "echo"], "voice": voice,
            "phantomops": true,
        })
    }

    #[tokio::test]
    async fn a_phantomops_contact_gets_the_server_voices_without_any_setup() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        let voice = engine.voice(dir.path());
        assert_eq!(contact(&voice, OPS).await, ops_picker(""));
        // One brain read decides it.
        assert_eq!(engine.asked("persona.brain").len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_server_gets_pending_first_then_the_last_answer() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        let voice = engine.voice(dir.path());
        engine.hold_server();
        let first = contact(&voice, OPS).await;
        assert_eq!(first["pending"], true);
        assert_eq!(first["enabled"], false);
        assert!(first.get("unavailable").is_none());
        // `wait` gets the answer the pending read is still waiting for.
        let wait = json!({"pubkey": OPS, "wait": true});
        let method = json!("contact");
        let waited = voice.handle(&method, &wait);
        let release = async {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            engine.release_server();
        };
        let (waited, ()) = tokio::join!(waited, release);
        assert_eq!(waited["value"], ops_picker(""));
        assert_eq!(engine.asked("persona.platformModels").len(), 1);

        // Now a slow server is served from the last answer, at once.
        engine.hold_server();
        engine.platform.lock().unwrap()["tts"]["voices"] = json!(["onyx"]);
        assert_eq!(contact(&voice, OPS).await, ops_picker(""));
        engine.release_server();
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        assert_eq!(contact(&voice, OPS).await["voices"], json!(["onyx"]));
    }

    #[tokio::test]
    async fn no_picker_always_says_why() {
        let tts = json!({"model": "t", "voices": ["nova"]});
        for (server, why) in [
            (
                json!({"status": "unavailable", "detail": "HTTP 502"}),
                "HTTP 502",
            ),
            (
                json!({"status": "available", "tts": tts}),
                "this PhantomOps server has no speech-to-text model",
            ),
            (
                json!({"status": "available", "stt": "w", "tts": {"model": "t", "voices": []}}),
                "this PhantomOps server has no voices",
            ),
        ] {
            let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
            *engine.platform.lock().unwrap() = server;
            let answer = contact(&engine.voice(dir.path()), OPS).await;
            assert_eq!(answer["unavailable"], why);
            assert_eq!(answer["enabled"], false);
            assert_eq!(answer["phantomops"], true);
        }
    }

    #[tokio::test]
    async fn a_provider_that_cannot_be_read_is_not_taken_for_an_app_wide_one() {
        for (method, why) in [
            (
                "persona.brain",
                "Could not read this contact's provider (bridge down)",
            ),
            (
                "platformModels.supported",
                "Could not check PhantomOps support (bridge down)",
            ),
        ] {
            let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
            engine.refuse(method, None, "bridge down");
            assert_eq!(
                contact(&engine.voice(dir.path()), OPS).await,
                json!({"persona": "ops", "enabled": false, "voices": [], "voice": "", "unavailable": why})
            );
        }
        // "Not supported" is an answer: app-wide Voice Models apply.
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        *engine.supported.lock().unwrap() = false;
        let answer = contact(&engine.voice(dir.path()), OPS).await;
        assert!(answer.get("unavailable").is_none());
        assert!(answer.get("phantomops").is_none());
    }

    #[tokio::test]
    async fn one_persona_that_cannot_identify_itself_does_not_hide_another() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        engine.refuse("persona.phantomchat.info", Some("plain"), "not running");
        let voice = engine.voice(dir.path());
        assert_eq!(contact(&voice, OPS).await, ops_picker(""));
        let nobody = voice.contact(&json!("d".repeat(64)), false).await;
        assert_eq!(
            nobody.unwrap_err().to_string(),
            "Could not identify this contact (plain: not running)"
        );
    }

    #[tokio::test]
    async fn a_phantomops_pick_runs_both_directions_on_the_server() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        let voice = engine.voice(dir.path());
        assert!(set(&voice, OPS, "alloy")
            .await
            .unwrap_err()
            .contains("does not offer"));
        assert!(engine.configures().is_empty());
        assert_eq!(set(&voice, OPS, "echo").await.unwrap(), ops_picker("echo"));
        assert_eq!(
            engine.last_config(),
            json!({ "voice": platform_voice("echo") })
        );

        // An app-wide save neither touches nor resets it.
        engine.clear();
        let saved = save(&voice, settings()).await.unwrap();
        assert_eq!(saved["resets"], json!([]));
        assert!(engine.configures().is_empty());
        assert_eq!(contact(&voice, OPS).await["voice"], "echo");

        set(&voice, OPS, "").await.unwrap();
        assert_eq!(engine.last_config(), json!({ "voice": voice_off() }));
        assert_eq!(contact(&voice, OPS).await["voice"], "");
    }

    #[tokio::test]
    async fn reset_persona_drops_the_pick_and_turns_voice_off() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), FakeEngine::with_ops());
        let voice = engine.voice(dir.path());
        set(&voice, OPS, "echo").await.unwrap();
        voice.reset_persona("ops").await;
        assert_eq!(engine.last_config(), json!({ "voice": voice_off() }));
        let voice = engine.voice(dir.path());
        assert_eq!(contact(&voice, OPS).await["voice"], "");
    }

    #[tokio::test]
    async fn an_unknown_request_is_refused() {
        let (dir, engine) = (tempfile::tempdir().unwrap(), engine());
        let voice = engine.voice(dir.path());
        for (method, params, message) in [
            ("nope", json!({}), "Unknown voice settings method"),
            ("check", json!({"modality": "x"}), "Unknown voice direction"),
        ] {
            assert_eq!(
                voice.handle(&json!(method), &params).await,
                json!({"ok": false, "error": {"code": "voice_settings", "message": message}})
            );
        }
        let discover = json!({"modality": "tts", "settings": form("", "k")});
        let found = voice.handle(&json!("check"), &discover).await;
        assert_eq!(found["value"]["voices"], json!(["alloy"]));
        assert!(engine.asked("voiceModels.check")[0].get("model").is_none());
    }
}
