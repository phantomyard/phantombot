//! Which Pi providers can fill a specialized model slot (`voice`,
//! `embeddings`), and how (`src/lib/specializedProviders.ts`).
//!
//! Every entry is a provider that really offers that model type on an
//! OpenAI-shaped API, so it runs on the existing `openai-compatible`
//! transport with a FIXED base URL: the caller picks the provider, never the
//! host a key is sent to. A provider that offers no model of a type is
//! absent from that type's list (model type filtering).
//!
//! `models` is the fallback list shown when the provider's live `/models`
//! carries no type metadata (OpenAI, Mistral, Groq list ids only). Live lists
//! win whenever they are non-empty.
//!
//! Configs never store a preset id: `persona.configure` writes
//! `provider = "openai-compatible"` plus the preset's base URL, so the
//! runtime, the TUI and older engines read it unchanged. Unrouted: the
//! wizard/TUI consumers call these once the voice and embeddings config are
//! typed in Rust.

/// A voice modality a preset can offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceModality {
    Tts,
    Stt,
}

impl VoiceModality {
    pub fn id(self) -> &'static str {
        match self {
            VoiceModality::Tts => "tts",
            VoiceModality::Stt => "stt",
        }
    }
}

/// One voice preset (`VoicePreset`). `tts`/`stt` are `None` when the provider
/// does not offer that modality at all, `Some(&[])` when it offers it but
/// publishes no fallback ids (the live list is the catalogue).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoicePreset {
    pub id: &'static str,
    pub label: &'static str,
    pub base_url: &'static str,
    pub tts: Option<&'static [&'static str]>,
    pub stt: Option<&'static [&'static str]>,
}

impl VoicePreset {
    /// `preset.models[modality]`: `None` when the modality is not offered.
    pub fn models_for(&self, modality: VoiceModality) -> Option<&'static [&'static str]> {
        match modality {
            VoiceModality::Tts => self.tts,
            VoiceModality::Stt => self.stt,
        }
    }

    pub fn offers(&self, modality: VoiceModality) -> bool {
        self.models_for(modality).is_some()
    }
}

/// One embeddings preset (`EmbeddingsPreset`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddingsPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub base_url: &'static str,
    pub models: &'static [&'static str],
}

const OPENAI_VOICE_TTS: &[&str] = &["gpt-4o-mini-tts", "tts-1", "tts-1-hd"];
const OPENAI_VOICE_STT: &[&str] = &["gpt-4o-transcribe", "gpt-4o-mini-transcribe", "whisper-1"];
const GROQ_VOICE_STT: &[&str] = &["whisper-large-v3-turbo", "whisper-large-v3"];
const MISTRAL_VOICE_STT: &[&str] = &["voxtral-mini-latest"];

/// OpenRouter tags its audio models (`output_modalities=speech|transcription`),
/// so the live list is the catalogue: both modalities are offered, with an
/// empty fallback.
const EMPTY_MODELS: &[&str] = &[];

pub const VOICE_PRESETS: &[VoicePreset] = &[
    VoicePreset {
        id: "openai",
        label: "OpenAI",
        base_url: "https://api.openai.com/v1",
        tts: Some(OPENAI_VOICE_TTS),
        stt: Some(OPENAI_VOICE_STT),
    },
    VoicePreset {
        id: "openrouter",
        label: "OpenRouter",
        base_url: "https://openrouter.ai/api/v1",
        tts: Some(EMPTY_MODELS),
        stt: Some(EMPTY_MODELS),
    },
    VoicePreset {
        id: "groq",
        label: "Groq",
        base_url: "https://api.groq.com/openai/v1",
        tts: None,
        stt: Some(GROQ_VOICE_STT),
    },
    VoicePreset {
        id: "mistral",
        label: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        tts: None,
        stt: Some(MISTRAL_VOICE_STT),
    },
];

const OPENAI_EMBEDDINGS: &[&str] = &["text-embedding-3-small", "text-embedding-3-large"];
const MISTRAL_EMBEDDINGS: &[&str] = &["mistral-embed"];

pub const EMBEDDINGS_PRESETS: &[EmbeddingsPreset] = &[
    EmbeddingsPreset {
        id: "openai",
        label: "OpenAI",
        base_url: "https://api.openai.com/v1",
        models: OPENAI_EMBEDDINGS,
    },
    EmbeddingsPreset {
        id: "openrouter",
        label: "OpenRouter",
        base_url: "https://openrouter.ai/api/v1",
        models: EMPTY_MODELS,
    },
    EmbeddingsPreset {
        id: "mistral",
        label: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        models: MISTRAL_EMBEDDINGS,
    },
    EmbeddingsPreset {
        id: "together",
        label: "Together AI",
        base_url: "https://api.together.xyz/v1",
        models: EMPTY_MODELS,
    },
    EmbeddingsPreset {
        id: "fireworks",
        label: "Fireworks",
        base_url: "https://api.fireworks.ai/inference/v1",
        models: EMPTY_MODELS,
    },
];

/// `voicePreset(id)`: id equality, as the TS `p.id === id` check.
pub fn voice_preset(id: Option<&str>) -> Option<&'static VoicePreset> {
    let id = id?;
    VOICE_PRESETS.iter().find(|p| p.id == id)
}

/// `embeddingsPreset(id)`.
pub fn embeddings_preset(id: Option<&str>) -> Option<&'static EmbeddingsPreset> {
    let id = id?;
    EMBEDDINGS_PRESETS.iter().find(|p| p.id == id)
}

/// `trimUrl` (specializedProviders.ts): JS `trim()` then strip trailing `/`.
fn trim_url(u: &str) -> String {
    crate::js::trim(u).trim_end_matches('/').to_string()
}

/// `voicePresetForBaseUrl(baseUrl)`: the preset a stored openai-compatible
/// base URL belongs to, if any.
pub fn voice_preset_for_base_url(base_url: Option<&str>) -> Option<&'static VoicePreset> {
    let base_url = base_url?;
    if base_url.is_empty() {
        return None;
    }
    let trimmed = trim_url(base_url);
    VOICE_PRESETS.iter().find(|p| p.base_url == trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_presets_match_the_ts_table() {
        assert_eq!(VOICE_PRESETS.len(), 4);
        let ids: Vec<&str> = VOICE_PRESETS.iter().map(|p| p.id).collect();
        assert_eq!(ids, ["openai", "openrouter", "groq", "mistral"]);
        let openai = voice_preset(Some("openai")).unwrap();
        assert_eq!(openai.label, "OpenAI");
        assert_eq!(openai.base_url, "https://api.openai.com/v1");
        assert_eq!(
            openai.models_for(VoiceModality::Tts),
            Some(["gpt-4o-mini-tts", "tts-1", "tts-1-hd"].as_slice())
        );
        assert_eq!(
            openai.models_for(VoiceModality::Stt),
            Some(["gpt-4o-transcribe", "gpt-4o-mini-transcribe", "whisper-1"].as_slice())
        );
        assert_eq!(
            voice_preset(Some("openrouter"))
                .unwrap()
                .models_for(VoiceModality::Tts),
            Some([].as_slice())
        );
        assert!(voice_preset(Some("openrouter"))
            .unwrap()
            .offers(VoiceModality::Stt));
        let groq = voice_preset(Some("groq")).unwrap();
        assert!(!groq.offers(VoiceModality::Tts));
        assert_eq!(
            groq.models_for(VoiceModality::Stt),
            Some(["whisper-large-v3-turbo", "whisper-large-v3"].as_slice())
        );
        let mistral = voice_preset(Some("mistral")).unwrap();
        assert!(!mistral.offers(VoiceModality::Tts));
        assert_eq!(
            mistral.models_for(VoiceModality::Stt),
            Some(["voxtral-mini-latest"].as_slice())
        );
    }

    #[test]
    fn embeddings_presets_match_the_ts_table() {
        let ids: Vec<&str> = EMBEDDINGS_PRESETS.iter().map(|p| p.id).collect();
        assert_eq!(
            ids,
            ["openai", "openrouter", "mistral", "together", "fireworks"]
        );
        assert_eq!(
            embeddings_preset(Some("openai")).unwrap().models,
            ["text-embedding-3-small", "text-embedding-3-large"].as_slice()
        );
        assert_eq!(
            embeddings_preset(Some("together")).unwrap().label,
            "Together AI"
        );
        assert_eq!(
            embeddings_preset(Some("together")).unwrap().base_url,
            "https://api.together.xyz/v1"
        );
        assert_eq!(
            embeddings_preset(Some("fireworks")).unwrap().base_url,
            "https://api.fireworks.ai/inference/v1"
        );
        assert_eq!(
            embeddings_preset(Some("mistral")).unwrap().models,
            ["mistral-embed"].as_slice()
        );
        assert_eq!(
            embeddings_preset(Some("openrouter")).unwrap().models,
            &[] as &[&str]
        );
    }

    #[test]
    fn unknown_and_missing_ids_resolve_to_none() {
        assert!(voice_preset(None).is_none());
        assert!(voice_preset(Some("")).is_none());
        assert!(voice_preset(Some("OpenAI")).is_none());
        assert!(voice_preset(Some("nope")).is_none());
        assert!(embeddings_preset(None).is_none());
        assert!(embeddings_preset(Some("groq")).is_none());
    }

    #[test]
    fn base_url_lookup_trims_whitespace_and_trailing_slashes() {
        assert_eq!(
            voice_preset_for_base_url(Some("https://api.openai.com/v1"))
                .unwrap()
                .id,
            "openai"
        );
        assert_eq!(
            voice_preset_for_base_url(Some("  https://api.openai.com/v1///  "))
                .unwrap()
                .id,
            "openai"
        );
        assert_eq!(
            voice_preset_for_base_url(Some("https://openrouter.ai/api/v1/"))
                .unwrap()
                .id,
            "openrouter"
        );
        assert_eq!(
            voice_preset_for_base_url(Some("https://api.groq.com/openai/v1"))
                .unwrap()
                .id,
            "groq"
        );
        assert_eq!(
            voice_preset_for_base_url(Some("https://api.mistral.ai/v1"))
                .unwrap()
                .id,
            "mistral"
        );
    }

    #[test]
    fn base_url_lookup_is_exact_after_trimming() {
        assert!(voice_preset_for_base_url(None).is_none());
        assert!(voice_preset_for_base_url(Some("")).is_none());
        assert!(voice_preset_for_base_url(Some("https://api.openai.com")).is_none());
        assert!(voice_preset_for_base_url(Some("https://api.openai.com/v1/chat")).is_none());
        assert!(voice_preset_for_base_url(Some("http://api.openai.com/v1")).is_none());
        assert!(voice_preset_for_base_url(Some("API.OPENAI.COM")).is_none());
    }
}
