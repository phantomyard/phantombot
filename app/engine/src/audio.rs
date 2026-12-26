//! `lib/audio.ts`: speech out (`ttsSupport`, `synthesize`) and speech in
//! (`sttSupport`, `transcribe`) over the ElevenLabs and OpenAI-compatible
//! providers, with `voiceForDirection` and `voiceApiKey` under both.
//!
//! `Config.voice` is the TS-shaped JSON the R1 loader builds (camelCase keys),
//! so this reads it as a `serde_json::Value` exactly like `config.voice.*`.
//! The HTTP call and the vault lookup are injection seams (`AudioHttp`,
//! `SecretLookup`) so tests never open a socket or a vault.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::config::Config;
use crate::telegram_send::{multipart_bytes, BOUNDARY};
use crate::version::VERSION;
use crate::voice::{
    is_unsupported_speech_format_error, normalize_open_ai_compatible_base_url, ELEVENLABS_KEY_ENV,
    OPENAI_COMPATIBLE_KEY_ENV,
};

/// `AUDIO_FETCH_TIMEOUT_MS`: a hung provider must never wedge the caller.
pub const AUDIO_FETCH_TIMEOUT_MS: u64 = 60_000;

/// `SynthesizedAudio`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SynthesizedAudio {
    pub data: Vec<u8>,
    /// MIME returned by the provider (or implied by the requested format).
    pub mime: String,
}

/// `AudioSupport` (the `{ ok: false }` arms; `Ok` is `{ ok: true }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioSupport {
    Ok,
    ProviderNone { provider: String },
    ProviderNoStt { provider: String },
    ProviderRemoved { provider: String },
    KeyMissing { provider: String, env_var: String },
}

impl AudioSupport {
    pub fn is_ok(&self) -> bool {
        matches!(self, AudioSupport::Ok)
    }
}

/// `getPersonaSecret(config, name)` as the audio path uses it.
pub type SecretLookup<'a> = &'a dyn Fn(&Config, &str) -> Option<String>;

/// The production lookup: the config's persona vault, then the guarded env.
pub fn persona_secret(config: &Config, name: &str) -> Option<String> {
    crate::decision_model_cli::get_persona_secret(config, "", name)
}

/// One HTTP response as the providers read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioHttpResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

impl AudioHttpResponse {
    fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// The form an STT provider takes: the note plus one text field, the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioForm {
    pub audio: Vec<u8>,
    pub mime: String,
    pub model_field: &'static str,
    pub model: String,
}

/// `fetchImpl` for a POST. `Err` = the fetch itself threw (network).
pub trait AudioHttp {
    fn post_form(
        &self,
        url: &str,
        headers: &[(&str, String)],
        form: &AudioForm,
        timeout: Duration,
    ) -> Result<AudioHttpResponse, String>;

    fn post_json(
        &self,
        url: &str,
        headers: &[(&str, String)],
        body: &Value,
        timeout: Duration,
    ) -> Result<AudioHttpResponse, String>;
}

/// The real fetcher: reqwest on a current-thread runtime.
pub struct ReqwestAudioHttp;

impl ReqwestAudioHttp {
    fn post(
        &self,
        url: &str,
        headers: &[(&str, String)],
        content_type: &str,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> Result<AudioHttpResponse, String> {
        crate::telegram_send::ensure_crypto_provider();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(async {
            let client = reqwest::Client::builder()
                .timeout(timeout)
                .user_agent(format!("phantombot/{VERSION}"))
                .build()
                .map_err(|e| e.to_string())?;
            let mut req = client
                .post(url)
                .header("content-type", content_type)
                .body(payload);
            for (k, v) in headers {
                req = req.header(*k, v.as_str());
            }
            let res = req.send().await.map_err(|e| e.to_string())?;
            let status = res.status().as_u16();
            let content_type = res
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let body = res.bytes().await.map_err(|e| e.to_string())?.to_vec();
            Ok(AudioHttpResponse {
                status,
                content_type,
                body,
            })
        })
    }
}

impl AudioHttp for ReqwestAudioHttp {
    fn post_form(
        &self,
        url: &str,
        headers: &[(&str, String)],
        form: &AudioForm,
        timeout: Duration,
    ) -> Result<AudioHttpResponse, String> {
        let body = multipart_bytes(
            &[(form.model_field.to_string(), form.model.clone())],
            "file",
            "voice.ogg",
            &form.mime,
            &form.audio,
        );
        let content_type = format!("multipart/form-data; boundary={BOUNDARY}");
        self.post(url, headers, &content_type, body, timeout)
    }

    fn post_json(
        &self,
        url: &str,
        headers: &[(&str, String)],
        body: &Value,
        timeout: Duration,
    ) -> Result<AudioHttpResponse, String> {
        let payload = serde_json::to_vec(body).map_err(|e| e.to_string())?;
        self.post(url, headers, "application/json", payload, timeout)
    }
}

fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// `voiceForDirection(config, direction)` on the `voice` block alone.
pub fn voice_for_direction(voice: &Value, direction: &str) -> Value {
    let Some(d) = voice.get(direction).filter(|d| d.is_object()) else {
        return voice.clone();
    };
    if !crate::js::truthy(d.get("enabled")) {
        return json!({ "provider": "none" });
    }
    let s = |k: &str| Value::String(str_at(d, k).unwrap_or("").to_string());
    if str_at(d, "provider") == Some("elevenlabs") {
        let mut out = Map::new();
        out.insert("provider".into(), json!("elevenlabs"));
        out.insert("stt".into(), d.clone());
        if let Some(k) = d.get("keyEnv").filter(|k| !k.is_null()) {
            out.insert("keyEnv".into(), k.clone());
        }
        out.insert(
            "elevenlabs".into(),
            json!({
                "voiceId": s("voice"),
                "modelId": s("model"),
                "stability": 1,
                "similarityBoost": 0.7,
                "style": 0.8,
            }),
        );
        return Value::Object(out);
    }
    let speed = d
        .get("speed")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or(json!(1));
    json!({
        "provider": "openai-compatible",
        "openaiCompatible": {
            "baseUrl": s("baseUrl"),
            "keyEnv": s("keyEnv"),
            "sttModel": s("model"),
            "ttsModel": s("model"),
            "voice": s("voice"),
            "speed": speed,
        },
    })
}

fn provider_of(voice: &Value) -> String {
    str_at(voice, "provider").unwrap_or("none").to_string()
}

/// `voiceApiKey(config)` for an already direction-resolved `voice` block.
pub(crate) fn voice_api_key(
    config: &Config,
    voice: &Value,
    secret: SecretLookup<'_>,
) -> Option<String> {
    match provider_of(voice).as_str() {
        "elevenlabs" => {
            let name = str_at(voice, "keyEnv").unwrap_or(ELEVENLABS_KEY_ENV);
            secret(config, name)
        }
        "openai-compatible" => {
            let key_env = voice
                .get("openaiCompatible")
                .and_then(|o| str_at(o, "keyEnv"))
                .filter(|k| !k.is_empty())?;
            secret(config, key_env)
        }
        _ => None,
    }
}

/// The key [`transcribe`] will ask for.
pub fn stt_api_key(config: &Config, secret: SecretLookup<'_>) -> Option<String> {
    let voice = voice_for_direction(&config.voice, "stt");
    voice_api_key(config, &voice, secret)
}

/// `ttsSupport(config)`.
pub fn tts_support(config: &Config, secret: SecretLookup<'_>) -> AudioSupport {
    support(config, "tts", secret)
}

/// `sttSupport(config)`.
pub fn stt_support(config: &Config, secret: SecretLookup<'_>) -> AudioSupport {
    support(config, "stt", secret)
}

fn support(config: &Config, direction: &str, secret: SecretLookup<'_>) -> AudioSupport {
    let voice = voice_for_direction(&config.voice, direction);
    let provider = provider_of(&voice);
    if provider == "none" {
        return AudioSupport::ProviderNone { provider };
    }
    if provider == "azure_edge" {
        return AudioSupport::ProviderRemoved { provider };
    }
    let default_env = match provider.as_str() {
        "elevenlabs" => ELEVENLABS_KEY_ENV,
        "openai-compatible" => OPENAI_COMPATIBLE_KEY_ENV,
        // ENV_KEY_FOR_PROVIDER[unknown] is undefined in TS.
        _ => "undefined",
    };
    let env_var = match str_at(&voice, "keyEnv") {
        Some(k) => k.to_string(),
        None if provider == "openai-compatible" => voice
            .get("openaiCompatible")
            .and_then(|o| str_at(o, "keyEnv"))
            .unwrap_or(default_env)
            .to_string(),
        None => default_env.to_string(),
    };
    if voice_api_key(config, &voice, secret).is_some_and(|k| !k.is_empty()) {
        AudioSupport::Ok
    } else {
        AudioSupport::KeyMissing { provider, env_var }
    }
}

/// `synthesize(config, text, fetchImpl)`.
pub fn synthesize(
    config: &Config,
    text: &str,
    http: &dyn AudioHttp,
    secret: SecretLookup<'_>,
) -> Result<SynthesizedAudio, String> {
    let voice = voice_for_direction(&config.voice, "tts");
    let p = provider_of(&voice);
    let key = voice_api_key(config, &voice, secret).filter(|k| !k.is_empty());
    match p.as_str() {
        "elevenlabs" => {
            let Some(key) = key else {
                return Err("no ElevenLabs API key in the persona vault".into());
            };
            let cfg = voice.get("elevenlabs").cloned().unwrap_or(Value::Null);
            elevenlabs_tts(&key, text, &cfg, http)
        }
        "openai-compatible" => {
            let Some(key) = key else {
                return Err("no OpenAI-compatible API key in the persona vault".into());
            };
            let cfg = voice.get("openaiCompatible").cloned().unwrap_or(Value::Null);
            openai_compatible_tts(&key, text, &cfg, http)
        }
        "azure_edge" => Err(
            "Azure Edge TTS was removed — run `phantombot voice` and choose ElevenLabs or OpenAI Compatible"
                .into(),
        ),
        _ => Err("TTS provider is 'none'".into()),
    }
}

/// Why a voice note has no transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscribeError {
    /// `{ ok: false, error }`: the provider was asked and gave no transcript.
    Failed(String),
    /// `transcribe` threw: a success status with a body that is not an object.
    Threw(String),
}

/// `transcribe(config, audio, mime, fetchImpl)`.
pub fn transcribe(
    config: &Config,
    audio: Vec<u8>,
    mime: &str,
    http: &dyn AudioHttp,
    secret: SecretLookup<'_>,
) -> Result<String, TranscribeError> {
    let failed = |e: &str| Err(TranscribeError::Failed(e.to_string()));
    let voice = voice_for_direction(&config.voice, "stt");
    let p = provider_of(&voice);
    let key = voice_api_key(config, &voice, secret).filter(|k| !k.is_empty());
    let (url, header, model_field, model, label, missing) = match p.as_str() {
        "elevenlabs" => {
            let Some(key) = key else {
                return failed("no ElevenLabs API key in the persona vault");
            };
            let model = voice.get("stt").and_then(|s| str_at(s, "model"));
            (
                "https://api.elevenlabs.io/v1/speech-to-text".to_string(),
                ("xi-api-key", key),
                "model_id",
                model.unwrap_or("scribe_v1"),
                "elevenlabs scribe HTTP",
                "no transcript text in scribe response",
            )
        }
        "openai-compatible" => {
            let Some(key) = key else {
                return failed("no OpenAI-compatible API key in the persona vault");
            };
            let cfg = voice.get("openaiCompatible").unwrap_or(&Value::Null);
            let base = normalize_open_ai_compatible_base_url(str_at(cfg, "baseUrl").unwrap_or(""));
            (
                format!("{base}/audio/transcriptions"),
                ("authorization", format!("Bearer {key}")),
                "model",
                str_at(cfg, "sttModel").unwrap_or(""),
                "OpenAI-compatible STT endpoint/model unavailable (HTTP",
                "no transcript text in whisper response",
            )
        }
        "azure_edge" => return failed(
            "Azure Edge TTS was removed — run `phantombot voice` and choose ElevenLabs or OpenAI Compatible",
        ),
        _ => return failed(&format!(
            "STT not supported for provider '{p}' — configure ElevenLabs or OpenAI Compatible to accept voice messages"
        )),
    };
    let form = AudioForm {
        audio,
        mime: blob_type(mime),
        model_field,
        model: model.to_string(),
    };
    let timeout = Duration::from_millis(AUDIO_FETCH_TIMEOUT_MS);
    let res = http
        .post_form(&url, &[header], &form, timeout)
        .map_err(|e| TranscribeError::Failed(format!("network: {e}")))?;
    if !res.ok() {
        let close = if model_field == "model" { ")" } else { "" };
        return failed(&format!(
            "{label} {}{close}: {}",
            res.status,
            utf16_prefix(&body_text(&res), 200)
        ));
    }
    let body: Value = serde_json::from_str(body_text(&res).trim_start_matches('\u{FEFF}'))
        .map_err(|e| TranscribeError::Threw(e.to_string()))?;
    if body.is_null() {
        return Err(TranscribeError::Threw("response body is null".into()));
    }
    match str_at(&body, "text") {
        Some(text) => Ok(text.to_string()),
        None => failed(missing),
    }
}

/// `new Blob([audio], { type: mime || "audio/ogg" }).type` as a form part
/// carries it. The sender names the type, so one that is not plain printable
/// ASCII is dropped, as `Blob` does: it cannot add a header line to the form.
fn blob_type(mime: &str) -> String {
    match mime {
        "" => "audio/ogg".into(),
        m if m.bytes().all(|b| (0x20..=0x7e).contains(&b)) => m.to_ascii_lowercase(),
        _ => "application/octet-stream".into(),
    }
}

/// `String.prototype.slice(0, n)` in UTF-16 code units.
pub(crate) fn utf16_prefix(s: &str, n: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for c in s.chars() {
        let w = c.len_utf16();
        if units + w > n {
            break;
        }
        units += w;
        out.push(c);
    }
    out
}

fn body_text(res: &AudioHttpResponse) -> String {
    String::from_utf8_lossy(&res.body).into_owned()
}

/// `encodeURIComponent`.
fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Copy the fields `JSON.stringify` would emit (undefined drops out).
fn copy_present(out: &mut Map<String, Value>, to: &str, from: &Value, key: &str) {
    if let Some(v) = from.get(key).filter(|v| !v.is_null()) {
        out.insert(to.into(), v.clone());
    }
}

fn elevenlabs_tts(
    api_key: &str,
    text: &str,
    cfg: &Value,
    http: &dyn AudioHttp,
) -> Result<SynthesizedAudio, String> {
    let voice_id = str_at(cfg, "voiceId").unwrap_or("");
    let url = format!(
        "https://api.elevenlabs.io/v1/text-to-speech/{}?output_format=opus_48000_128",
        encode_uri_component(voice_id)
    );
    let mut settings = Map::new();
    copy_present(&mut settings, "stability", cfg, "stability");
    copy_present(&mut settings, "similarity_boost", cfg, "similarityBoost");
    copy_present(&mut settings, "style", cfg, "style");
    let mut body = Map::new();
    body.insert("text".into(), json!(text));
    copy_present(&mut body, "model_id", cfg, "modelId");
    body.insert("voice_settings".into(), Value::Object(settings));
    let res = http
        .post_json(
            &url,
            &[("xi-api-key", api_key.to_string())],
            &Value::Object(body),
            Duration::from_millis(AUDIO_FETCH_TIMEOUT_MS),
        )
        .map_err(|e| format!("network: {e}"))?;
    if !res.ok() {
        return Err(format!(
            "elevenlabs HTTP {}: {}",
            res.status,
            utf16_prefix(&body_text(&res), 200)
        ));
    }
    Ok(SynthesizedAudio {
        data: res.body,
        mime: "audio/ogg".into(),
    })
}

/// `isRawPcmMime`.
fn is_raw_pcm_mime(mime: &str) -> bool {
    matches!(
        mime.to_ascii_lowercase().as_str(),
        "audio/pcm" | "audio/l16" | "audio/x-pcm"
    )
}

/// `pcmOnlyEndpoints`: (baseUrl, model) pairs known to reject mp3, probed once
/// per process.
static PCM_ONLY_ENDPOINTS: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn pcm_only(key: &str) -> bool {
    PCM_ONLY_ENDPOINTS
        .lock()
        .map(|g| g.as_ref().is_some_and(|s| s.contains(key)))
        .unwrap_or(false)
}

fn remember_pcm_only(key: String) {
    if let Ok(mut g) = PCM_ONLY_ENDPOINTS.lock() {
        g.get_or_insert_with(HashSet::new).insert(key);
    }
}

fn openai_compatible_tts(
    api_key: &str,
    text: &str,
    cfg: &Value,
    http: &dyn AudioHttp,
) -> Result<SynthesizedAudio, String> {
    let base = normalize_open_ai_compatible_base_url(str_at(cfg, "baseUrl").unwrap_or(""));
    let tts_model = str_at(cfg, "ttsModel").unwrap_or("");
    let endpoint_key = format!("{base}::{tts_model}");
    let skip_mp3 = pcm_only(&endpoint_key);
    let url = format!("{base}/audio/speech");
    let request = |prefer_mp3: bool| {
        let mut body = Map::new();
        copy_present(&mut body, "model", cfg, "ttsModel");
        copy_present(&mut body, "voice", cfg, "voice");
        body.insert("input".into(), json!(text));
        copy_present(&mut body, "speed", cfg, "speed");
        if prefer_mp3 {
            body.insert("response_format".into(), json!("mp3"));
        }
        http.post_json(
            &url,
            &[("authorization", format!("Bearer {api_key}"))],
            &Value::Object(body),
            Duration::from_millis(AUDIO_FETCH_TIMEOUT_MS),
        )
    };
    let mut err_text = String::new();
    let mut res = request(!skip_mp3).map_err(|e| format!("network: {e}"))?;
    if !res.ok() {
        err_text = body_text(&res);
        if !skip_mp3 && is_unsupported_speech_format_error(&err_text) {
            remember_pcm_only(endpoint_key);
            res = request(false).map_err(|e| format!("network: {e}"))?;
            err_text = if res.ok() {
                String::new()
            } else {
                body_text(&res)
            };
        }
    }
    if !res.ok() {
        return Err(format!(
            "OpenAI-compatible TTS endpoint/model unavailable (HTTP {}): {}",
            res.status,
            utf16_prefix(&err_text, 200)
        ));
    }
    let content_type = res
        .content_type
        .as_deref()
        .map(crate::js::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("audio/mpeg")
        .to_string();
    let mime = {
        let first = crate::js::trim(content_type.split(';').next().unwrap_or("")).to_lowercase();
        if first.is_empty() {
            "audio/mpeg".to_string()
        } else {
            first
        }
    };
    if is_raw_pcm_mime(&mime) {
        let mut buf = res.body;
        if buf.len() % 2 != 0 {
            return Err(format!(
                "{mime} payload has an odd byte count ({}): not whole 16-bit samples",
                buf.len()
            ));
        }
        // audio/L16 is RFC 2586 big-endian; audio/pcm and audio/x-pcm are
        // already little-endian. Correct into LE before the WAV header.
        if mime == "audio/l16" {
            for pair in buf.as_chunks_mut::<2>().0 {
                pair.swap(0, 1);
            }
        }
        let rate = parse_positive_content_type_param(&content_type, "rate", 24_000, 768_000);
        let channels = parse_positive_content_type_param(&content_type, "channels", 1, 32);
        return Ok(SynthesizedAudio {
            data: pcm16le_to_wav(&buf, rate, channels),
            mime: "audio/wav".into(),
        });
    }
    Ok(SynthesizedAudio {
        data: res.body,
        mime,
    })
}

/// `parsePositiveContentTypeParam`: the first `(?:^|;)\s*name=([0-9]+)` match
/// (case-insensitive); fallback unless it is a safe integer in `1..=maximum`.
fn parse_positive_content_type_param(
    content_type: &str,
    name: &str,
    fallback: u32,
    maximum: u32,
) -> u32 {
    let lower = content_type.to_lowercase();
    let needle = format!("{}=", name.to_lowercase());
    let mut starts = vec![0usize];
    starts.extend(lower.match_indices(';').map(|(i, _)| i + 1));
    for start in starts {
        let rest = lower[start..].trim_start_matches(crate::js::is_space);
        let Some(after) = rest.strip_prefix(&needle) else {
            continue;
        };
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() {
            continue;
        }
        return match digits.parse::<u64>() {
            Ok(n) if n > 0 && n <= u64::from(maximum) && n < (1u64 << 53) => n as u32,
            _ => fallback,
        };
    }
    fallback
}

/// `pcm16leToWav`: a 44-byte RIFF/WAVE header over signed 16-bit LE samples.
fn pcm16le_to_wav(pcm: &[u8], sample_rate: u32, channels: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(44 + pcm.len());
    let len = pcm.len() as u32;
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36u32.wrapping_add(len)).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(channels as u16).to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * channels * 2).to_le_bytes());
    out.extend_from_slice(&((channels * 2) as u16).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    pub(crate) fn config_with_voice(voice: Value) -> Config {
        let mut c = crate::notify::tests::bare_config();
        c.voice = voice;
        c
    }

    type Call = (String, Vec<(String, String)>, Value);

    struct FakeHttp {
        replies: RefCell<Vec<Result<AudioHttpResponse, String>>>,
        calls: RefCell<Vec<Call>>,
    }

    impl FakeHttp {
        fn new(replies: Vec<Result<AudioHttpResponse, String>>) -> Self {
            Self {
                replies: RefCell::new(replies),
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl AudioHttp for FakeHttp {
        fn post_form(
            &self,
            url: &str,
            headers: &[(&str, String)],
            form: &AudioForm,
            timeout: Duration,
        ) -> Result<AudioHttpResponse, String> {
            let body = json!({
                form.model_field: form.model,
                "mime": form.mime,
                "audio": String::from_utf8_lossy(&form.audio),
            });
            self.post_json(url, headers, &body, timeout)
        }

        fn post_json(
            &self,
            url: &str,
            headers: &[(&str, String)],
            body: &Value,
            _timeout: Duration,
        ) -> Result<AudioHttpResponse, String> {
            self.calls.borrow_mut().push((
                url.to_string(),
                headers
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect(),
                body.clone(),
            ));
            self.replies.borrow_mut().remove(0)
        }
    }

    fn reply(status: u16, ct: Option<&str>, body: &[u8]) -> Result<AudioHttpResponse, String> {
        Ok(AudioHttpResponse {
            status,
            content_type: ct.map(str::to_string),
            body: body.to_vec(),
        })
    }

    fn key(_: &Config, name: &str) -> Option<String> {
        Some(format!("key-for-{name}"))
    }
    fn no_key(_: &Config, _: &str) -> Option<String> {
        None
    }

    fn eleven() -> Value {
        json!({
            "provider": "elevenlabs",
            "elevenlabs": { "voiceId": "v id/1", "modelId": "m1", "stability": 0.5, "similarityBoost": 0.7, "style": 0.1 }
        })
    }

    fn openai(base: &str, model: &str) -> Value {
        json!({
            "provider": "openai-compatible",
            "openaiCompatible": { "baseUrl": base, "keyEnv": "OC_KEY", "sttModel": "s", "ttsModel": model, "voice": "nova", "speed": 1 }
        })
    }

    #[test]
    fn tts_support_reports_each_reason() {
        let none = config_with_voice(json!({ "provider": "none" }));
        assert_eq!(
            tts_support(&none, &key),
            AudioSupport::ProviderNone {
                provider: "none".into()
            }
        );
        let azure = config_with_voice(json!({ "provider": "azure_edge" }));
        assert!(matches!(
            tts_support(&azure, &key),
            AudioSupport::ProviderRemoved { .. }
        ));
        let el = config_with_voice(eleven());
        assert_eq!(tts_support(&el, &key), AudioSupport::Ok);
        assert_eq!(
            tts_support(&el, &no_key),
            AudioSupport::KeyMissing {
                provider: "elevenlabs".into(),
                env_var: ELEVENLABS_KEY_ENV.into()
            }
        );
        let oc = config_with_voice(openai("https://x/v1", "tts-1"));
        assert_eq!(
            tts_support(&oc, &no_key),
            AudioSupport::KeyMissing {
                provider: "openai-compatible".into(),
                env_var: "OC_KEY".into()
            }
        );
    }

    #[test]
    fn direction_block_overrides_the_legacy_provider() {
        let v = json!({
            "provider": "elevenlabs",
            "tts": { "enabled": false }
        });
        assert_eq!(
            voice_for_direction(&v, "tts"),
            json!({ "provider": "none" })
        );
        let v = json!({
            "provider": "none",
            "tts": { "enabled": true, "provider": "elevenlabs", "voice": "abc", "model": "m", "keyEnv": "EL" }
        });
        let d = voice_for_direction(&v, "tts");
        assert_eq!(d["provider"], "elevenlabs");
        assert_eq!(d["keyEnv"], "EL");
        assert_eq!(d["elevenlabs"]["voiceId"], "abc");
        assert_eq!(d["elevenlabs"]["stability"], 1);
        let v = json!({ "tts": { "enabled": true, "baseUrl": "https://o/v1", "model": "t", "voice": "x" } });
        let d = voice_for_direction(&v, "tts");
        assert_eq!(d["provider"], "openai-compatible");
        assert_eq!(d["openaiCompatible"]["keyEnv"], "");
        assert_eq!(d["openaiCompatible"]["speed"], 1);
        // Empty keyEnv: support reports key_missing with envVar "".
        let c = config_with_voice(v);
        assert_eq!(
            tts_support(&c, &key),
            AudioSupport::KeyMissing {
                provider: "openai-compatible".into(),
                env_var: String::new()
            }
        );
    }

    #[test]
    fn elevenlabs_posts_the_ts_request_and_returns_ogg() {
        let c = config_with_voice(eleven());
        let http = FakeHttp::new(vec![reply(200, Some("audio/ogg"), b"OGG")]);
        let a = synthesize(&c, "hello", &http, &key).unwrap();
        assert_eq!(
            a,
            SynthesizedAudio {
                data: b"OGG".to_vec(),
                mime: "audio/ogg".into()
            }
        );
        let calls = http.calls.borrow();
        assert_eq!(
            calls[0].0,
            "https://api.elevenlabs.io/v1/text-to-speech/v%20id%2F1?output_format=opus_48000_128"
        );
        assert_eq!(
            calls[0].1,
            vec![(
                "xi-api-key".to_string(),
                format!("key-for-{ELEVENLABS_KEY_ENV}")
            )]
        );
        assert_eq!(
            calls[0].2,
            json!({ "text": "hello", "model_id": "m1", "voice_settings": { "stability": 0.5, "similarity_boost": 0.7, "style": 0.1 } })
        );
    }

    #[test]
    fn elevenlabs_failures_carry_status_and_body_prefix() {
        let c = config_with_voice(eleven());
        let long = "e".repeat(300);
        let http = FakeHttp::new(vec![reply(401, None, long.as_bytes())]);
        let e = synthesize(&c, "x", &http, &key).unwrap_err();
        assert_eq!(e, format!("elevenlabs HTTP 401: {}", "e".repeat(200)));
        let http = FakeHttp::new(vec![Err("dns".into())]);
        assert_eq!(
            synthesize(&c, "x", &http, &key).unwrap_err(),
            "network: dns"
        );
        assert_eq!(
            synthesize(&c, "x", &http, &no_key).unwrap_err(),
            "no ElevenLabs API key in the persona vault"
        );
    }

    #[test]
    fn openai_prefers_mp3_and_keeps_the_provider_mime() {
        let c = config_with_voice(openai("https://mp3.example/v1/", "tts-a"));
        let http = FakeHttp::new(vec![reply(200, Some(" Audio/MPEG; charset=x "), b"MP3")]);
        let a = synthesize(&c, "hi", &http, &key).unwrap();
        assert_eq!(a.mime, "audio/mpeg");
        let calls = http.calls.borrow();
        assert_eq!(calls[0].0, "https://mp3.example/v1/audio/speech");
        assert_eq!(
            calls[0].1,
            vec![(
                "authorization".to_string(),
                "Bearer key-for-OC_KEY".to_string()
            )]
        );
        assert_eq!(
            calls[0].2,
            json!({ "model": "tts-a", "voice": "nova", "input": "hi", "speed": 1, "response_format": "mp3" })
        );
    }

    #[test]
    fn openai_pcm_only_endpoint_is_remembered_and_wrapped_in_wav() {
        let c = config_with_voice(openai("https://pcm.example/v1", "tts-pcm"));
        let unsupported = br#"{"error":{"message":"Unsupported response_format mp3"}}"#;
        assert!(is_unsupported_speech_format_error(
            &String::from_utf8_lossy(unsupported)
        ));
        let http = FakeHttp::new(vec![
            reply(400, None, unsupported),
            reply(
                200,
                Some("audio/L16; rate=16000; channels=2"),
                &[0x01, 0x02, 0x03, 0x04],
            ),
        ]);
        let a = synthesize(&c, "hi", &http, &key).unwrap();
        assert_eq!(a.mime, "audio/wav");
        assert_eq!(&a.data[0..4], b"RIFF");
        assert_eq!(u16::from_le_bytes([a.data[22], a.data[23]]), 2);
        assert_eq!(
            u32::from_le_bytes(a.data[24..28].try_into().unwrap()),
            16_000
        );
        // Big-endian L16 swapped into LE.
        assert_eq!(&a.data[44..], &[0x02, 0x01, 0x04, 0x03]);
        assert!(http.calls.borrow()[1].2.get("response_format").is_none());
        // Next synthesis skips the mp3 probe.
        let http = FakeHttp::new(vec![reply(200, Some("audio/pcm"), &[0, 0])]);
        let a = synthesize(&c, "hi", &http, &key).unwrap();
        assert_eq!(
            u32::from_le_bytes(a.data[24..28].try_into().unwrap()),
            24_000
        );
        assert!(http.calls.borrow()[0].2.get("response_format").is_none());
    }

    #[test]
    fn openai_odd_pcm_and_http_errors() {
        let c = config_with_voice(openai("https://odd.example/v1", "m"));
        let http = FakeHttp::new(vec![reply(200, Some("audio/pcm"), &[1, 2, 3])]);
        assert_eq!(
            synthesize(&c, "x", &http, &key).unwrap_err(),
            "audio/pcm payload has an odd byte count (3): not whole 16-bit samples"
        );
        let http = FakeHttp::new(vec![reply(500, None, b"boom")]);
        assert_eq!(
            synthesize(&c, "x", &http, &key).unwrap_err(),
            "OpenAI-compatible TTS endpoint/model unavailable (HTTP 500): boom"
        );
    }

    #[test]
    fn content_type_params_follow_the_ts_regex() {
        assert_eq!(
            parse_positive_content_type_param("audio/pcm;rate=8000", "rate", 1, 10_000),
            8000
        );
        assert_eq!(
            parse_positive_content_type_param("audio/pcm; RATE=8000", "rate", 1, 10_000),
            8000
        );
        assert_eq!(
            parse_positive_content_type_param("audio/pcm; xrate=8000", "rate", 7, 10_000),
            7
        );
        assert_eq!(
            parse_positive_content_type_param("audio/pcm; rate=0", "rate", 7, 10_000),
            7
        );
        assert_eq!(
            parse_positive_content_type_param("audio/pcm; rate=99999", "rate", 7, 10_000),
            7
        );
        assert_eq!(
            parse_positive_content_type_param("audio/pcm; rate=; rate=5", "rate", 7, 10_000),
            5
        );
    }

    #[test]
    fn none_and_azure_synthesis_errors() {
        let http = FakeHttp::new(vec![]);
        let c = config_with_voice(json!({ "provider": "none" }));
        assert_eq!(
            synthesize(&c, "x", &http, &key).unwrap_err(),
            "TTS provider is 'none'"
        );
        let c = config_with_voice(json!({ "provider": "azure_edge" }));
        assert!(synthesize(&c, "x", &http, &key)
            .unwrap_err()
            .starts_with("Azure Edge TTS was removed"));
    }

    #[test]
    fn stt_support_follows_the_stt_direction() {
        let split = config_with_voice(json!({
            "provider": "none",
            "tts": { "enabled": false },
            "stt": { "enabled": true, "provider": "elevenlabs", "keyEnv": "STT_KEY" }
        }));
        assert_eq!(stt_support(&split, &key), AudioSupport::Ok);
        assert!(!tts_support(&split, &key).is_ok());
        assert_eq!(
            stt_support(&split, &no_key),
            AudioSupport::KeyMissing {
                provider: "elevenlabs".into(),
                env_var: "STT_KEY".into()
            }
        );
        for provider in ["none", "azure_edge"] {
            let c = config_with_voice(json!({ "provider": provider }));
            assert!(!stt_support(&c, &key).is_ok());
        }
    }

    #[test]
    fn openai_transcription_uses_its_own_model() {
        let c = config_with_voice(openai("https://stt.example/v1/", "tts-a"));
        let http = FakeHttp::new(vec![reply(200, None, br#"{"text":"hello world"}"#)]);
        let text = transcribe(&c, b"OGG".to_vec(), "Audio/OGG", &http, &key);
        assert_eq!(text, Ok("hello world".into()));
        let calls = http.calls.borrow();
        assert_eq!(calls[0].0, "https://stt.example/v1/audio/transcriptions");
        assert_eq!(calls[0].1[0].1, "Bearer key-for-OC_KEY");
        assert_eq!(
            calls[0].2,
            json!({ "model": "s", "mime": "audio/ogg", "audio": "OGG" })
        );
    }

    #[test]
    fn scribe_defaults_its_model_unless_the_stt_block_names_one() {
        let named = json!({ "stt": { "enabled": true, "provider": "elevenlabs", "model": "v2" } });
        for (voice, model) in [(eleven(), "scribe_v1"), (named, "v2")] {
            let http = FakeHttp::new(vec![reply(200, None, br#"{"text":"hi"}"#)]);
            let c = config_with_voice(voice);
            assert_eq!(transcribe(&c, Vec::new(), "", &http, &key), Ok("hi".into()));
            let calls = http.calls.borrow();
            assert_eq!(calls[0].0, "https://api.elevenlabs.io/v1/speech-to-text");
            assert_eq!(calls[0].1[0].0, "xi-api-key");
            assert_eq!(calls[0].2["model_id"], model);
            assert_eq!(calls[0].2["mime"], "audio/ogg");
        }
    }

    #[test]
    fn transcription_failures_match_typescript() {
        let ask = |voice: Value, answer: Result<AudioHttpResponse, String>| {
            let http = FakeHttp::new(vec![answer]);
            transcribe(&config_with_voice(voice), Vec::new(), "", &http, &key).unwrap_err()
        };
        let failed = |e: &str| TranscribeError::Failed(e.into());
        let oc = || openai("https://stt.example/v1", "t");
        assert_eq!(
            ask(oc(), reply(401, None, b"bad")),
            failed("OpenAI-compatible STT endpoint/model unavailable (HTTP 401): bad")
        );
        assert_eq!(
            ask(eleven(), reply(500, None, b"boom")),
            failed("elevenlabs scribe HTTP 500: boom")
        );
        assert_eq!(ask(oc(), Err("dns".into())), failed("network: dns"));
        assert_eq!(
            ask(oc(), reply(200, None, b"{}")),
            failed("no transcript text in whisper response")
        );
        assert!(matches!(
            ask(oc(), reply(200, None, b"<html>")),
            TranscribeError::Threw(_)
        ));
        assert!(matches!(
            ask(json!({ "provider": "azure_edge" }), Err(String::new())),
            TranscribeError::Failed(e) if e.starts_with("Azure Edge TTS was removed")
        ));
        assert!(matches!(
            ask(json!({ "provider": "none" }), Err(String::new())),
            TranscribeError::Failed(e) if e.starts_with("STT not supported for provider 'none'")
        ));
    }

    #[test]
    fn a_hostile_mime_cannot_reach_the_form_headers() {
        assert_eq!(
            blob_type("audio/ogg\r\nX-Evil: 1"),
            "application/octet-stream"
        );
        assert_eq!(
            blob_type("audio/ogg; codecs=opus"),
            "audio/ogg; codecs=opus"
        );
    }
}
