//! Voice provider configuration (`src/lib/voice.ts`) — the config shapes,
//! defaults and picker helpers the Voice screen and the CLI wizard share.
//!
//! Providers:
//!   - `elevenlabs`: premium, custom voices, paid (key required)
//!   - `openai-compatible`: one endpoint/key with independent STT and TTS models
//!   - `none`: TTS/STT disabled
//!
//! API keys live in the persona's encrypted vault; voice metadata (provider,
//! voice ID, model, modulation params) lives in that persona's config.toml
//! under `[voice]`. This module is the pure half: no network, no disk — the
//! live probes (`validateElevenLabsKey`, `fetchOpenAIAudioModels`, …) build on
//! the seams defined here.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::embedding_models::locale_cmp;
use crate::js;

/// Default bound on the voice download + transcribe step (GitHub #135).
pub const DEFAULT_STT_TIMEOUT_MS: u64 = 60_000;

/// Voice-owned slot used when the operator declines a reusable shared key.
pub const OPENAI_COMPATIBLE_VOICE_KEY_ENV: &str = "PHANTOMBOT_VOICE_OPENAI_COMPATIBLE_API_KEY";

pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// Menu sentinel for "none of the above — let me type one".
pub const OTHER_AUDIO_MODEL: &str = "__other_audio_model__";

/// Menu sentinel for a voice typed by hand; a catalogue parse reserves it so
/// it cannot collide with a published provider voice.
pub const OTHER_VOICE: &str = "__other__";

pub const ELEVENLABS_KEY_ENV: &str = "PHANTOMBOT_ELEVENLABS_API_KEY";
pub const OPENAI_COMPATIBLE_KEY_ENV: &str = "PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceProvider {
    ElevenLabs,
    OpenAiCompatible,
    /// Read-only legacy value; never offered or written.
    AzureEdge,
    None,
}

impl VoiceProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            VoiceProvider::ElevenLabs => "elevenlabs",
            VoiceProvider::OpenAiCompatible => "openai-compatible",
            VoiceProvider::AzureEdge => "azure_edge",
            VoiceProvider::None => "none",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "elevenlabs" => Some(VoiceProvider::ElevenLabs),
            "openai-compatible" => Some(VoiceProvider::OpenAiCompatible),
            "azure_edge" => Some(VoiceProvider::AzureEdge),
            "none" => Some(VoiceProvider::None),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ElevenLabsVoice {
    pub voice_id: String,
    pub model_id: String,
    /// 0..1; higher = more consistent / less expressive.
    pub stability: f64,
    /// 0..1; higher = closer match to the original voice.
    pub similarity_boost: f64,
    /// 0..1; >0 leans into stylistic emphasis.
    pub style: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpenAICompatibleVoice {
    /// Includes the version prefix, e.g. https://api.openai.com/v1.
    pub base_url: String,
    /// Persona-vault name used for this endpoint's credential.
    pub key_env: String,
    /// Model sent to POST /audio/transcriptions.
    pub stt_model: String,
    /// Model sent to POST /audio/speech.
    pub tts_model: String,
    /// Any voice the chosen model accepts.
    pub voice: String,
    /// 0.25..4.0
    pub speed: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AzureEdgeVoice {
    pub voice: String,
    pub rate: String,
    pub pitch: String,
}

/// `enabled` is the only required field in a direction block.
#[derive(Debug, Clone, PartialEq)]
pub struct VoiceDirectionConfig {
    pub enabled: bool,
    /// `"elevenlabs"` or `"openai-compatible"` when set.
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub key_env: Option<String>,
    pub model: Option<String>,
    pub voice: Option<String>,
    pub speed: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VoiceConfig {
    /// Effective direction credential; populated by the audio dispatcher.
    pub key_env: Option<String>,
    /// Optional independent directions; absent keeps the legacy full-loop TUI config.
    pub tts: Option<VoiceDirectionConfig>,
    pub stt: Option<VoiceDirectionConfig>,
    pub provider: VoiceProvider,
    pub elevenlabs: Option<ElevenLabsVoice>,
    pub openai_compatible: Option<OpenAICompatibleVoice>,
    pub azure_edge: Option<AzureEdgeVoice>,
    /// Upper bound (ms) on the combined download+transcribe step.
    pub stt_timeout_ms: Option<f64>,
}

/// Can this provider TRANSCRIBE? Mirrors the dispatch in `lib/audio.ts`, which
/// supports exactly `elevenlabs` and `openai-compatible`.
pub fn provider_hears_voice(provider: VoiceProvider) -> bool {
    matches!(
        provider,
        VoiceProvider::OpenAiCompatible | VoiceProvider::ElevenLabs
    )
}

/// `ENV_KEY_FOR_PROVIDER` — `None` for the retired or off providers.
pub fn env_key_for_provider(provider: VoiceProvider) -> Option<&'static str> {
    match provider {
        VoiceProvider::ElevenLabs => Some(ELEVENLABS_KEY_ENV),
        VoiceProvider::OpenAiCompatible => Some(OPENAI_COMPATIBLE_KEY_ENV),
        VoiceProvider::AzureEdge | VoiceProvider::None => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAIAudioModality {
    Transcription,
    Speech,
}

impl OpenAIAudioModality {
    pub fn as_str(self) -> &'static str {
        match self {
            OpenAIAudioModality::Transcription => "transcription",
            OpenAIAudioModality::Speech => "speech",
        }
    }
}

/// One audio model published by an OpenAI-compatible Models API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAIAudioModelOption {
    pub id: String,
    /// Model-scoped TTS voices, when the catalogue publishes them.
    pub voices: Vec<String>,
}

/// Normalize for matching and safe endpoint construction.
pub fn normalize_open_ai_compatible_base_url(value: &str) -> String {
    js::trim(value).trim_end_matches('/').to_string()
}

/// True when a speech endpoint rejected the requested output encoding, not
/// the voice. Either half of the format signal is enough — providers word the
/// rejection differently.
pub fn is_unsupported_speech_format_error(message: &str) -> bool {
    static FORMAT: OnceLock<Regex> = OnceLock::new();
    static CODEC: OnceLock<Regex> = OnceLock::new();
    let format = FORMAT.get_or_init(|| Regex::new(r"(?i)response[_ -]?format").unwrap());
    // JS `\b` is ASCII `\w`: express the boundary as an explicit neighbour
    // class so Unicode letters do not change the answer.
    let codec = CODEC.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[^A-Za-z0-9_])(?:mp3|pcm)(?:$|[^A-Za-z0-9_])").unwrap()
    });
    format.is_match(message) || codec.is_match(message)
}

/// `new URL(...).hostname.toLowerCase()`, or "" when the URL is malformed.
fn hostname_of(base_url: &str) -> String {
    reqwest::Url::parse(&normalize_open_ai_compatible_base_url(base_url))
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .unwrap_or_default()
}

pub fn open_ai_compatible_provider_label(base_url: &str) -> &'static str {
    match hostname_of(base_url).as_str() {
        "api.openai.com" => "OpenAI",
        "openrouter.ai" => "OpenRouter",
        _ => "OpenAI-compatible endpoint",
    }
}

/// Preferred vault name for a newly entered endpoint credential.
pub fn open_ai_compatible_key_env(base_url: &str) -> &'static str {
    match open_ai_compatible_provider_label(base_url) {
        "OpenAI" => "PHANTOMBOT_OPENAI_API_KEY",
        "OpenRouter" => "OPENROUTER_API_KEY",
        _ => OPENAI_COMPATIBLE_KEY_ENV,
    }
}

/// Candidate vault names, ordered from the endpoint-native name to generic.
pub fn open_ai_compatible_credential_candidates(base_url: &str) -> Vec<&'static str> {
    let native = open_ai_compatible_key_env(base_url);
    if native == OPENAI_COMPATIBLE_KEY_ENV {
        vec![native]
    } else {
        vec![native, OPENAI_COMPATIBLE_KEY_ENV]
    }
}

/// A small curated default voice per provider for the TUI.
pub fn elevenlabs_defaults() -> ElevenLabsVoice {
    ElevenLabsVoice {
        // "Daniel" — common OpenClaw default.
        voice_id: "onwK4e9ZLuTAKqWW03F9".to_string(),
        model_id: "eleven_turbo_v2_5".to_string(),
        stability: 1.0,
        similarity_boost: 0.7,
        style: 0.8,
    }
}

/// Offline fallback for the voice pickers, alphabetical for a stable menu.
pub const OPENAI_FALLBACK_VOICE_OPTIONS: [&str; 13] = [
    "alloy", "ash", "ballad", "cedar", "coral", "echo", "fable", "marin", "nova", "onyx", "sage",
    "shimmer", "verse",
];

/// Voices the legacy tts-1/-hd models REJECT — they arrived with
/// gpt-4o-mini-tts (13 - 4 = the 9 voices tts-1 offers).
const GPT_4O_MINI_TTS_ONLY: [&str; 4] = ["ballad", "cedar", "marin", "verse"];

/// The offline fallback for ONE model: the full set for gpt-4o-mini-tts and
/// unknown models, minus the gpt-4o-mini-tts-only voices for the legacy
/// tts-1/-hd pair.
pub fn fallback_voice_options(model: &str) -> Vec<String> {
    let legacy = model == "tts-1" || model == "tts-1-hd";
    OPENAI_FALLBACK_VOICE_OPTIONS
        .iter()
        .filter(|v| !legacy || !GPT_4O_MINI_TTS_ONLY.contains(v))
        .map(|v| v.to_string())
        .collect()
}

/// The voice menu for ONE model: the live list when the probe returned one,
/// otherwise the model-scoped fallback — sorted for a stable menu.
pub fn open_ai_voice_menu_options(model: &str, live: &[String]) -> Vec<String> {
    let mut options: Vec<String> = if live.is_empty() {
        fallback_voice_options(model)
    } else {
        live.to_vec()
    };
    options.sort_by(|a, b| locale_cmp(a, b));
    options
}

pub fn open_ai_compatible_defaults() -> OpenAICompatibleVoice {
    OpenAICompatibleVoice {
        base_url: OPENAI_BASE_URL.to_string(),
        key_env: "PHANTOMBOT_OPENAI_API_KEY".to_string(),
        stt_model: "whisper-1".to_string(),
        tts_model: "gpt-4o-mini-tts".to_string(),
        voice: "nova".to_string(),
        speed: 1.0,
    }
}

pub const AZURE_EDGE_VOICE_OPTIONS: [&str; 6] = [
    "en-US-JennyNeural",
    "en-US-AriaNeural",
    "en-US-GuyNeural",
    "en-US-ChristopherNeural",
    "en-GB-LibbyNeural",
    "en-GB-RyanNeural",
];

pub fn azure_edge_defaults() -> AzureEdgeVoice {
    AzureEdgeVoice {
        voice: "en-US-JennyNeural".to_string(),
        rate: "+0%".to_string(),
        pitch: "+0Hz".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Error-message voice parsing
// ---------------------------------------------------------------------------

/// ECMAScript `\s` as a regex character class (Rust's `\s` also has U+0085).
const JS_WS_CLASS: &str = r"[\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

/// Parse the voice list out of a speech-endpoint validation error. Two error
/// shapes exist in the wild:
///   gpt-4o-mini-tts: "Invalid value: 'x'. Supported values are: 'alloy', … and 'cedar'."
///   tts-1/-hd:       a pydantic dump whose 'expected' field quotes the list
/// Anything else (401, rate limit, unparsed wording) yields `[]`, and the
/// caller falls back to `OPENAI_FALLBACK_VOICE_OPTIONS`.
pub fn parse_open_ai_voice_options(message: &str) -> Vec<String> {
    static SUPPORTED_VALUES: OnceLock<Regex> = OnceLock::new();
    static SUPPORTED_VOICES: OnceLock<Regex> = OnceLock::new();
    static EXPECTED: OnceLock<Regex> = OnceLock::new();
    static INPUT_SHOULD_BE: OnceLock<Regex> = OnceLock::new();
    static QUOTED: OnceLock<Regex> = OnceLock::new();
    static SUPPORTED_VOICES_ANY: OnceLock<Regex> = OnceLock::new();
    static TOKEN: OnceLock<Regex> = OnceLock::new();

    let sv =
        SUPPORTED_VALUES.get_or_init(|| Regex::new(r"(?i)Supported values are: (.+)$").unwrap());
    let sd = SUPPORTED_VOICES
        .get_or_init(|| Regex::new(&format!(r"(?i)Supported voices:{JS_WS_CLASS}*(.+)$")).unwrap());
    let ex = EXPECTED.get_or_init(|| Regex::new(r#""?expected"?\s*:\s*"(.+?)""#).unwrap());
    let ib = INPUT_SHOULD_BE.get_or_init(|| Regex::new(r#"Input should be (.+?)""#).unwrap());
    let quoted = QUOTED.get_or_init(|| Regex::new(r#"(?i)['"]([a-z][a-z0-9_-]*)['"]"#).unwrap());
    let any_voices =
        SUPPORTED_VOICES_ANY.get_or_init(|| Regex::new(r"(?i)Supported voices:").unwrap());
    let token_re = TOKEN.get_or_init(|| Regex::new(r"(?i)^[a-z][a-z0-9_-]*$").unwrap());

    let scope: String = sv
        .captures(message)
        .and_then(|c| c.get(1))
        .or_else(|| sd.captures(message).and_then(|c| c.get(1)))
        .or_else(|| ex.captures(message).and_then(|c| c.get(1)))
        .or_else(|| ib.captures(message).and_then(|c| c.get(1)))
        .map(|m| m.as_str().to_string())
        .unwrap_or_default();

    let mut voices: Vec<String> = Vec::new();
    for cap in quoted.captures_iter(&scope) {
        if let Some(v) = cap.get(1) {
            let v = v.as_str().to_string();
            if !v.is_empty() && !voices.contains(&v) {
                voices.push(v);
            }
        }
    }
    if voices.is_empty() && any_voices.is_match(message) {
        // `/,\s+(?:and|or)\s+/` in JS's whitespace, and `/[.\s]+$/` trimmed first.
        let trimmed: String = scope
            .trim_end_matches(|c: char| c == '.' || is_js_space(c))
            .to_string();
        let split_re =
            Regex::new(&format!(r"(?i),|{JS_WS_CLASS}+(?:and|or){JS_WS_CLASS}+")).unwrap();
        for part in split_re.split(&trimmed) {
            let v = js::trim(part);
            if token_re.is_match(v) && !voices.iter().any(|x| x == v) {
                voices.push(v.to_string());
            }
        }
    }
    voices
}

// ---------------------------------------------------------------------------
// OpenClaw config import
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct ImportedKey {
    pub var: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpenClawVoiceImport {
    pub config: VoiceConfig,
    pub imported_key: Option<ImportedKey>,
}

fn string_field(obj: &Value, key: &str) -> Option<String> {
    obj.get(key).and_then(Value::as_str).map(str::to_string)
}

fn number_field(obj: &Value, key: &str) -> Option<f64> {
    obj.get(key).and_then(Value::as_f64)
}

fn truthy_field(obj: &Value, key: &str) -> bool {
    js::truthy(obj.get(key))
}

/// Extract voice config from an OpenClaw config object. Returns `None` when
/// no voice block is present. Looks at both `tts` (modern openclaw) and
/// `talk` (older variant some OpenClaw deployments had).
pub fn parse_open_claw_voice(openclaw_json: Option<&Value>) -> Option<OpenClawVoiceImport> {
    let json = openclaw_json?;
    if !js::truthy(Some(json)) {
        return None;
    }
    let defaults = elevenlabs_defaults();
    let tts = json.get("tts").filter(|v| js::truthy(Some(v)));
    let talk = json.get("talk").filter(|v| js::truthy(Some(v)));

    if let Some(tts) = tts {
        let modern = string_field(tts, "provider").as_deref() == Some("elevenlabs")
            && truthy_field(tts, "elevenlabs");
        if modern {
            let el = tts.get("elevenlabs").unwrap();
            let settings = el.get("voiceSettings").cloned().unwrap_or(Value::Null);
            let voice_id = string_field(el, "voiceId").unwrap_or(defaults.voice_id.clone());
            let model_id = string_field(el, "modelId").unwrap_or(defaults.model_id.clone());
            let (stability, similarity_boost, style) = if js::truthy(Some(&settings)) {
                (
                    number_field(&settings, "stability").unwrap_or(defaults.stability),
                    number_field(&settings, "similarityBoost").unwrap_or(defaults.similarity_boost),
                    number_field(&settings, "style").unwrap_or(defaults.style),
                )
            } else {
                (
                    defaults.stability,
                    defaults.similarity_boost,
                    defaults.style,
                )
            };
            return Some(OpenClawVoiceImport {
                config: VoiceConfig {
                    key_env: None,
                    tts: None,
                    stt: None,
                    provider: VoiceProvider::ElevenLabs,
                    elevenlabs: Some(ElevenLabsVoice {
                        voice_id,
                        model_id,
                        stability,
                        similarity_boost,
                        style,
                    }),
                    openai_compatible: None,
                    azure_edge: None,
                    stt_timeout_ms: None,
                },
                imported_key: None,
            });
        }
    }

    if let Some(talk) = talk {
        let voice_id = string_field(talk, "voiceId");
        let api_key = string_field(talk, "apiKey");
        if voice_id.is_some() || api_key.is_some() {
            let import = OpenClawVoiceImport {
                config: VoiceConfig {
                    key_env: None,
                    tts: None,
                    stt: None,
                    provider: VoiceProvider::ElevenLabs,
                    elevenlabs: Some(ElevenLabsVoice {
                        voice_id: voice_id.unwrap_or(defaults.voice_id),
                        model_id: string_field(talk, "modelId").unwrap_or(defaults.model_id),
                        stability: defaults.stability,
                        similarity_boost: defaults.similarity_boost,
                        style: defaults.style,
                    }),
                    openai_compatible: None,
                    azure_edge: None,
                    stt_timeout_ms: None,
                },
                imported_key: None,
            };
            return Some(match api_key {
                Some(value) if !value.is_empty() => OpenClawVoiceImport {
                    imported_key: Some(ImportedKey {
                        var: ELEVENLABS_KEY_ENV.to_string(),
                        value,
                    }),
                    ..import
                },
                _ => import,
            });
        }
    }

    None
}

/// The outcome of proving one (model, voice) pair against a live endpoint.
/// `Rejected` carries whatever the rejection enumerated, so the caller can
/// show the real choices instead of just the failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenAIVoiceCheck {
    Ok,
    Rejected {
        error: String,
        supported: Vec<String>,
    },
}

/// Deduplicate strings preserving first-seen order (JS `[...new Set(...)]`).
pub fn unique_in_order(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_hears_voice_matches_dispatch() {
        assert!(provider_hears_voice(VoiceProvider::OpenAiCompatible));
        assert!(provider_hears_voice(VoiceProvider::ElevenLabs));
        assert!(!provider_hears_voice(VoiceProvider::AzureEdge));
        assert!(!provider_hears_voice(VoiceProvider::None));
    }

    #[test]
    fn provider_round_trips_through_its_config_string() {
        for p in [
            VoiceProvider::ElevenLabs,
            VoiceProvider::OpenAiCompatible,
            VoiceProvider::AzureEdge,
            VoiceProvider::None,
        ] {
            assert_eq!(VoiceProvider::parse(p.as_str()), Some(p));
        }
        assert_eq!(VoiceProvider::parse("openai"), None);
    }

    #[test]
    fn parses_the_gpt_4o_mini_tts_error_shape() {
        let msg = "Invalid value: 'not-a-voice'. Supported values are: 'alloy', 'echo', \
                   'fable', 'onyx', 'nova', 'shimmer', 'coral', 'verse', 'ballad', \
                   'ash', 'sage', 'marin', and 'cedar'.";
        assert_eq!(
            parse_open_ai_voice_options(msg),
            vec![
                "alloy", "echo", "fable", "onyx", "nova", "shimmer", "coral", "verse", "ballad",
                "ash", "sage", "marin", "cedar"
            ]
        );
    }

    #[test]
    fn parses_the_tts_1_pydantic_expected_shape() {
        let msg =
            "[{\"type\": \"enum\", \"loc\": (\"body\", \"voice\"), \"msg\": \"Input should be \
                   'nova', 'shimmer', 'echo', 'onyx', 'fable', 'alloy', 'ash', 'sage' \
                   or 'coral'\", \"ctx\": {\"expected\": \"'nova', 'shimmer', 'echo', 'onyx', \
                   'fable', 'alloy', 'ash', 'sage' or 'coral'\"}}]";
        assert_eq!(
            parse_open_ai_voice_options(msg),
            vec!["nova", "shimmer", "echo", "onyx", "fable", "alloy", "ash", "sage", "coral"]
        );
    }

    #[test]
    fn parses_openrouters_unquoted_supported_voices_shape() {
        let msg = "Unknown voice \"x\". Supported voices: aura-2-thalia-en, aura-2-beatrix-nl, aura-2-zeus-en.";
        assert_eq!(
            parse_open_ai_voice_options(msg),
            vec!["aura-2-thalia-en", "aura-2-beatrix-nl", "aura-2-zeus-en"]
        );
    }

    #[test]
    fn voice_parse_returns_nothing_on_unrelated_errors() {
        assert!(parse_open_ai_voice_options("401 Unauthorized").is_empty());
        assert!(parse_open_ai_voice_options("").is_empty());
    }

    #[test]
    fn either_half_of_the_format_signal_is_enough() {
        // Only the response_format mention:
        assert!(is_unsupported_speech_format_error(
            "error: response_format \"mp3\" is not supported by this model"
        ));
        // Only the codec mention:
        assert!(is_unsupported_speech_format_error(
            "Invalid value: requested codec pcm."
        ));
        assert!(is_unsupported_speech_format_error(
            "mp3 is not supported by this provider"
        ));
        // No format signal at all — no retry:
        assert!(!is_unsupported_speech_format_error("Provider returned 400"));
        assert!(!is_unsupported_speech_format_error(
            "Invalid value: 'ballad'. Supported values are: 'alloy'."
        ));
    }

    #[test]
    fn callers_can_strip_trailing_slashes_when_building_urls() {
        assert_eq!(
            normalize_open_ai_compatible_base_url("https://api.openai.com/v1/"),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_open_ai_compatible_base_url("  https://api.openai.com/v1///  "),
            "https://api.openai.com/v1"
        );
        assert_eq!(normalize_open_ai_compatible_base_url(""), "");
    }

    #[test]
    fn picks_the_provider_label_from_the_endpoint_host() {
        assert_eq!(
            open_ai_compatible_provider_label("https://api.openai.com/v1"),
            "OpenAI"
        );
        assert_eq!(
            open_ai_compatible_provider_label("https://openrouter.ai/api/v1/"),
            "OpenRouter"
        );
        assert_eq!(
            open_ai_compatible_provider_label("https://api.openai.com:443/v1"),
            "OpenAI"
        );
        assert_eq!(
            open_ai_compatible_provider_label("https://my-gateway.example/v1"),
            "OpenAI-compatible endpoint"
        );
        assert_eq!(
            open_ai_compatible_provider_label("not a url"),
            "OpenAI-compatible endpoint"
        );
    }

    #[test]
    fn chooses_the_endpoint_key_name_and_its_candidates() {
        assert_eq!(
            open_ai_compatible_key_env("https://api.openai.com/v1"),
            "PHANTOMBOT_OPENAI_API_KEY"
        );
        assert_eq!(
            open_ai_compatible_key_env("https://openrouter.ai/api/v1"),
            "OPENROUTER_API_KEY"
        );
        assert_eq!(
            open_ai_compatible_key_env("http://localhost:11434/v1"),
            "PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY"
        );
        assert_eq!(
            open_ai_compatible_credential_candidates("https://openrouter.ai/api/v1"),
            vec!["OPENROUTER_API_KEY", "PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY"]
        );
        assert_eq!(
            open_ai_compatible_credential_candidates("http://localhost:11434/v1"),
            vec!["PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY"]
        );
    }

    #[test]
    fn modern_tts_elevenlabs_layout_is_imported() {
        let r = parse_open_claw_voice(Some(&json!({
            "tts": {
                "provider": "elevenlabs",
                "elevenlabs": {
                    "voiceId": "voice_123",
                    "modelId": "eleven_v3",
                    "voiceSettings": { "stability": 0.5, "similarityBoost": 0.6, "style": 0.7 }
                }
            }
        })))
        .unwrap();
        assert_eq!(r.config.provider, VoiceProvider::ElevenLabs);
        let el = r.config.elevenlabs.unwrap();
        assert_eq!(el.voice_id, "voice_123");
        assert_eq!(el.model_id, "eleven_v3");
        assert_eq!(el.stability, 0.5);
        assert_eq!(el.similarity_boost, 0.6);
        assert_eq!(el.style, 0.7);
        assert!(r.imported_key.is_none());
    }

    #[test]
    fn older_talk_block_extracts_voice_and_api_key() {
        let r = parse_open_claw_voice(Some(&json!({
            "talk": { "voiceId": "onwK4e9ZLuTAKqWW03F9", "apiKey": "sk_secret" }
        })))
        .unwrap();
        assert_eq!(r.config.provider, VoiceProvider::ElevenLabs);
        assert_eq!(
            r.config.elevenlabs.unwrap().voice_id,
            "onwK4e9ZLuTAKqWW03F9"
        );
        let key = r.imported_key.unwrap();
        assert_eq!(key.var, "PHANTOMBOT_ELEVENLABS_API_KEY");
        assert_eq!(key.value, "sk_secret");
    }

    #[test]
    fn no_voice_block_returns_none() {
        assert!(parse_open_claw_voice(Some(&json!({}))).is_none());
        assert!(parse_open_claw_voice(Some(&json!({ "tts": {} }))).is_none());
        assert!(parse_open_claw_voice(Some(&json!({ "talk": {} }))).is_none());
        assert!(parse_open_claw_voice(None).is_none());
    }

    #[test]
    fn legacy_models_exclude_the_gpt_4o_mini_tts_only_voices() {
        for model in ["tts-1", "tts-1-hd"] {
            let options = fallback_voice_options(model);
            assert_eq!(options.len(), 9);
            for gpt4o_only in ["ballad", "cedar", "marin", "verse"] {
                assert!(!options.contains(&gpt4o_only.to_string()));
            }
        }
    }

    #[test]
    fn gpt_4o_mini_tts_and_unknown_models_get_the_full_set() {
        assert_eq!(fallback_voice_options("gpt-4o-mini-tts").len(), 13);
        assert_eq!(fallback_voice_options("some-future-model").len(), 13);
    }

    #[test]
    fn the_menu_prefers_the_live_list_and_sorts_it() {
        assert_eq!(
            open_ai_voice_menu_options("tts-1", &["shimmer".to_string(), "alloy".to_string()]),
            vec!["alloy", "shimmer"]
        );
    }

    #[test]
    fn the_menu_falls_back_to_the_model_scoped_list() {
        let options = open_ai_voice_menu_options("tts-1", &[]);
        assert_eq!(options.len(), 9);
        assert!(!options.contains(&"ballad".to_string()));
    }

    #[test]
    fn menu_sort_matches_js_locale_case_order() {
        // JS localeCompare: lowercase before its uppercase twin ("Kore" vs "kore").
        assert_eq!(
            open_ai_voice_menu_options(
                "x",
                &["Puck".to_string(), "kore".to_string(), "Kore".to_string()]
            ),
            vec!["kore", "Kore", "Puck"]
        );
    }
}
