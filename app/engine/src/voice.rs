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
//! under `[voice]`. The config half is pure — no network, no disk. The live
//! probes (`validate_elevenlabs_key`, `fetch_open_ai_audio_models`, …) are
//! written against the [`VoiceHttp`] seam (`fetchImpl` in the TS signatures)
//! and degrade to empty / `Ok` exactly like the TS module.

use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

use crate::config::provider_key_probe::BROWSER_UA;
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

fn is_js_space(c: char) -> bool {
    crate::js::is_space(c)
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

    let ws = crate::js::WS;
    let sv =
        SUPPORTED_VALUES.get_or_init(|| Regex::new(r"(?i)Supported values are: (.+)$").unwrap());
    let sd = SUPPORTED_VOICES
        .get_or_init(|| Regex::new(&format!(r"(?i)Supported voices:[{ws}]*(.+)$")).unwrap());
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
        let split_re = Regex::new(&format!(r"(?i),|[{ws}]+(?:and|or)[{ws}]+")).unwrap();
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

// ── Live probes ───────────────────────────────────────────────────────────

/// ElevenLabs voices endpoint: the key-validation probe (and the voice count
/// it returns). `show_legacy=false` keeps legacy v1 voices out of the list.
pub const ELEVENLABS_VOICES_URL: &str = "https://api.elevenlabs.io/v1/voices?show_legacy=false";

/// The deliberately-invalid voice the OpenAI speech probe sends. The endpoint
/// rejects it before any synthesis, so one probe enumerates the model's
/// voices at no TTS quota cost.
pub const SPEECH_PROBE_VOICE: &str = "__phantombot_probe__";

/// Default bound for one voice-probe request. The TS callers pass no signal
/// (plain `fetch`), so the port bounds each request rather than hanging on a
/// black-holed endpoint.
pub const VOICE_PROBE_TIMEOUT_MS: u64 = 15_000;

/// How one probe request turned out.
///
/// `Response` is an HTTP reply: the status plus the parsed JSON body, `None`
/// when the body was empty or not JSON (TS `res.json()` rejecting — callers
/// either catch it into `network: …` or degrade it to `null`). `Failed` is
/// the request itself throwing: DNS, TLS, timeout, connection refused.
#[derive(Debug, Clone, PartialEq)]
pub enum VoiceHttpReply {
    Response { status: u16, json: Option<Value> },
    Failed { message: String },
}

/// The HTTP seam the probes are written against (`fetchImpl` in the TS
/// signatures): one GET or POST per call.
pub trait VoiceHttp {
    fn get(&mut self, url: &str, headers: &[(&str, &str)]) -> VoiceHttpReply;
    fn post(&mut self, url: &str, headers: &[(&str, &str)], body: &str) -> VoiceHttpReply;
}

/// `GET /v1/voices` key validation (`validateElevenLabsKey`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElevenLabsKeyCheck {
    Valid { voice_count: usize },
    Invalid { error: String },
}

/// `GET /models` key validation (`validateOpenAIKey`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenAiKeyCheck {
    Valid { model_count: usize },
    Invalid { error: String },
}

/// TS `res.ok`.
fn is_ok_status(status: u16) -> bool {
    (200..300).contains(&status)
}

/// `body[field]?.length ?? 0` for a counted JSON list. A null body throws a
/// TypeError in JS (no optional chain on `body` in the TS), which the probe
/// catch reports as a network failure; a value without `length` counts 0.
fn count_field(body: &Value, field: &str) -> Result<usize, String> {
    if body.is_null() {
        return Err("network: TypeError: null is not an object".into());
    }
    Ok(match body.get(field) {
        Some(Value::Array(items)) => items.len(),
        Some(Value::String(s)) => s.encode_utf16().count(),
        _ => 0,
    })
}

/// `body?.error?.message` as the JS string coercion the regex/template paths
/// apply, `None` when the path is missing or null.
fn raw_error_message(json: Option<&Value>) -> Option<String> {
    let Value::Object(body) = json? else {
        return None;
    };
    let Value::Object(error) = body.get("error")? else {
        return None;
    };
    match error.get("message") {
        None | Some(Value::Null) => None,
        Some(v) => Some(js::to_string(Some(v))),
    }
}

/// `body?.error?.message ?? ""`.
fn error_message(json: Option<&Value>) -> String {
    raw_error_message(json).unwrap_or_default()
}

/// `body?.error?.message?.trim()`; `None` when the message is absent.
fn trimmed_error_message(json: Option<&Value>) -> Option<String> {
    raw_error_message(json).map(|m| js::trim(&m).to_string())
}

/// Validate an ElevenLabs key by hitting `GET /v1/voices`.
pub fn validate_elevenlabs_key(api_key: &str, http: &mut dyn VoiceHttp) -> ElevenLabsKeyCheck {
    let (status, json) = match http.get(ELEVENLABS_VOICES_URL, &[("xi-api-key", api_key)]) {
        VoiceHttpReply::Failed { message } => {
            return ElevenLabsKeyCheck::Invalid {
                error: format!("network: {message}"),
            }
        }
        VoiceHttpReply::Response { status, json } => (status, json),
    };
    if status == 401 {
        return ElevenLabsKeyCheck::Invalid {
            error: "401 Unauthorized \u{2014} wrong key".into(),
        };
    }
    if !is_ok_status(status) {
        return ElevenLabsKeyCheck::Invalid {
            error: format!("HTTP {status}"),
        };
    }
    // `await res.json()` rejecting lands in the probe catch: a `network:`
    // failure. The JSC wording is not reproduced here.
    let Some(body) = json else {
        return ElevenLabsKeyCheck::Invalid {
            error: "network: JSON Parse error".into(),
        };
    };
    match count_field(&body, "voices") {
        Ok(voice_count) => ElevenLabsKeyCheck::Valid { voice_count },
        Err(error) => ElevenLabsKeyCheck::Invalid { error },
    }
}

/// Validate an OpenAI-compatible key by hitting `GET /models` (cheap, no
/// quota cost).
pub fn validate_open_ai_compatible_key(
    api_key: &str,
    base_url: &str,
    http: &mut dyn VoiceHttp,
) -> OpenAiKeyCheck {
    let url = format!("{}/models", normalize_open_ai_compatible_base_url(base_url));
    let auth = format!("Bearer {api_key}");
    let (status, json) = match http.get(&url, &[("authorization", &auth)]) {
        VoiceHttpReply::Failed { message } => {
            return OpenAiKeyCheck::Invalid {
                error: format!("network: {message}"),
            }
        }
        VoiceHttpReply::Response { status, json } => (status, json),
    };
    if status == 401 {
        return OpenAiKeyCheck::Invalid {
            error: "401 Unauthorized \u{2014} wrong key".into(),
        };
    }
    if !is_ok_status(status) {
        return OpenAiKeyCheck::Invalid {
            error: format!("HTTP {status}"),
        };
    }
    let Some(body) = json else {
        return OpenAiKeyCheck::Invalid {
            error: "network: JSON Parse error".into(),
        };
    };
    match count_field(&body, "data") {
        Ok(model_count) => OpenAiKeyCheck::Valid { model_count },
        Err(error) => OpenAiKeyCheck::Invalid { error },
    }
}

/// Backward-compatible helper for callers that specifically probe OpenAI.
pub fn validate_open_ai_key(api_key: &str, http: &mut dyn VoiceHttp) -> OpenAiKeyCheck {
    validate_open_ai_compatible_key(api_key, OPENAI_BASE_URL, http)
}

/// Ask an OpenAI-compatible Models API for one audio capability. The
/// modality annotation is REQUIRED: an endpoint that ignores the unknown
/// query parameter must not turn its whole text-model catalogue into a bogus
/// STT/TTS menu. An empty result is deliberately non-fatal.
pub fn fetch_open_ai_audio_models(
    api_key: &str,
    base_url: &str,
    modality: OpenAIAudioModality,
    http: &mut dyn VoiceHttp,
) -> Vec<OpenAIAudioModelOption> {
    let url = format!(
        "{}/models?output_modalities={}",
        normalize_open_ai_compatible_base_url(base_url),
        modality.as_str()
    );
    let auth = format!("Bearer {api_key}");
    let (status, json) = match http.get(&url, &[("authorization", &auth)]) {
        VoiceHttpReply::Response { status, json } => (status, json),
        VoiceHttpReply::Failed { .. } => return Vec::new(),
    };
    if !is_ok_status(status) {
        return Vec::new();
    }
    let Some(body) = json else {
        return Vec::new();
    };
    if body.is_null() {
        return Vec::new();
    }
    let rows = match body.get("data") {
        None | Some(Value::Null) => return Vec::new(),
        Some(Value::Array(rows)) => rows,
        // `.filter` on a non-array throws inside the try: caught to [].
        Some(_) => return Vec::new(),
    };
    let mut models: Vec<OpenAIAudioModelOption> = Vec::new();
    for row in rows {
        let annotated = row
            .get("architecture")
            .and_then(|a| a.get("output_modalities"))
            .and_then(|m| m.as_array())
            .is_some_and(|modalities| {
                modalities
                    .iter()
                    .any(|m| m.as_str() == Some(modality.as_str()))
            });
        if !annotated {
            continue;
        }
        let id = match row.get("id") {
            Some(Value::String(id)) if !id.is_empty() => id.clone(),
            _ => continue,
        };
        let voices: Vec<String> = match row.get("supported_voices") {
            Some(Value::Array(items)) => unique_in_order(items.iter().filter_map(|v| {
                let s = v.as_str()?;
                if s.is_empty() || s == OTHER_VOICE || s == OTHER_AUDIO_MODEL {
                    None
                } else {
                    Some(s.to_string())
                }
            })),
            _ => Vec::new(),
        };
        // Map semantics: first-seen id order, voices merged per id.
        match models.iter_mut().find(|m| m.id == id) {
            Some(existing) => {
                let mut merged = existing.voices.clone();
                merged.extend(voices);
                existing.voices = unique_in_order(merged);
            }
            None => models.push(OpenAIAudioModelOption { id, voices }),
        }
    }
    models.sort_by(|a, b| locale_cmp(&a.id, &b.id));
    models
}

/// The JSON body a speech probe sends: `JSON.stringify({ model, voice, input:
/// ".", ...(preferMp3 ? { response_format: "mp3" } : {}) })` with the same
/// key order.
fn speech_request_body(model: &str, voice: &str, prefer_mp3: bool) -> String {
    let mut body = format!(
        "{{\"model\":{},\"voice\":{},\"input\":\".\"",
        serde_json::to_string(model).unwrap_or_else(|_| "\"\"".into()),
        serde_json::to_string(voice).unwrap_or_else(|_| "\"\"".into()),
    );
    if prefer_mp3 {
        body.push_str(",\"response_format\":\"mp3\"");
    }
    body.push('}');
    body
}

fn post_speech_probe(
    http: &mut dyn VoiceHttp,
    api_key: &str,
    url: &str,
    model: &str,
    voice: &str,
    prefer_mp3: bool,
) -> VoiceHttpReply {
    let auth = format!("Bearer {api_key}");
    let body = speech_request_body(model, voice, prefer_mp3);
    http.post(
        url,
        &[
            ("authorization", &auth),
            ("content-type", "application/json"),
        ],
        &body,
    )
}

/// The live OpenAI voice list for one model. There is no `/v1/voices`
/// endpoint, but the speech endpoint's own validation error enumerates every
/// voice the requested model accepts — one deliberately-invalid probe returns
/// the authoritative, model-scoped set without spending TTS quota. Returns []
/// whenever the list can't be read.
pub fn fetch_open_ai_voice_options(
    api_key: &str,
    model: &str,
    base_url: &str,
    http: &mut dyn VoiceHttp,
) -> Vec<String> {
    let url = format!(
        "{}/audio/speech",
        normalize_open_ai_compatible_base_url(base_url)
    );
    let (status, json) =
        match post_speech_probe(http, api_key, &url, model, SPEECH_PROBE_VOICE, true) {
            VoiceHttpReply::Failed { .. } => return Vec::new(),
            VoiceHttpReply::Response { status, json } => (status, json),
        };
    if is_ok_status(status) {
        // The probe voice was accepted — cannot enumerate; fall back.
        return Vec::new();
    }
    let mut message = error_message(json.as_ref());
    if is_unsupported_speech_format_error(&message) {
        let (status, json) =
            match post_speech_probe(http, api_key, &url, model, SPEECH_PROBE_VOICE, false) {
                VoiceHttpReply::Failed { .. } => return Vec::new(),
                VoiceHttpReply::Response { status, json } => (status, json),
            };
        if is_ok_status(status) {
            return Vec::new();
        }
        message = error_message(json.as_ref());
    }
    parse_open_ai_voice_options(&message)
}

/// Auth, permission, quota and server errors say nothing about the voice or
/// model: only an actual validation rejection does.
fn is_account_scoped_status(status: u16) -> bool {
    matches!(status, 401 | 403 | 429) || status >= 500
}

/// Build the rejection for a non-account-scoped failure.
fn voice_rejection(status: u16, message: Option<&str>) -> OpenAIVoiceCheck {
    let error = match message {
        Some(m) if !m.is_empty() => format!("HTTP {status}: {m}"),
        _ => format!("HTTP {status}"),
    };
    OpenAIVoiceCheck::Rejected {
        error,
        supported: parse_open_ai_voice_options(message.unwrap_or("")),
    }
}

/// Prove ONE (model, voice) pair against a live endpoint. This one synthesises
/// for real — `input` is a single character, the smallest billable request
/// there is — because the only thing that proves a voice is accepted is the
/// endpoint accepting it.
///
/// A network failure or account-scoped response is NOT reported as a bad
/// voice: reachability, authentication, permission and quota say nothing
/// about whether this model accepts the voice.
pub fn validate_open_ai_voice(
    api_key: &str,
    model: &str,
    voice: &str,
    base_url: &str,
    http: &mut dyn VoiceHttp,
) -> OpenAIVoiceCheck {
    let url = format!(
        "{}/audio/speech",
        normalize_open_ai_compatible_base_url(base_url)
    );
    let (mut status, mut json) = match post_speech_probe(http, api_key, &url, model, voice, true) {
        VoiceHttpReply::Failed { .. } => return OpenAIVoiceCheck::Ok,
        VoiceHttpReply::Response { status, json } => (status, json),
    };
    if !is_ok_status(status) {
        let message = error_message(json.as_ref());
        if is_unsupported_speech_format_error(&message) {
            match post_speech_probe(http, api_key, &url, model, voice, false) {
                VoiceHttpReply::Failed { .. } => return OpenAIVoiceCheck::Ok,
                VoiceHttpReply::Response {
                    status: retry_status,
                    json: retry_json,
                } => {
                    status = retry_status;
                    json = retry_json;
                }
            }
        } else {
            if is_account_scoped_status(status) {
                return OpenAIVoiceCheck::Ok;
            }
            let trimmed = trimmed_error_message(json.as_ref());
            return voice_rejection(status, trimmed.as_deref());
        }
    }
    if is_ok_status(status) || is_account_scoped_status(status) {
        return OpenAIVoiceCheck::Ok;
    }
    let trimmed = trimmed_error_message(json.as_ref());
    voice_rejection(status, trimmed.as_deref())
}

/// One live request over reqwest (rustls), bounded by `timeout` and carrying a browser UA on every public-internet call.
fn live_send(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    timeout: Duration,
) -> VoiceHttpReply {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            return VoiceHttpReply::Failed {
                message: e.to_string(),
            }
        }
    };
    rt.block_on(async {
        let client = match reqwest::Client::builder().timeout(timeout).build() {
            Ok(c) => c,
            Err(e) => {
                return VoiceHttpReply::Failed {
                    message: e.to_string(),
                }
            }
        };
        let mut rb = if method == "POST" {
            client.post(url)
        } else {
            client.get(url)
        };
        rb = rb.header("User-Agent", BROWSER_UA);
        for (name, value) in headers {
            rb = rb.header(*name, *value);
        }
        if let Some(body) = body {
            rb = rb.body(body.to_string());
        }
        let res = match rb.send().await {
            Ok(r) => r,
            Err(e) => {
                return VoiceHttpReply::Failed {
                    message: e.to_string(),
                }
            }
        };
        let status = res.status().as_u16();
        let text = match res.text().await {
            Ok(t) => t,
            Err(e) => {
                return VoiceHttpReply::Failed {
                    message: e.to_string(),
                }
            }
        };
        let json = if text.is_empty() {
            None
        } else {
            serde_json::from_str(&text).ok()
        };
        VoiceHttpReply::Response { status, json }
    })
}

/// The real HTTP seam for the voice probes.
#[derive(Debug, Default, Clone, Copy)]
pub struct LiveVoiceHttp;

impl VoiceHttp for LiveVoiceHttp {
    fn get(&mut self, url: &str, headers: &[(&str, &str)]) -> VoiceHttpReply {
        live_send("GET", url, headers, None, PROBE_TIMEOUT)
    }

    fn post(&mut self, url: &str, headers: &[(&str, &str)], body: &str) -> VoiceHttpReply {
        live_send("POST", url, headers, Some(body), PROBE_TIMEOUT)
    }
}

const PROBE_TIMEOUT: Duration = Duration::from_millis(VOICE_PROBE_TIMEOUT_MS);

/// The live seam for a check made of several requests: 20 seconds for all of
/// them together (`timeoutSignal(20_000)`).
pub struct DeadlineVoiceHttp(pub Instant);

impl DeadlineVoiceHttp {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        DeadlineVoiceHttp(Instant::now() + Duration::from_secs(20))
    }

    fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> VoiceHttpReply {
        let left = self.0.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return VoiceHttpReply::Failed {
                message: "The operation timed out.".into(),
            };
        }
        live_send(method, url, headers, body, left)
    }
}

impl VoiceHttp for DeadlineVoiceHttp {
    fn get(&mut self, url: &str, headers: &[(&str, &str)]) -> VoiceHttpReply {
        self.send("GET", url, headers, None)
    }

    fn post(&mut self, url: &str, headers: &[(&str, &str)], body: &str) -> VoiceHttpReply {
        self.send("POST", url, headers, Some(body))
    }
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

    // ── live probes ──────────────────────────────────────────────────────

    type RecordedCall = (String, String, Vec<(String, String)>, Option<String>);

    struct FakeVoiceHttp {
        replies: std::collections::VecDeque<VoiceHttpReply>,
        calls: Vec<RecordedCall>,
    }

    impl FakeVoiceHttp {
        fn new(replies: Vec<VoiceHttpReply>) -> Self {
            Self {
                replies: replies.into(),
                calls: Vec::new(),
            }
        }

        fn next(
            &mut self,
            method: &str,
            url: &str,
            headers: &[(&str, &str)],
            body: Option<&str>,
        ) -> VoiceHttpReply {
            self.calls.push((
                method.to_string(),
                url.to_string(),
                headers
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                body.map(|b| b.to_string()),
            ));
            self.replies
                .pop_front()
                .expect("fake VoiceHttp ran out of replies")
        }
    }

    impl VoiceHttp for FakeVoiceHttp {
        fn get(&mut self, url: &str, headers: &[(&str, &str)]) -> VoiceHttpReply {
            self.next("GET", url, headers, None)
        }

        fn post(&mut self, url: &str, headers: &[(&str, &str)], body: &str) -> VoiceHttpReply {
            self.next("POST", url, headers, Some(body))
        }
    }

    fn json_reply(body: Value, status: u16) -> VoiceHttpReply {
        VoiceHttpReply::Response {
            status,
            json: Some(body),
        }
    }

    fn ok_empty() -> VoiceHttpReply {
        VoiceHttpReply::Response {
            status: 200,
            json: None,
        }
    }

    #[test]
    fn elevenlabs_ok_returns_the_voice_count() {
        let mut http = FakeVoiceHttp::new(vec![json_reply(json!({ "voices": [{}, {}, {}] }), 200)]);
        assert_eq!(
            validate_elevenlabs_key("k", &mut http),
            ElevenLabsKeyCheck::Valid { voice_count: 3 }
        );
        let (method, url, headers, body) = &http.calls[0];
        assert_eq!(method, "GET");
        assert_eq!(url, ELEVENLABS_VOICES_URL);
        assert_eq!(headers, &vec![("xi-api-key".to_string(), "k".to_string())]);
        assert!(body.is_none());
    }

    #[test]
    fn elevenlabs_401_and_network_failures() {
        let mut http = FakeVoiceHttp::new(vec![json_reply(json!({}), 401)]);
        match validate_elevenlabs_key("badkey", &mut http) {
            ElevenLabsKeyCheck::Invalid { error } => assert!(error.contains("401")),
            other => panic!("expected Invalid, got {other:?}"),
        }
        let mut http = FakeVoiceHttp::new(vec![VoiceHttpReply::Failed {
            message: "ECONNREFUSED".into(),
        }]);
        match validate_elevenlabs_key("k", &mut http) {
            ElevenLabsKeyCheck::Invalid { error } => assert!(error.contains("network")),
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[test]
    fn elevenlabs_non_json_ok_body_is_a_network_failure() {
        let mut http = FakeVoiceHttp::new(vec![ok_empty()]);
        match validate_elevenlabs_key("k", &mut http) {
            ElevenLabsKeyCheck::Invalid { error } => {
                assert!(error.starts_with("network: "), "{error}")
            }
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[test]
    fn openai_key_ok_returns_the_model_count() {
        let mut http = FakeVoiceHttp::new(vec![json_reply(json!({ "data": [{}, {}] }), 200)]);
        assert_eq!(
            validate_open_ai_key("k", &mut http),
            OpenAiKeyCheck::Valid { model_count: 2 }
        );
        let (method, url, headers, _) = &http.calls[0];
        assert_eq!(method, "GET");
        assert_eq!(url, "https://api.openai.com/v1/models");
        assert_eq!(
            headers,
            &vec![("authorization".to_string(), "Bearer k".to_string())]
        );
    }

    #[test]
    fn openai_key_401_is_invalid_and_normalizes_the_base_url() {
        let mut http = FakeVoiceHttp::new(vec![json_reply(json!({}), 401)]);
        assert!(matches!(
            validate_open_ai_key("k", &mut http),
            OpenAiKeyCheck::Invalid { .. }
        ));
        let mut http = FakeVoiceHttp::new(vec![json_reply(json!({ "data": [] }), 200)]);
        assert_eq!(
            validate_open_ai_compatible_key("k", "https://openrouter.ai/api/v1/", &mut http),
            OpenAiKeyCheck::Valid { model_count: 0 }
        );
        assert_eq!(http.calls[0].1, "https://openrouter.ai/api/v1/models");
    }

    #[test]
    fn audio_models_preserve_model_scoped_voices_and_drop_sentinels() {
        let mut http = FakeVoiceHttp::new(vec![json_reply(
            json!({
                "data": [{
                    "id": "x-ai/grok-voice-tts-1.0",
                    "supported_voices": [
                        "eve", "ara", "rex", "sal", "leo",
                        OTHER_VOICE, OTHER_AUDIO_MODEL
                    ],
                    "architecture": { "output_modalities": ["speech"] }
                }]
            }),
            200,
        )]);
        assert_eq!(
            fetch_open_ai_audio_models(
                "k",
                "https://openrouter.ai/api/v1",
                OpenAIAudioModality::Speech,
                &mut http,
            ),
            vec![OpenAIAudioModelOption {
                id: "x-ai/grok-voice-tts-1.0".into(),
                voices: ["eve", "ara", "rex", "sal", "leo"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            }]
        );
    }

    #[test]
    fn audio_models_query_the_modality_and_keep_only_annotated_rows() {
        let mut http = FakeVoiceHttp::new(vec![json_reply(
            json!({
                "data": [
                    { "id": "deepgram/aura-2", "architecture": { "output_modalities": ["speech"] } },
                    { "id": "openai/whisper-1", "architecture": { "output_modalities": ["transcription"] } }
                ]
            }),
            200,
        )]);
        assert_eq!(
            fetch_open_ai_audio_models(
                "k",
                "https://openrouter.ai/api/v1/",
                OpenAIAudioModality::Speech,
                &mut http,
            ),
            vec![OpenAIAudioModelOption {
                id: "deepgram/aura-2".into(),
                voices: Vec::new(),
            }]
        );
        assert_eq!(
            http.calls[0].1,
            "https://openrouter.ai/api/v1/models?output_modalities=speech"
        );
    }

    #[test]
    fn audio_models_empty_when_the_endpoint_ignores_the_filter() {
        let mut http = FakeVoiceHttp::new(vec![json_reply(
            json!({ "data": [{ "id": "gpt-4.1" }] }),
            200,
        )]);
        assert!(fetch_open_ai_audio_models(
            "k",
            "https://api.openai.com/v1",
            OpenAIAudioModality::Speech,
            &mut http,
        )
        .is_empty());
    }

    #[test]
    fn audio_models_merge_duplicate_ids_and_sort_by_locale() {
        let mut http = FakeVoiceHttp::new(vec![json_reply(
            json!({
                "data": [
                    { "id": "b-model", "supported_voices": ["v1"], "architecture": { "output_modalities": ["speech"] } },
                    { "id": "a-model", "supported_voices": ["x"], "architecture": { "output_modalities": ["speech"] } },
                    { "id": "b-model", "supported_voices": ["v1", "v2"], "architecture": { "output_modalities": ["speech"] } }
                ]
            }),
            200,
        )]);
        assert_eq!(
            fetch_open_ai_audio_models(
                "k",
                "https://openrouter.ai/api/v1",
                OpenAIAudioModality::Speech,
                &mut http,
            ),
            vec![
                OpenAIAudioModelOption {
                    id: "a-model".into(),
                    voices: vec!["x".to_string()],
                },
                OpenAIAudioModelOption {
                    id: "b-model".into(),
                    voices: vec!["v1".to_string(), "v2".to_string()],
                },
            ]
        );
    }

    #[test]
    fn voice_options_enumerate_from_the_validation_error() {
        let mut http = FakeVoiceHttp::new(vec![json_reply(
            json!({
                "error": {
                    "message": "Invalid value: '__phantombot_probe__'. Supported values are: 'nova', 'shimmer', 'echo', 'onyx', 'fable', 'alloy', 'ash', 'sage' or 'coral'."
                }
            }),
            400,
        )]);
        let got = fetch_open_ai_voice_options("k", "tts-1", OPENAI_BASE_URL, &mut http);
        assert_eq!(
            got,
            vec!["nova", "shimmer", "echo", "onyx", "fable", "alloy", "ash", "sage", "coral"]
        );
        let (method, url, headers, body) = &http.calls[0];
        assert_eq!(method, "POST");
        assert!(url.ends_with("/v1/audio/speech"));
        assert_eq!(
            headers,
            &vec![
                ("authorization".to_string(), "Bearer k".to_string()),
                ("content-type".to_string(), "application/json".to_string())
            ]
        );
        let raw = body.as_deref().unwrap();
        assert_eq!(
            raw,
            "{\"model\":\"tts-1\",\"voice\":\"__phantombot_probe__\",\"input\":\".\",\"response_format\":\"mp3\"}"
        );
    }

    #[test]
    fn voice_options_retry_without_a_format_when_pcm_only_models_reject_mp3() {
        let mut http = FakeVoiceHttp::new(vec![
            json_reply(
                json!({ "error": { "message": "Only response_format=\"pcm\" is supported, not mp3." } }),
                400,
            ),
            json_reply(
                json!({ "error": { "message": "Unknown voice. Supported voices: Kore, Puck." } }),
                400,
            ),
        ]);
        let got = fetch_open_ai_voice_options("k", "gemini-tts", OPENAI_BASE_URL, &mut http);
        assert_eq!(got, vec!["Kore", "Puck"]);
        let first: Value = serde_json::from_str(http.calls[0].3.as_deref().unwrap()).unwrap();
        let second: Value = serde_json::from_str(http.calls[1].3.as_deref().unwrap()).unwrap();
        assert_eq!(first["response_format"], "mp3");
        assert!(second.get("response_format").is_none());
    }

    #[test]
    fn voice_options_return_empty_on_401_and_network_error() {
        let mut http = FakeVoiceHttp::new(vec![json_reply(
            json!({ "error": { "message": "401" } }),
            401,
        )]);
        assert!(fetch_open_ai_voice_options("bad", "tts-1", OPENAI_BASE_URL, &mut http).is_empty());
        let mut http = FakeVoiceHttp::new(vec![VoiceHttpReply::Failed {
            message: "ECONNREFUSED".into(),
        }]);
        assert!(fetch_open_ai_voice_options("k", "tts-1", OPENAI_BASE_URL, &mut http).is_empty());
    }

    #[test]
    fn validate_voice_accepts_a_voice_the_endpoint_synthesises() {
        let mut http = FakeVoiceHttp::new(vec![ok_empty()]);
        assert_eq!(
            validate_open_ai_voice(
                "k",
                "tts-1",
                "shimmer",
                "https://openrouter.ai/api/v1/",
                &mut http
            ),
            OpenAIVoiceCheck::Ok
        );
        let (_, url, _, body) = &http.calls[0];
        assert_eq!(url, "https://openrouter.ai/api/v1/audio/speech");
        assert_eq!(
            body.as_deref().unwrap(),
            "{\"model\":\"tts-1\",\"voice\":\"shimmer\",\"input\":\".\",\"response_format\":\"mp3\"}"
        );
    }

    #[test]
    fn validate_voice_proves_a_valid_voice_after_a_pcm_only_model_rejects_mp3() {
        let mut http = FakeVoiceHttp::new(vec![
            json_reply(
                json!({ "error": { "message": "Gemini only supports response_format=\"pcm\". Got \"mp3\"." } }),
                400,
            ),
            ok_empty(),
        ]);
        assert_eq!(
            validate_open_ai_voice("k", "gemini-tts", "Kore", OPENAI_BASE_URL, &mut http),
            OpenAIVoiceCheck::Ok
        );
        let first: Value = serde_json::from_str(http.calls[0].3.as_deref().unwrap()).unwrap();
        let second: Value = serde_json::from_str(http.calls[1].3.as_deref().unwrap()).unwrap();
        assert_eq!(first["response_format"], "mp3");
        assert!(second.get("response_format").is_none());
    }

    #[test]
    fn validate_voice_reports_a_rejection_and_the_supported_voices() {
        let mut http = FakeVoiceHttp::new(vec![json_reply(
            json!({
                "error": {
                    "message": "Invalid value: 'ballad'. Supported values are: 'alloy', 'echo' and 'nova'."
                }
            }),
            400,
        )]);
        match validate_open_ai_voice("k", "tts-1", "ballad", OPENAI_BASE_URL, &mut http) {
            OpenAIVoiceCheck::Rejected { error, supported } => {
                assert_eq!(
                    error,
                    "HTTP 400: Invalid value: 'ballad'. Supported values are: 'alloy', 'echo' and 'nova'."
                );
                assert_eq!(supported, vec!["alloy", "echo", "nova"]);
            }
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    #[test]
    fn validate_voice_rejection_without_a_message_is_plain_http_status() {
        let mut http = FakeVoiceHttp::new(vec![json_reply(json!({}), 400)]);
        assert_eq!(
            validate_open_ai_voice("k", "tts-1", "nova", OPENAI_BASE_URL, &mut http),
            OpenAIVoiceCheck::Rejected {
                error: "HTTP 400".into(),
                supported: Vec::new(),
            }
        );
    }

    #[test]
    fn validate_voice_account_scoped_errors_do_not_masquerade_as_bad_voices() {
        for status in [401u16, 403, 429, 500, 502, 503] {
            let mut http =
                FakeVoiceHttp::new(vec![VoiceHttpReply::Response { status, json: None }]);
            assert_eq!(
                validate_open_ai_voice("bad", "tts-1", "nova", OPENAI_BASE_URL, &mut http),
                OpenAIVoiceCheck::Ok,
                "status {status}"
            );
        }
    }

    #[test]
    fn validate_voice_network_failure_is_not_a_bad_voice() {
        let mut http = FakeVoiceHttp::new(vec![VoiceHttpReply::Failed {
            message: "ECONNRESET".into(),
        }]);
        assert_eq!(
            validate_open_ai_voice("k", "tts-1", "nova", OPENAI_BASE_URL, &mut http),
            OpenAIVoiceCheck::Ok
        );
    }
}
