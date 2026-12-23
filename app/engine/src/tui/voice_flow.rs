//! The Voice screen's configuration walkthrough (`src/tui/voiceFlow.ts`).
//!
//! The Voice screen picked a provider and saved it — and nothing else. For
//! `elevenlabs` and `openai-compatible` that wrote a provider with no key and
//! no voice: a phantom that looks configured and is mute on the first turn.
//! This module asks the questions the CLI asks (key, voice, model defaults)
//! and hands back exactly what `applyVoiceConfig` takes, so the two write the
//! same block.
//!
//! Every question is injected, so cancelling is a real answer at any step:
//! `None` anywhere means nothing is written.

use crate::js;
use crate::voice::{
    elevenlabs_defaults, normalize_open_ai_compatible_base_url, open_ai_compatible_defaults,
    open_ai_compatible_key_env, open_ai_compatible_provider_label, open_ai_voice_menu_options,
    ElevenLabsVoice, OpenAIAudioModality, OpenAIAudioModelOption, OpenAICompatibleVoice,
    OpenAIVoiceCheck, VoiceConfig, VoiceProvider, OPENAI_BASE_URL, OPENAI_COMPATIBLE_VOICE_KEY_ENV,
    OPENROUTER_BASE_URL, OTHER_AUDIO_MODEL, OTHER_VOICE,
};

// ---------------------------------------------------------------------------
// Questions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceOption {
    pub value: String,
    pub label: String,
    pub hint: Option<String>,
}

impl ChoiceOption {
    pub fn new(value: &str, label: &str, hint: Option<&str>) -> Self {
        ChoiceOption {
            value: value.to_string(),
            label: label.to_string(),
            hint: hint.map(str::to_string),
        }
    }
}

/// The Choose / Search screen's input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChooseInput {
    pub title: String,
    pub description: Option<String>,
    pub initial: Option<String>,
    pub options: Vec<ChoiceOption>,
}

/// The Ask screen's input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueInput {
    pub title: String,
    pub hint: Option<String>,
    pub masked: bool,
    pub initial: Option<String>,
    pub allow_empty: bool,
}

/// The Confirm screen's consequence panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Consequence {
    pub summary: String,
    pub detail: String,
    pub long_running: bool,
    pub restarts: bool,
}

/// The Confirm screen's input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmInput {
    pub title: String,
    pub consequence: Consequence,
    pub danger: bool,
}

/// Answer to the optional filterable-list question (`q.search?` in TS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchAnswer {
    /// This host has no search screen: the flow falls back to `choose`.
    Unsupported,
    /// The user picked a value, or `None` when they backed out.
    Answered(Option<String>),
}

/// The questions the flow needs: the Choose screen, the optional Search
/// screen, the Ask screen and the Confirm screen.
///
/// `confirm` answers `None` when the screen backed out — the TS flow checks
/// `use === undefined` and cancels the whole walkthrough.
pub trait VoiceQuestions {
    /// `q.choose` — `None` when the user backed out.
    fn choose(&mut self, input: ChooseInput) -> Option<String>;
    /// `q.value` — `None` when the user backed out.
    fn value(&mut self, input: ValueInput) -> Option<String>;
    /// `q.confirm` — `None` when the user backed out.
    fn confirm(&mut self, input: ConfirmInput) -> Option<bool>;
    /// `q.search` when the host has a filterable list; the default says the
    /// host has none and the flow asks with `choose` instead.
    fn search(&mut self, _input: ChooseInput) -> SearchAnswer {
        SearchAnswer::Unsupported
    }
}

// ---------------------------------------------------------------------------
// Deps
// ---------------------------------------------------------------------------

/// A credential already stored in this persona's vault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCredential {
    pub name: String,
    pub value: String,
    pub needs_write: bool,
}

/// One live key call's outcome, before anything is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyValidation {
    Ok,
    Err { error: String },
}

pub trait VoiceFlowDeps {
    /// The persona's current voice block, so nothing already answered is
    /// asked again.
    fn existing(&self) -> Option<&VoiceConfig>;
    /// Matching credential from this persona only. The value is never
    /// rendered.
    fn find_credential(
        &mut self,
        provider: VoiceProvider,
        base_url: Option<&str>,
    ) -> Option<StoredCredential>;
    /// One live call before the key is stored.
    fn validate_key(
        &mut self,
        provider: VoiceProvider,
        key: &str,
        base_url: Option<&str>,
    ) -> KeyValidation;
    /// Live model IDs for one audio direction; `[]` keeps typed fallback.
    fn probe_models(
        &mut self,
        key: &str,
        base_url: &str,
        modality: OpenAIAudioModality,
    ) -> Vec<OpenAIAudioModelOption>;
    /// The voices this TTS model actually accepts, asked live. `[]` means the
    /// endpoint would not say, and the caller falls back to the known list.
    /// Costs no TTS quota — the request is rejected before synthesis.
    fn probe_voices(&mut self, key: &str, base_url: &str, model: &str) -> Vec<String>;
    /// Prove ONE unproven (model, voice) pair. Only reached for a voice the
    /// live probe did not enumerate, so the common path never spends a
    /// synthesis.
    fn check_voice(
        &mut self,
        key: &str,
        base_url: &str,
        model: &str,
        voice: &str,
    ) -> OpenAIVoiceCheck;
}

// ---------------------------------------------------------------------------
// Result
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum VoiceFlowResult {
    /// What `applyVoiceConfig` takes. `api_key: None` leaves the stored key
    /// alone — it is NOT "clear the key".
    Configured {
        voice: Box<VoiceConfig>,
        api_key: Option<String>,
        /// Line for the notice bar, describing what was chosen.
        summary: String,
    },
    /// A configuration choice the provider refused — stated, never written.
    Rejected { rejected: String },
}

fn rejected(message: impl Into<String>) -> Option<VoiceFlowResult> {
    Some(VoiceFlowResult::Rejected {
        rejected: message.into(),
    })
}

fn plain_voice_config(provider: VoiceProvider) -> VoiceConfig {
    VoiceConfig {
        key_env: None,
        tts: None,
        stt: None,
        provider,
        elevenlabs: None,
        openai_compatible: None,
        azure_edge: None,
        stt_timeout_ms: None,
    }
}

/// Ask everything the provider needs. `None` means the user backed out;
/// `Rejected` means a live check failed and nothing was written.
pub fn configure_voice(
    persona: &str,
    provider: VoiceProvider,
    q: &mut dyn VoiceQuestions,
    deps: &mut dyn VoiceFlowDeps,
) -> Option<VoiceFlowResult> {
    if provider == VoiceProvider::None {
        return Some(VoiceFlowResult::Configured {
            voice: Box::new(plain_voice_config(VoiceProvider::None)),
            api_key: None,
            summary: "voice off".to_string(),
        });
    }

    if provider == VoiceProvider::AzureEdge {
        return rejected("Azure Edge TTS was removed; choose another provider");
    }

    if provider == VoiceProvider::OpenAiCompatible {
        return open_ai_compatible_flow(persona, q, deps);
    }

    // elevenlabs and openai both need a key. An existing one is offered back
    // rather than re-asked: retyping a working key to change a voice is the
    // fastest way to end up with a typo where a working credential was.
    let api_key = match ask_key(persona, provider, q, deps) {
        KeyAnswer::Cancelled => return None,
        KeyAnswer::Rejected(message) => return rejected(message),
        KeyAnswer::Key(key) => key,
    };

    let cur = deps
        .existing()
        .and_then(|c| c.elevenlabs.clone())
        .unwrap_or_else(elevenlabs_defaults);
    let voice_id = q.value(ValueInput {
        title: format!("ElevenLabs voice ID for {persona}"),
        hint: Some("from elevenlabs.io → Voices; empty keeps the current one".to_string()),
        masked: false,
        initial: Some(cur.voice_id.clone()),
        allow_empty: false,
    })?;
    let voice_id = if voice_id.is_empty() {
        cur.voice_id.clone()
    } else {
        voice_id
    };
    // A missing or empty API key leaves the stored one alone.
    let api_key = if api_key.is_empty() {
        None
    } else {
        Some(api_key)
    };
    Some(VoiceFlowResult::Configured {
        voice: Box::new(VoiceConfig {
            key_env: None,
            tts: None,
            stt: None,
            provider: VoiceProvider::ElevenLabs,
            elevenlabs: Some(ElevenLabsVoice {
                voice_id: voice_id.clone(),
                model_id: cur.model_id,
                stability: cur.stability,
                similarity_boost: cur.similarity_boost,
                style: cur.style,
            }),
            openai_compatible: None,
            azure_edge: None,
            stt_timeout_ms: None,
        }),
        api_key,
        summary: format!("elevenlabs · {voice_id}"),
    })
}

enum KeyAnswer {
    Cancelled,
    Rejected(String),
    Key(String),
}

/// The key question. Returns `""` to mean "keep the stored one", a string to
/// store, and `Cancelled` to cancel the whole flow.
fn ask_key(
    persona: &str,
    provider: VoiceProvider,
    q: &mut dyn VoiceQuestions,
    deps: &mut dyn VoiceFlowDeps,
) -> KeyAnswer {
    const LABEL: &str = "ElevenLabs";
    if let Some(stored) = deps.find_credential(provider, None) {
        let action = q.choose(ChooseInput {
            title: format!("{LABEL} key for {persona}"),
            description: None,
            initial: None,
            options: vec![
                ChoiceOption::new("keep", "Keep the stored key", None),
                ChoiceOption::new("replace", "Replace it", None),
            ],
        });
        let Some(action) = action else {
            return KeyAnswer::Cancelled;
        };
        if action == "keep" {
            return KeyAnswer::Key(if stored.needs_write {
                stored.value
            } else {
                String::new()
            });
        }
    }
    let Some(typed) = q.value(ValueInput {
        title: format!("{LABEL} API key for {persona}"),
        hint: Some("elevenlabs.io/app/settings/api-keys — checked before it is stored".to_string()),
        masked: true,
        initial: None,
        allow_empty: false,
    }) else {
        return KeyAnswer::Cancelled;
    };
    if typed.is_empty() {
        return KeyAnswer::Cancelled;
    }
    // Validated FIRST: a key that fails the live call never reaches the vault,
    // so "voice configured" cannot mean "mute on the first turn".
    match deps.validate_key(provider, &typed, None) {
        KeyValidation::Ok => KeyAnswer::Key(typed),
        KeyValidation::Err { error } => KeyAnswer::Rejected(error),
    }
}

fn open_ai_compatible_flow(
    persona: &str,
    q: &mut dyn VoiceQuestions,
    deps: &mut dyn VoiceFlowDeps,
) -> Option<VoiceFlowResult> {
    let existing_endpoint = deps.existing().and_then(|c| c.openai_compatible.clone());
    let cur = existing_endpoint
        .clone()
        .unwrap_or_else(open_ai_compatible_defaults);
    let base_answer = if let Some(existing) = &existing_endpoint {
        let endpoint_action = q.choose(ChooseInput {
            title: "OpenAI Compatible endpoint".to_string(),
            description: Some(
                "Keep the configured endpoint unless you intend to replace it.".to_string(),
            ),
            options: vec![
                ChoiceOption::new(
                    "keep",
                    &format!("Keep {}", existing.base_url),
                    Some("current"),
                ),
                ChoiceOption::new("change", "Change endpoint", None),
            ],
            initial: Some("keep".to_string()),
        })?;
        if endpoint_action == "keep" {
            existing.base_url.clone()
        } else {
            ask_open_ai_compatible_base_url(q, &existing.base_url)?
        }
    } else {
        ask_open_ai_compatible_base_url(q, &cur.base_url)?
    };
    if js::trim(&base_answer).is_empty() {
        return rejected("base URL is required");
    }
    let base_url = normalize_open_ai_compatible_base_url(&base_answer);
    let stored = deps.find_credential(VoiceProvider::OpenAiCompatible, Some(&base_url));
    let mut key = stored.as_ref().map(|s| s.value.clone());
    let mut key_env = match &stored {
        Some(s) => s.name.clone(),
        None => open_ai_compatible_key_env(&base_url).to_string(),
    };
    let mut needs_write = stored.as_ref().map(|s| s.needs_write).unwrap_or(false);
    if stored.is_some() {
        let use_stored = q.confirm(ConfirmInput {
            title: format!(
                "Use stored key for {}?",
                open_ai_compatible_provider_label(&base_url)
            ),
            consequence: Consequence {
                summary: "reuses this persona's stored credential".to_string(),
                detail: "The secret value is not displayed or copied from another persona."
                    .to_string(),
                long_running: false,
                restarts: false,
            },
            danger: false,
        });
        let use_stored = use_stored?;
        if !use_stored {
            key = None;
            // The offered name may also own model routing or embeddings. A
            // different voice key must not overwrite that shared credential.
            key_env = OPENAI_COMPATIBLE_VOICE_KEY_ENV.to_string();
        }
    }
    let key = match key {
        Some(k) if !k.is_empty() => k,
        _ => {
            let typed = q.value(ValueInput {
                title: format!(
                    "{} API key for {persona}",
                    open_ai_compatible_provider_label(&base_url)
                ),
                hint: Some("checked against the endpoint before it is stored".to_string()),
                masked: true,
                initial: None,
                allow_empty: false,
            })?;
            if js::trim(&typed).is_empty() {
                return rejected("key is required");
            }
            let typed = js::trim(&typed).to_string();
            if stored.is_none() {
                key_env = open_ai_compatible_key_env(&base_url).to_string();
            }
            needs_write = true;
            typed
        }
    };
    if let KeyValidation::Err { error } =
        deps.validate_key(VoiceProvider::OpenAiCompatible, &key, Some(&base_url))
    {
        return rejected(error);
    }

    let stt_catalog = deps.probe_models(&key, &base_url, OpenAIAudioModality::Transcription);
    let tts_catalog = deps.probe_models(&key, &base_url, OpenAIAudioModality::Speech);
    let stt_models: Vec<String> = stt_catalog.iter().map(|entry| entry.id.clone()).collect();
    let tts_models: Vec<String> = tts_catalog.iter().map(|entry| entry.id.clone()).collect();
    let same_endpoint = existing_endpoint
        .as_ref()
        .map(|existing| normalize_open_ai_compatible_base_url(&existing.base_url) == base_url)
        .unwrap_or(false);
    let stt_model = ask_audio_model(
        q,
        "Speech-to-text model",
        &stt_models,
        same_endpoint.then(|| cur.stt_model.clone()),
    )?;
    if stt_model.is_empty() {
        return rejected("STT model is required");
    }
    let tts_model = ask_audio_model(
        q,
        "Text-to-speech model",
        &tts_models,
        same_endpoint.then(|| cur.tts_model.clone()),
    )?;
    if tts_model.is_empty() {
        return rejected("TTS model is required");
    }
    let model = tts_model;
    let catalog_voices = tts_catalog
        .iter()
        .find(|entry| entry.id == model)
        .map(|entry| entry.voices.clone())
        .unwrap_or_default();
    let live = if catalog_voices.is_empty() {
        deps.probe_voices(&key, &base_url, &model)
    } else {
        catalog_voices
    };
    let menu = open_ai_voice_menu_options(&model, &live);
    let title = if live.is_empty() {
        format!("Voice — {model} (unverified)")
    } else {
        format!("Voice — {model}")
    };
    let mut options: Vec<ChoiceOption> = menu
        .iter()
        .map(|v| {
            let hint = if *v == cur.voice {
                Some("current")
            } else {
                None
            };
            ChoiceOption::new(v, v, hint)
        })
        .collect();
    options.push(ChoiceOption::new(
        OTHER_VOICE,
        "Other — type a voice name",
        Some("tested against the endpoint before it is saved"),
    ));
    let initial = if menu.contains(&cur.voice) {
        Some(cur.voice.clone())
    } else {
        menu.first().cloned()
    };
    let picked = q.choose(ChooseInput {
        title,
        description: None,
        initial,
        options,
    })?;
    let mut voice = picked;
    if voice == OTHER_VOICE {
        let typed = q.value(ValueInput {
            title: "Voice name".to_string(),
            hint: None,
            masked: false,
            initial: Some(cur.voice.clone()),
            allow_empty: false,
        })?;
        voice = js::trim(&typed).to_string();
    }
    if voice.is_empty() {
        return rejected("voice is required");
    }

    // A voice the endpoint just enumerated needs no further proof. Anything
    // else — hand-typed, or picked from the offline fallback because this
    // endpoint would not enumerate — is unproven, and saving it unproven is
    // how a persona ends up looking configured and being mute.
    if !live.contains(&voice) {
        if let OpenAIVoiceCheck::Rejected { error, supported } =
            deps.check_voice(&key, &base_url, &model, &voice)
        {
            let choices = if supported.is_empty() {
                String::new()
            } else {
                format!(" — {model} accepts: {}", supported.join(", "))
            };
            return rejected(format!("voice {voice} rejected: {error}{choices}"));
        }
    }

    Some(VoiceFlowResult::Configured {
        voice: Box::new(VoiceConfig {
            key_env: None,
            tts: None,
            stt: None,
            provider: VoiceProvider::OpenAiCompatible,
            elevenlabs: None,
            openai_compatible: Some(OpenAICompatibleVoice {
                base_url,
                key_env,
                stt_model,
                tts_model: model,
                voice: voice.clone(),
                speed: cur.speed,
            }),
            azure_edge: None,
            stt_timeout_ms: None,
        }),
        api_key: needs_write.then_some(key),
        summary: format!("openai-compatible · {voice}"),
    })
}

fn ask_open_ai_compatible_base_url(q: &mut dyn VoiceQuestions, initial: &str) -> Option<String> {
    q.value(ValueInput {
        title: "OpenAI Compatible base URL (include /v1)".to_string(),
        hint: Some(format!("{OPENAI_BASE_URL} · {OPENROUTER_BASE_URL}")),
        masked: false,
        initial: Some(initial.to_string()),
        allow_empty: false,
    })
}

fn ask_audio_model(
    q: &mut dyn VoiceQuestions,
    title: &str,
    live: &[String],
    current: Option<String>,
) -> Option<String> {
    if !live.is_empty() {
        let mut options: Vec<ChoiceOption> = live
            .iter()
            .map(|model| {
                let hint = if current.as_deref() == Some(model.as_str()) {
                    Some("current")
                } else {
                    None
                };
                ChoiceOption::new(model, model, hint)
            })
            .collect();
        options.push(ChoiceOption::new(
            OTHER_AUDIO_MODEL,
            "Other — type a model ID",
            Some("validated when the audio endpoint is used"),
        ));
        let initial = match current.as_deref() {
            Some(c) if live.iter().any(|m| m == c) => Some(c.to_string()),
            _ => live.first().cloned(),
        };
        let input = ChooseInput {
            title: title.to_string(),
            description: Some(
                "Select the model for this audio direction, or search by model ID.".to_string(),
            ),
            initial,
            options,
        };
        let picked = match q.search(input.clone()) {
            SearchAnswer::Unsupported => q.choose(input),
            SearchAnswer::Answered(answer) => answer,
        }?;
        if picked != OTHER_AUDIO_MODEL {
            return Some(picked);
        }
    }
    let typed = q.value(ValueInput {
        title: title.to_string(),
        hint: None,
        masked: false,
        initial: current.filter(|c| !c.is_empty()),
        allow_empty: false,
    })?;
    Some(js::trim(&typed).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    type PickFn = Box<dyn FnMut(&ChooseInput) -> Option<String>>;

    struct TestQuestions {
        values: VecDeque<Option<String>>,
        confirms: VecDeque<Option<bool>>,
        pick: Option<PickFn>,
        asked: Vec<String>,
        chooses: Vec<ChooseInput>,
        values_seen: Vec<ValueInput>,
        confirms_seen: Vec<ConfirmInput>,
        has_search: bool,
    }

    impl TestQuestions {
        fn new(values: &[&str]) -> Self {
            TestQuestions {
                values: values.iter().map(|v| Some(v.to_string())).collect(),
                confirms: VecDeque::new(),
                pick: None,
                asked: Vec::new(),
                chooses: Vec::new(),
                values_seen: Vec::new(),
                confirms_seen: Vec::new(),
                has_search: false,
            }
        }

        fn with_confirms(mut self, confirms: &[bool]) -> Self {
            self.confirms = confirms.iter().map(|b| Some(*b)).collect();
            self
        }

        fn with_pick(mut self, pick: impl FnMut(&ChooseInput) -> Option<String> + 'static) -> Self {
            self.pick = Some(Box::new(pick));
            self
        }

        fn with_search(mut self) -> Self {
            self.has_search = true;
            self
        }
    }

    impl VoiceQuestions for TestQuestions {
        fn choose(&mut self, input: ChooseInput) -> Option<String> {
            self.asked.push(input.title.clone());
            self.chooses.push(input.clone());
            if let Some(pick) = self.pick.as_mut() {
                return pick(&input);
            }
            input.options.first().map(|o| o.value.clone())
        }

        fn value(&mut self, input: ValueInput) -> Option<String> {
            self.asked.push(input.title.clone());
            self.values_seen.push(input);
            self.values.pop_front().flatten()
        }

        fn confirm(&mut self, input: ConfirmInput) -> Option<bool> {
            self.asked.push(input.title.clone());
            self.confirms_seen.push(input);
            self.confirms.pop_front().unwrap_or(Some(true))
        }

        fn search(&mut self, input: ChooseInput) -> SearchAnswer {
            if !self.has_search {
                return SearchAnswer::Unsupported;
            }
            self.asked.push(input.title.clone());
            self.chooses.push(input.clone());
            SearchAnswer::Answered(
                self.pick
                    .as_mut()
                    .map(|pick| pick(&input))
                    .unwrap_or_else(|| input.options.first().map(|o| o.value.clone())),
            )
        }
    }

    struct TestDeps {
        existing: Option<VoiceConfig>,
        credential: Option<StoredCredential>,
        validate_error: Option<String>,
        stt: Vec<OpenAIAudioModelOption>,
        tts: Vec<OpenAIAudioModelOption>,
        live_voices: Vec<String>,
        check: OpenAIVoiceCheck,
        validate_calls: Vec<(String, String)>, // (base_url or "", key)
        probe_log: Vec<String>,
        voice_probe: Option<(String, String)>, // (base_url, model)
        checks_seen: Vec<(String, String)>,    // (model, voice)
    }

    impl TestDeps {
        fn new() -> Self {
            TestDeps {
                existing: None,
                credential: None,
                validate_error: None,
                stt: Vec::new(),
                tts: Vec::new(),
                live_voices: Vec::new(),
                check: OpenAIVoiceCheck::Ok,
                validate_calls: Vec::new(),
                probe_log: Vec::new(),
                voice_probe: None,
                checks_seen: Vec::new(),
            }
        }
    }

    impl VoiceFlowDeps for TestDeps {
        fn existing(&self) -> Option<&VoiceConfig> {
            self.existing.as_ref()
        }

        fn find_credential(
            &mut self,
            _provider: VoiceProvider,
            _base_url: Option<&str>,
        ) -> Option<StoredCredential> {
            self.credential.clone()
        }

        fn validate_key(
            &mut self,
            _provider: VoiceProvider,
            key: &str,
            base_url: Option<&str>,
        ) -> KeyValidation {
            self.validate_calls
                .push((base_url.unwrap_or("").to_string(), key.to_string()));
            match &self.validate_error {
                Some(error) => KeyValidation::Err {
                    error: error.clone(),
                },
                None => KeyValidation::Ok,
            }
        }

        fn probe_models(
            &mut self,
            _key: &str,
            _base_url: &str,
            modality: OpenAIAudioModality,
        ) -> Vec<OpenAIAudioModelOption> {
            self.probe_log.push(modality.as_str().to_string());
            match modality {
                OpenAIAudioModality::Transcription => self.stt.clone(),
                OpenAIAudioModality::Speech => self.tts.clone(),
            }
        }

        fn probe_voices(&mut self, key: &str, base_url: &str, model: &str) -> Vec<String> {
            self.voice_probe = Some((base_url.to_string(), model.to_string()));
            let _ = key;
            self.live_voices.clone()
        }

        fn check_voice(
            &mut self,
            _key: &str,
            _base_url: &str,
            model: &str,
            voice: &str,
        ) -> OpenAIVoiceCheck {
            self.checks_seen
                .push((model.to_string(), voice.to_string()));
            self.check.clone()
        }
    }

    fn model(id: &str, voices: &[&str]) -> OpenAIAudioModelOption {
        OpenAIAudioModelOption {
            id: id.to_string(),
            voices: voices.iter().map(|v| v.to_string()).collect(),
        }
    }

    fn existing_openrouter() -> VoiceConfig {
        plain_voice_config(VoiceProvider::OpenAiCompatible)
    }

    fn stored(name: &str, value: &str, needs_write: bool) -> StoredCredential {
        StoredCredential {
            name: name.to_string(),
            value: value.to_string(),
            needs_write,
        }
    }

    #[test]
    fn collects_endpoint_independent_models_voice_and_key() {
        let mut q = TestQuestions::new(&[
            "https://openrouter.ai/api/v1/",
            "or-key",
            "openai/whisper-1",
            "openai/gpt-4o-mini-tts",
            "nova",
        ]);
        let mut deps = TestDeps::new();
        deps.live_voices = vec!["nova".to_string(), "shimmer".to_string()];
        let result = configure_voice(
            "phantom",
            VoiceProvider::OpenAiCompatible,
            &mut q,
            &mut deps,
        )
        .unwrap();
        assert_eq!(
            deps.validate_calls,
            vec![(
                "https://openrouter.ai/api/v1".to_string(),
                "or-key".to_string()
            )]
        );
        match result {
            VoiceFlowResult::Configured { voice, api_key, .. } => {
                let oc = voice.openai_compatible.unwrap();
                assert_eq!(oc.base_url, "https://openrouter.ai/api/v1");
                assert_eq!(oc.key_env, "OPENROUTER_API_KEY");
                assert_eq!(oc.stt_model, "openai/whisper-1");
                assert_eq!(oc.tts_model, "openai/gpt-4o-mini-tts");
                assert_eq!(oc.voice, "nova");
                assert_eq!(oc.speed, 1.0);
                assert_eq!(api_key.as_deref(), Some("or-key"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn offers_a_matching_stored_key_without_displaying_it() {
        let mut q =
            TestQuestions::new(&["https://openrouter.ai/api/v1", "whisper", "tts", "coral"]);
        let mut deps = TestDeps::new();
        deps.credential = Some(stored("OPENROUTER_API_KEY", "secret-never-rendered", false));
        let result = configure_voice(
            "phantom",
            VoiceProvider::OpenAiCompatible,
            &mut q,
            &mut deps,
        )
        .unwrap();
        assert!(q
            .asked
            .contains(&"Use stored key for OpenRouter?".to_string()));
        assert!(!q.asked.join("\n").contains("secret-never-rendered"));
        match result {
            VoiceFlowResult::Configured { api_key, .. } => assert_eq!(api_key, None),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn keeps_the_configured_endpoint_by_default_without_opening_the_url_prompt() {
        let mut q = TestQuestions::new(&[]).with_pick(|input| {
            if input.title == "OpenAI Compatible endpoint" {
                Some("keep".to_string())
            } else {
                input.options.first().map(|o| o.value.clone())
            }
        });
        let mut deps = TestDeps::new();
        deps.existing = Some(VoiceConfig {
            openai_compatible: Some(OpenAICompatibleVoice {
                base_url: "https://openrouter.ai/api/v1".to_string(),
                key_env: "OPENROUTER_API_KEY".to_string(),
                stt_model: "openai/whisper-1".to_string(),
                tts_model: "x-ai/grok-voice-tts-1.0".to_string(),
                voice: "leo".to_string(),
                speed: 1.0,
            }),
            ..existing_openrouter()
        });
        deps.credential = Some(stored("OPENROUTER_API_KEY", "stored-key", false));
        deps.stt = vec![model("openai/whisper-1", &[])];
        deps.tts = vec![model("x-ai/grok-voice-tts-1.0", &["leo"])];

        // The flow picks STT and TTS from their menus (first option), then the
        // voice menu also picks its first option ("leo" is the only live voice).
        let result = configure_voice(
            "phantom",
            VoiceProvider::OpenAiCompatible,
            &mut q,
            &mut deps,
        )
        .unwrap();
        let endpoint = q
            .chooses
            .iter()
            .find(|c| c.title == "OpenAI Compatible endpoint")
            .unwrap();
        assert_eq!(endpoint.initial.as_deref(), Some("keep"));
        assert_eq!(
            endpoint
                .options
                .iter()
                .map(|o| o.label.as_str())
                .collect::<Vec<_>>(),
            vec!["Keep https://openrouter.ai/api/v1", "Change endpoint"]
        );
        assert!(!q
            .values_seen
            .iter()
            .any(|v| v.title == "OpenAI Compatible base URL (include /v1)"));
        match result {
            VoiceFlowResult::Configured { voice, .. } => assert_eq!(
                voice.openai_compatible.unwrap().base_url,
                "https://openrouter.ai/api/v1"
            ),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn prefills_the_configured_url_when_changing_endpoint() {
        let mut q = TestQuestions::new(&["https://audio.example.test/v1/", "replacement-key"])
            .with_pick(|input| {
                if input.title == "OpenAI Compatible endpoint" {
                    Some("change".to_string())
                } else {
                    input.options.first().map(|o| o.value.clone())
                }
            });
        let mut deps = TestDeps::new();
        deps.existing = Some(VoiceConfig {
            openai_compatible: Some(OpenAICompatibleVoice {
                base_url: "https://openrouter.ai/api/v1".to_string(),
                key_env: "OPENROUTER_API_KEY".to_string(),
                stt_model: "openai/whisper-1".to_string(),
                tts_model: "x-ai/grok-voice-tts-1.0".to_string(),
                voice: "leo".to_string(),
                speed: 1.0,
            }),
            ..existing_openrouter()
        });
        deps.stt = vec![model("vendor/stt", &[])];
        deps.tts = vec![model("vendor/tts", &["new-voice"])];

        let result = configure_voice(
            "phantom",
            VoiceProvider::OpenAiCompatible,
            &mut q,
            &mut deps,
        )
        .unwrap();
        let url_prompt = q
            .values_seen
            .iter()
            .find(|v| v.title == "OpenAI Compatible base URL (include /v1)")
            .unwrap();
        assert_eq!(
            url_prompt.initial.as_deref(),
            Some("https://openrouter.ai/api/v1")
        );
        match result {
            VoiceFlowResult::Configured { voice, api_key, .. } => {
                let oc = voice.openai_compatible.unwrap();
                assert_eq!(oc.base_url, "https://audio.example.test/v1");
                assert_eq!(oc.key_env, "PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY");
                assert_eq!(oc.stt_model, "vendor/stt");
                assert_eq!(oc.tts_model, "vendor/tts");
                assert_eq!(oc.voice, "new-voice");
                assert_eq!(api_key.as_deref(), Some("replacement-key"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn declining_a_shared_stored_key_writes_the_replacement_to_a_voice_only_slot() {
        let mut q = TestQuestions::new(&[
            "https://openrouter.ai/api/v1",
            "voice-only-key",
            "whisper",
            "tts",
            "coral",
        ])
        .with_confirms(&[false]);
        let mut deps = TestDeps::new();
        deps.credential = Some(stored(
            "OPENROUTER_API_KEY",
            "routing-key-must-survive",
            false,
        ));

        let result = configure_voice(
            "phantom",
            VoiceProvider::OpenAiCompatible,
            &mut q,
            &mut deps,
        )
        .unwrap();
        match result {
            VoiceFlowResult::Configured { voice, api_key, .. } => {
                let oc = voice.openai_compatible.unwrap();
                assert_eq!(oc.key_env, "PHANTOMBOT_VOICE_OPENAI_COMPATIBLE_API_KEY");
                assert_eq!(api_key.as_deref(), Some("voice-only-key"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn rejects_the_retired_azure_provider() {
        let mut q = TestQuestions::new(&[]);
        let mut deps = TestDeps::new();
        let result = configure_voice("phantom", VoiceProvider::AzureEdge, &mut q, &mut deps);
        assert_eq!(
            result,
            Some(VoiceFlowResult::Rejected {
                rejected: "Azure Edge TTS was removed; choose another provider".to_string()
            })
        );
    }

    #[test]
    fn offers_separate_live_stt_and_tts_catalogues_from_one_endpoint() {
        let mut q =
            TestQuestions::new(&["https://openrouter.ai/api/v1", "or-key"]).with_pick(|input| {
                let values: Vec<&str> = input.options.iter().map(|o| o.value.as_str()).collect();
                if values.contains(&"openai/whisper-1") {
                    return Some("openai/whisper-1".to_string());
                }
                if values.contains(&"deepgram/aura-2") {
                    return Some("deepgram/aura-2".to_string());
                }
                Some("aura-2-beatrix-nl".to_string())
            });
        let mut deps = TestDeps::new();
        deps.stt = vec![model("openai/whisper-1", &[])];
        deps.tts = vec![model("deepgram/aura-2", &[])];
        deps.live_voices = vec!["aura-2-beatrix-nl".to_string()];

        let result = configure_voice(
            "phantom",
            VoiceProvider::OpenAiCompatible,
            &mut q,
            &mut deps,
        )
        .unwrap();
        let mut seen = deps.probe_log.clone();
        seen.sort();
        assert_eq!(seen, vec!["speech", "transcription"]);
        let audio_menus: Vec<&ChooseInput> = q
            .chooses
            .iter()
            .filter(|c| c.title == "Speech-to-text model" || c.title == "Text-to-speech model")
            .collect();
        assert_eq!(audio_menus.len(), 2);
        assert_eq!(
            audio_menus[0]
                .options
                .iter()
                .map(|o| o.value.as_str())
                .collect::<Vec<_>>(),
            vec!["openai/whisper-1", "__other_audio_model__"]
        );
        assert_eq!(
            audio_menus[1]
                .options
                .iter()
                .map(|o| o.value.as_str())
                .collect::<Vec<_>>(),
            vec!["deepgram/aura-2", "__other_audio_model__"]
        );
        match result {
            VoiceFlowResult::Configured { voice, .. } => {
                let oc = voice.openai_compatible.unwrap();
                assert_eq!(oc.base_url, "https://openrouter.ai/api/v1");
                assert_eq!(oc.stt_model, "openai/whisper-1");
                assert_eq!(oc.tts_model, "deepgram/aura-2");
                assert_eq!(oc.voice, "aura-2-beatrix-nl");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn offers_the_models_live_voices_and_spends_no_synthesis_on_them() {
        let mut q =
            TestQuestions::new(&["https://api.openai.com/v1", "sk-test", "whisper-1", "tts-1"])
                .with_pick(|input| {
                    // Pick the second option of the voice menu (nova) when it appears.
                    let values: Vec<&str> =
                        input.options.iter().map(|o| o.value.as_str()).collect();
                    if values.contains(&"nova") {
                        return Some("nova".to_string());
                    }
                    input.options.first().map(|o| o.value.clone())
                });
        let mut deps = TestDeps::new();
        deps.live_voices = vec!["echo".to_string(), "nova".to_string()];

        let result = configure_voice(
            "phantom",
            VoiceProvider::OpenAiCompatible,
            &mut q,
            &mut deps,
        )
        .unwrap();
        assert_eq!(
            deps.voice_probe,
            Some(("https://api.openai.com/v1".to_string(), "tts-1".to_string()))
        );
        let menu = q
            .chooses
            .iter()
            .find(|c| c.title.starts_with("Voice — "))
            .unwrap();
        assert_eq!(
            menu.options
                .iter()
                .map(|o| o.value.as_str())
                .collect::<Vec<_>>(),
            vec!["echo", "nova", "__other__"]
        );
        assert!(deps.checks_seen.is_empty());
        match result {
            VoiceFlowResult::Configured { voice, .. } => {
                assert_eq!(voice.openai_compatible.unwrap().voice, "nova")
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn prefers_voices_published_on_the_selected_model_catalogue_row() {
        let mut q =
            TestQuestions::new(&["https://openrouter.ai/api/v1", "or-key"]).with_pick(|input| {
                let values: Vec<&str> = input.options.iter().map(|o| o.value.as_str()).collect();
                if values.contains(&"openai/whisper-1") {
                    return Some("openai/whisper-1".to_string());
                }
                if values.contains(&"x-ai/grok-voice-tts-1.0") {
                    return Some("x-ai/grok-voice-tts-1.0".to_string());
                }
                Some("leo".to_string())
            });
        let mut deps = TestDeps::new();
        deps.stt = vec![model("openai/whisper-1", &[])];
        deps.tts = vec![model(
            "x-ai/grok-voice-tts-1.0",
            &["eve", "ara", "rex", "sal", "leo"],
        )];

        let result = configure_voice(
            "phantom",
            VoiceProvider::OpenAiCompatible,
            &mut q,
            &mut deps,
        )
        .unwrap();
        let menu = q
            .chooses
            .iter()
            .find(|c| c.title.starts_with("Voice — "))
            .unwrap();
        assert_eq!(
            menu.options
                .iter()
                .map(|o| o.value.as_str())
                .collect::<Vec<_>>(),
            vec!["ara", "eve", "leo", "rex", "sal", "__other__"]
        );
        assert!(deps.voice_probe.is_none());
        assert!(deps.checks_seen.is_empty());
        match result {
            VoiceFlowResult::Configured { voice, .. } => {
                assert_eq!(voice.openai_compatible.unwrap().voice, "leo")
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn falls_back_to_the_known_list_and_proves_the_pick() {
        let mut q =
            TestQuestions::new(&["https://api.openai.com/v1", "sk-test", "whisper-1", "tts-1"]);
        let mut deps = TestDeps::new();
        let result = configure_voice(
            "phantom",
            VoiceProvider::OpenAiCompatible,
            &mut q,
            &mut deps,
        )
        .unwrap();
        let menu = q
            .chooses
            .iter()
            .find(|c| c.title.starts_with("Voice — "))
            .unwrap();
        assert!(menu.title.contains("unverified"));
        for forbidden in ["ballad", "cedar", "marin", "verse"] {
            assert!(!menu.options.iter().any(|o| o.value == forbidden));
        }
        assert_eq!(
            deps.checks_seen,
            vec![("tts-1".to_string(), "alloy".to_string())]
        );
        match result {
            VoiceFlowResult::Configured { voice, .. } => {
                assert_eq!(voice.openai_compatible.unwrap().voice, "alloy")
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_rejected_voice_is_stated_with_the_real_choices_and_nothing_is_written() {
        let mut q =
            TestQuestions::new(&["https://api.openai.com/v1", "sk-test", "whisper-1", "tts-1"]);
        let mut deps = TestDeps::new();
        deps.check = OpenAIVoiceCheck::Rejected {
            error: "HTTP 400: Invalid value: 'alloy'.".to_string(),
            supported: vec!["aura-1".to_string(), "aura-2".to_string()],
        };
        let result = configure_voice(
            "phantom",
            VoiceProvider::OpenAiCompatible,
            &mut q,
            &mut deps,
        )
        .unwrap();
        assert_eq!(
            result,
            VoiceFlowResult::Rejected {
                rejected: "voice alloy rejected: HTTP 400: Invalid value: 'alloy'. — tts-1 accepts: aura-1, aura-2".to_string()
            }
        );
    }

    #[test]
    fn a_hand_typed_voice_is_proven_and_the_menu_sentinel_is_never_persisted() {
        let mut q = TestQuestions::new(&[
            "https://api.openai.com/v1",
            "sk-test",
            "whisper-1",
            "tts-1",
            "aura-asteria",
        ])
        .with_pick(|input| {
            if input.title.starts_with("Voice — ") {
                return input.options.last().map(|o| o.value.clone());
            }
            input.options.first().map(|o| o.value.clone())
        });
        let mut deps = TestDeps::new();
        deps.live_voices = vec!["echo".to_string(), "nova".to_string()];
        let result = configure_voice(
            "phantom",
            VoiceProvider::OpenAiCompatible,
            &mut q,
            &mut deps,
        )
        .unwrap();
        assert_eq!(
            deps.checks_seen,
            vec![("tts-1".to_string(), "aura-asteria".to_string())]
        );
        match result {
            VoiceFlowResult::Configured { voice, summary, .. } => {
                assert_eq!(voice.openai_compatible.unwrap().voice, "aura-asteria");
                assert!(!summary.contains("__other__"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn backing_out_of_the_voice_menu_writes_nothing() {
        let mut q =
            TestQuestions::new(&["https://api.openai.com/v1", "sk-test", "whisper-1", "tts-1"])
                .with_pick(|input| {
                    if input.title.starts_with("Voice — ") {
                        return None;
                    }
                    input.options.first().map(|o| o.value.clone())
                });
        let mut deps = TestDeps::new();
        deps.live_voices = vec!["nova".to_string()];
        assert_eq!(
            configure_voice(
                "phantom",
                VoiceProvider::OpenAiCompatible,
                &mut q,
                &mut deps
            ),
            None
        );
    }

    // --- elevenlabs ---------------------------------------------------------

    #[test]
    fn voice_off_returns_the_none_provider() {
        let mut q = TestQuestions::new(&[]);
        let mut deps = TestDeps::new();
        let result = configure_voice("phantom", VoiceProvider::None, &mut q, &mut deps).unwrap();
        assert_eq!(
            result,
            VoiceFlowResult::Configured {
                voice: Box::new(plain_voice_config(VoiceProvider::None)),
                api_key: None,
                summary: "voice off".to_string(),
            }
        );
    }

    #[test]
    fn elevenlabs_validates_the_key_and_asks_for_a_voice_id() {
        let mut q = TestQuestions::new(&["el-key", ""]);
        let mut deps = TestDeps::new();
        let result =
            configure_voice("phantom", VoiceProvider::ElevenLabs, &mut q, &mut deps).unwrap();
        assert_eq!(
            deps.validate_calls,
            vec![(String::new(), "el-key".to_string())]
        );
        let defaults = elevenlabs_defaults();
        match result {
            VoiceFlowResult::Configured {
                voice,
                api_key,
                summary,
            } => {
                assert_eq!(voice.provider, VoiceProvider::ElevenLabs);
                let el = voice.elevenlabs.unwrap();
                // Empty voice id keeps the current (default) one.
                assert_eq!(el.voice_id, defaults.voice_id);
                assert_eq!(el.model_id, defaults.model_id);
                assert_eq!(api_key.as_deref(), Some("el-key"));
                assert_eq!(summary, format!("elevenlabs · {}", defaults.voice_id));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn elevenlabs_keeps_a_stored_key_without_rewriting_it() {
        let mut q = TestQuestions::new(&["custom-voice-id"]);
        let mut deps = TestDeps::new();
        deps.credential = Some(stored("PHANTOMBOT_ELEVENLABS_API_KEY", "vault-key", false));
        let result =
            configure_voice("phantom", VoiceProvider::ElevenLabs, &mut q, &mut deps).unwrap();
        match result {
            VoiceFlowResult::Configured {
                voice,
                api_key,
                summary,
            } => {
                assert_eq!(api_key, None);
                assert_eq!(voice.elevenlabs.unwrap().voice_id, "custom-voice-id");
                assert_eq!(summary, "elevenlabs · custom-voice-id");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn elevenlabs_rewrites_the_stored_key_when_needs_write() {
        let mut q = TestQuestions::new(&["custom-voice-id"]);
        let mut deps = TestDeps::new();
        deps.credential = Some(stored("PHANTOMBOT_ELEVENLABS_API_KEY", "vault-key", true));
        let result =
            configure_voice("phantom", VoiceProvider::ElevenLabs, &mut q, &mut deps).unwrap();
        match result {
            VoiceFlowResult::Configured { api_key, .. } => {
                assert_eq!(api_key.as_deref(), Some("vault-key"))
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn elevenlabs_rejects_a_key_that_fails_the_live_call() {
        let mut q = TestQuestions::new(&["bad-key", "voice-id"]);
        let mut deps = TestDeps::new();
        deps.validate_error = Some("HTTP 401: invalid API key".to_string());
        assert_eq!(
            configure_voice("phantom", VoiceProvider::ElevenLabs, &mut q, &mut deps),
            Some(VoiceFlowResult::Rejected {
                rejected: "HTTP 401: invalid API key".to_string()
            })
        );
    }

    #[test]
    fn elevenlabs_cancelling_the_key_question_writes_nothing() {
        let mut q = TestQuestions::new(&[]);
        let mut deps = TestDeps::new();
        assert_eq!(
            configure_voice("phantom", VoiceProvider::ElevenLabs, &mut q, &mut deps),
            None
        );
    }

    #[test]
    fn openai_compatible_rejects_empty_base_url_and_empty_key() {
        let mut q = TestQuestions::new(&["  "]);
        let mut deps = TestDeps::new();
        assert_eq!(
            configure_voice(
                "phantom",
                VoiceProvider::OpenAiCompatible,
                &mut q,
                &mut deps
            ),
            Some(VoiceFlowResult::Rejected {
                rejected: "base URL is required".to_string()
            })
        );

        let mut q = TestQuestions::new(&["https://api.openai.com/v1", "   "]);
        let mut deps = TestDeps::new();
        assert_eq!(
            configure_voice(
                "phantom",
                VoiceProvider::OpenAiCompatible,
                &mut q,
                &mut deps
            ),
            Some(VoiceFlowResult::Rejected {
                rejected: "key is required".to_string()
            })
        );
    }

    #[test]
    fn openai_compatible_uses_search_screen_when_the_host_has_one() {
        let mut q = TestQuestions::new(&["https://api.openai.com/v1", "sk-test"])
            .with_search()
            .with_pick(|input| {
                let values: Vec<&str> = input.options.iter().map(|o| o.value.as_str()).collect();
                if values.contains(&"whisper-1") {
                    return Some("whisper-1".to_string());
                }
                if values.contains(&"tts-1") {
                    return Some("tts-1".to_string());
                }
                input.options.first().map(|o| o.value.clone())
            });
        let mut deps = TestDeps::new();
        deps.stt = vec![model("whisper-1", &[])];
        deps.tts = vec![model("tts-1", &["alloy"])];
        let result = configure_voice(
            "phantom",
            VoiceProvider::OpenAiCompatible,
            &mut q,
            &mut deps,
        )
        .unwrap();
        match result {
            VoiceFlowResult::Configured { voice, .. } => {
                let oc = voice.openai_compatible.unwrap();
                assert_eq!(oc.stt_model, "whisper-1");
                assert_eq!(oc.tts_model, "tts-1");
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
