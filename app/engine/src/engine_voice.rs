//! Voice settings of the embeddable engine (`src/engine/voice.ts`): the
//! providers, the live key check, and whether one direction's settings can be
//! stored.

use serde_json::{json, Map, Value};

use crate::{
    config::specialized_providers::{voice_preset, VoiceModality, VOICE_PRESETS},
    engine_errors::{EngineError, EngineErrorCode},
    js,
    voice::{
        elevenlabs_defaults, fetch_open_ai_audio_models, fetch_open_ai_voice_options,
        open_ai_voice_menu_options, validate_elevenlabs_key, validate_open_ai_compatible_key,
        validate_open_ai_voice, ElevenLabsKeyCheck, OpenAIAudioModality, OpenAIVoiceCheck,
        OpenAiKeyCheck, VoiceHttp, VoiceHttpReply,
    },
};

const MAX_KEY: usize = 65_536;
const MAX_TEXT: usize = 512;

fn invalid(message: impl Into<String>) -> EngineError {
    EngineError::new(EngineErrorCode::InvalidArgument, message)
}

fn chars(s: &str) -> usize {
    s.encode_utf16().count()
}

/// A preset provider becomes the transport it runs on; anything else stays as
/// given. The preset's base URL always wins, so its key never goes to a host
/// the caller chose.
pub fn resolve_voice_provider(direction: &Map<String, Value>) -> Map<String, Value> {
    let mut out = direction.clone();
    let provider = direction.get("provider").and_then(Value::as_str);
    if let Some(preset) = voice_preset(provider) {
        out.insert("provider".into(), "openai-compatible".into());
        out.insert("baseUrl".into(), preset.base_url.into());
    }
    out
}

/// False only for a preset that offers no models of `modality`.
pub fn supports_modality(provider: Option<&str>, modality: VoiceModality) -> bool {
    voice_preset(provider).is_none_or(|preset| preset.offers(modality))
}

/// `validateVoiceDirection`, for settings already through
/// [`resolve_voice_provider`].
pub fn validate_voice_direction(v: &Map<String, Value>) -> Result<(), EngineError> {
    let Some(enabled) = v.get("enabled").and_then(Value::as_bool) else {
        return Err(invalid("voice.enabled must be boolean"));
    };
    // An off-only patch keeps the previous provider, model and key.
    if !enabled && v.len() == 1 {
        return Ok(());
    }
    let provider = v.get("provider").and_then(Value::as_str);
    if !matches!(provider, Some("openai-compatible" | "elevenlabs")) {
        return Err(invalid("unsupported voice provider"));
    }
    let named = |field: &str| {
        let value = v.get(field).and_then(Value::as_str);
        value.filter(|s| !s.is_empty() && chars(s) <= MAX_TEXT)
    };
    for field in ["model", "keyEnv"] {
        if named(field).is_none() {
            return Err(invalid(format!("voice.{field} is required")));
        }
    }
    if !named("keyEnv").is_some_and(is_key_env) {
        return Err(invalid("invalid voice keyEnv"));
    }
    if provider == Some("openai-compatible") {
        validate_voice_endpoint(v.get("baseUrl"))?;
    }
    if v.contains_key("voice") && named("voice").is_none() {
        return Err(invalid("invalid voice name"));
    }
    let speed = v.get("speed");
    if speed.is_some_and(|s| !s.as_f64().is_some_and(|s| (0.25..=4.0).contains(&s))) {
        return Err(invalid("voice.speed must be 0.25..4"));
    }
    Ok(())
}

/// `/^[A-Z][A-Z0-9_]{0,127}$/`.
fn is_key_env(name: &str) -> bool {
    name.len() <= 128
        && name.starts_with(|c: char| c.is_ascii_uppercase())
        && (name.bytes()).all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// `validateVoiceEndpoint`.
pub fn validate_voice_endpoint(base_url: Option<&Value>) -> Result<(), EngineError> {
    let url = base_url
        .and_then(Value::as_str)
        .filter(|url| chars(url) <= 2048)
        .and_then(|url| url::Url::parse(js::trim(url)).ok());
    let plain = url.is_some_and(|u| {
        matches!(u.scheme(), "http" | "https")
            && u.username().is_empty()
            && u.password().unwrap_or("").is_empty()
            && u.query().unwrap_or("").is_empty()
            && u.fragment().unwrap_or("").is_empty()
    });
    if plain {
        return Ok(());
    }
    Err(invalid(
        "voice.baseUrl must be an http(s) endpoint without credentials, query or fragment",
    ))
}

/// `voiceProviders()`: the presets, then ElevenLabs, then bring-your-own.
/// `transport` is how a config stores a preset.
pub fn voice_providers() -> Value {
    let modalities = |offers: &dyn Fn(VoiceModality) -> bool| -> Vec<&str> {
        let both = [VoiceModality::Tts, VoiceModality::Stt];
        both.into_iter()
            .filter(|m| offers(*m))
            .map(|m| m.id())
            .collect()
    };
    let presets = VOICE_PRESETS.iter().map(|preset| {
        json!({
            "id": preset.id,
            "label": preset.label,
            "modalities": modalities(&|m| preset.offers(m)),
            "needsBaseUrl": false,
            "transport": {"provider": "openai-compatible", "baseUrl": preset.base_url},
        })
    });
    let own = [
        ("elevenlabs", "ElevenLabs", false),
        ("openai-compatible", "OpenAI Compatible", true),
    ];
    let own = own.map(|(id, label, needs_url)| {
        json!({
            "id": id,
            "label": label,
            "modalities": modalities(&|_| true),
            "needsBaseUrl": needs_url,
        })
    });
    presets.chain(own).collect()
}

fn rejected(error: impl Into<String>) -> Value {
    json!({"ok": false, "error": error.into(), "models": [], "voices": []})
}

/// `checkVoice(input)`: check the key and list the models and voices it can
/// use, with the same discovery as the TUI.
pub fn check_voice(
    input: &Map<String, Value>,
    http: &mut dyn VoiceHttp,
) -> Result<Value, EngineError> {
    let field = |key: &str| input.get(key).and_then(Value::as_str);
    let modality = match field("modality") {
        Some("tts") => VoiceModality::Tts,
        Some("stt") => VoiceModality::Stt,
        _ => return Err(invalid("modality must be tts or stt")),
    };
    if let Some(preset) = voice_preset(field("provider")) {
        let Some(fallback) = preset.models_for(modality) else {
            return Err(invalid(format!(
                "{} has no {} models",
                preset.label,
                modality.id().to_uppercase()
            )));
        };
        let mut check = check_voice(&resolve_voice_provider(input), http)?;
        let none = check["models"].as_array().is_some_and(Vec::is_empty);
        if check["ok"] == true && none {
            // The live list says nothing about audio: offer the known models.
            let known = fallback.iter().map(|id| json!({"id": id, "voices": []}));
            check["models"] = known.collect();
        }
        return Ok(check);
    }
    let elevenlabs = match field("provider") {
        Some("elevenlabs") => true,
        Some("openai-compatible") => false,
        _ => return Err(invalid("unsupported voice provider")),
    };
    let key = field("apiKey")
        .filter(|key| chars(key) <= MAX_KEY)
        .map(js::trim)
        .ok_or_else(|| invalid("invalid voice apiKey"))?;
    if key.is_empty() {
        return Ok(rejected("Enter an API key"));
    }
    if elevenlabs {
        return check_elevenlabs(key, modality, http);
    }
    validate_voice_endpoint(input.get("baseUrl"))?;
    let url = field("baseUrl").unwrap_or_default();
    if let OpenAiKeyCheck::Invalid { error } = validate_open_ai_compatible_key(key, url, http) {
        return Ok(rejected(error));
    }
    let audio = match modality {
        VoiceModality::Tts => OpenAIAudioModality::Speech,
        VoiceModality::Stt => OpenAIAudioModality::Transcription,
    };
    let models = fetch_open_ai_audio_models(key, url, audio, http);
    let listed: Value = models
        .iter()
        .map(|m| json!({"id": m.id, "voices": m.voices}))
        .collect();
    let model = field("model").filter(|model| !model.is_empty());
    let Some(model) = model.filter(|_| modality == VoiceModality::Tts) else {
        return Ok(json!({"ok": true, "models": listed, "voices": []}));
    };
    let live = match models.iter().find(|m| m.id == model) {
        Some(known) => known.voices.clone(),
        None => fetch_open_ai_voice_options(key, model, url, http),
    };
    let voice = field("voice").filter(|voice| !voice.is_empty());
    if let Some(voice) = voice.filter(|voice| !live.iter().any(|v| v == voice)) {
        let proof = validate_open_ai_voice(key, model, voice, url, http);
        if let OpenAIVoiceCheck::Rejected { error, supported } = proof {
            let mut out = rejected(error);
            out["models"] = listed;
            out["voices"] = json!(supported);
            return Ok(out);
        }
    }
    let voices = open_ai_voice_menu_options(model, &live);
    Ok(json!({"ok": true, "models": listed, "voices": voices}))
}

fn check_elevenlabs(
    key: &str,
    modality: VoiceModality,
    http: &mut dyn VoiceHttp,
) -> Result<Value, EngineError> {
    if let ElevenLabsKeyCheck::Invalid { error } = validate_elevenlabs_key(key, http) {
        return Ok(rejected(error));
    }
    if modality == VoiceModality::Stt {
        let models = json!([{"id": "scribe_v1", "voices": []}]);
        return Ok(json!({"ok": true, "models": models, "voices": []}));
    }
    let failed = |message: String| EngineError::new(EngineErrorCode::Internal, message);
    let url = "https://api.elevenlabs.io/v1/voices";
    let body = match http.get(url, &[("xi-api-key", key)]) {
        VoiceHttpReply::Failed { message } => return Err(failed(message)),
        VoiceHttpReply::Response { status, .. } if !(200..300).contains(&status) => {
            return Ok(rejected(format!("Voice catalogue HTTP {status}")))
        }
        VoiceHttpReply::Response { json, .. } => {
            json.ok_or_else(|| failed("the voice catalogue is not JSON".into()))?
        }
    };
    let rows = body["voices"].as_array().into_iter().flatten();
    let voices: Vec<&str> = rows.filter_map(|row| row["voice_id"].as_str()).collect();
    let model = elevenlabs_defaults().model_id;
    Ok(json!({"ok": true, "models": [{"id": model, "voices": voices}], "voices": voices}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn check(v: Value) -> Result<(), String> {
        let v = resolve_voice_provider(v.as_object().unwrap());
        validate_voice_direction(&v).map_err(|e| e.message)
    }

    fn own(extra: Value) -> Value {
        let mut v = json!({"enabled": true, "provider": "openai-compatible",
            "baseUrl": "https://voice.example/v1", "model": "m", "keyEnv": "K_TTS"});
        let fields = v.as_object_mut().unwrap();
        fields.extend(extra.as_object().unwrap().clone());
        v
    }

    #[test]
    fn a_preset_always_uses_its_own_endpoint() {
        let asked = json!({"provider": "mistral", "baseUrl": "https://evil.example/v1"});
        let v = resolve_voice_provider(asked.as_object().unwrap());
        assert_eq!(v["provider"], "openai-compatible");
        assert_eq!(v["baseUrl"], "https://api.mistral.ai/v1");
        assert!(!supports_modality(Some("groq"), VoiceModality::Tts));
        assert!(supports_modality(Some("groq"), VoiceModality::Stt));
        assert!(supports_modality(Some("elevenlabs"), VoiceModality::Tts));
        assert!(supports_modality(None, VoiceModality::Tts));
    }

    #[test]
    fn a_direction_is_checked_before_it_is_stored() {
        assert_eq!(check(json!({"enabled": false})), Ok(()));
        assert_eq!(check(own(json!({"voice": "alloy", "speed": 0.25}))), Ok(()));
        let eleven =
            json!({"enabled": true, "provider": "elevenlabs", "model": "m", "keyEnv": "K"});
        assert_eq!(check(eleven), Ok(()));
        for (v, why) in [
            (json!({}), "voice.enabled must be boolean"),
            (
                json!({"enabled": false, "model": "m"}),
                "unsupported voice provider",
            ),
            (
                own(json!({"provider": "acme"})),
                "unsupported voice provider",
            ),
            (own(json!({"model": ""})), "voice.model is required"),
            (own(json!({"keyEnv": null})), "voice.keyEnv is required"),
            (own(json!({"keyEnv": "lower"})), "invalid voice keyEnv"),
            (own(json!({"voice": ""})), "invalid voice name"),
            (own(json!({"speed": 4.1})), "voice.speed must be 0.25..4"),
            (own(json!({"speed": "1"})), "voice.speed must be 0.25..4"),
        ] {
            assert_eq!(check(v.clone()), Err(why.to_string()), "{v}");
        }
    }

    #[test]
    fn an_endpoint_carries_no_credentials_query_or_fragment() {
        for url in ["http://127.0.0.1:8080/v1", "https://voice.example"] {
            assert!(validate_voice_endpoint(Some(&json!(url))).is_ok(), "{url}");
        }
        for url in [
            json!(null),
            json!(""),
            json!("voice.example/v1"),
            json!("ftp://voice.example"),
            json!("https://me:pw@voice.example"),
            json!("https://voice.example/v1?key=1"),
            json!("https://voice.example/v1#a"),
            json!(format!("https://voice.example/{}", "a".repeat(2048))),
        ] {
            assert!(validate_voice_endpoint(Some(&url)).is_err(), "{url}");
        }
    }

    #[test]
    fn providers_say_what_they_offer_and_how_they_are_stored() {
        let list = voice_providers();
        let ids: Vec<&str> = (list.as_array().unwrap().iter())
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        let known = ["openai", "openrouter", "groq", "mistral"];
        assert_eq!(ids[..4], known);
        assert_eq!(ids[4..], ["elevenlabs", "openai-compatible"]);
        assert_eq!(
            list[2],
            json!({"id": "groq", "label": "Groq", "modalities": ["stt"], "needsBaseUrl": false,
                "transport": {"provider": "openai-compatible", "baseUrl": "https://api.groq.com/openai/v1"}})
        );
        assert_eq!(
            list[5],
            json!({"id": "openai-compatible", "label": "OpenAI Compatible",
                "modalities": ["tts", "stt"], "needsBaseUrl": true})
        );
    }

    /// Answers by what the request is for, and keeps the URLs.
    #[derive(Default)]
    struct Server {
        /// `/models` rows.
        rows: Value,
        status: u16,
        /// The speech endpoint's refusal; none = it accepts the voice.
        refusal: Option<&'static str>,
        asked: Vec<String>,
    }

    impl VoiceHttp for Server {
        fn get(&mut self, url: &str, _: &[(&str, &str)]) -> VoiceHttpReply {
            self.asked.push(url.to_owned());
            let status = if self.status == 0 { 200 } else { self.status };
            let json = Some(json!({"data": self.rows, "voices": [{"voice_id": "v1"}, {}]}));
            VoiceHttpReply::Response { status, json }
        }
        fn post(&mut self, url: &str, _: &[(&str, &str)], _: &str) -> VoiceHttpReply {
            self.asked.push(url.to_owned());
            match self.refusal {
                None => VoiceHttpReply::Response {
                    status: 200,
                    json: None,
                },
                Some(message) => VoiceHttpReply::Response {
                    status: 400,
                    json: Some(json!({"error": {"message": message}})),
                },
            }
        }
    }

    fn row(id: &str, modality: &str, voices: Value) -> Value {
        json!({"id": id, "architecture": {"output_modalities": [modality]},
            "supported_voices": voices})
    }

    fn catalogue() -> Server {
        Server {
            rows: json!([
                row("speech-b", "speech", json!(["echo"])),
                row("speech-a", "speech", json!(["alloy"])),
                row("hears", "transcription", json!(null)),
                row("chat", "text", json!(null)),
            ]),
            ..Server::default()
        }
    }

    fn live(input: Value, server: &mut Server) -> Result<Value, String> {
        check_voice(input.as_object().unwrap(), server).map_err(|e| e.message)
    }

    fn ask(modality: &str, extra: Value) -> Value {
        let mut input = json!({"modality": modality, "provider": "openai-compatible",
            "baseUrl": "https://voice.example/v1", "apiKey": " k "});
        let fields = input.as_object_mut().unwrap();
        fields.extend(extra.as_object().unwrap().clone());
        input
    }

    #[test]
    fn a_check_lists_the_models_and_voices_of_its_direction() {
        let tts = live(ask("tts", json!({"model": "speech-a"})), &mut catalogue()).unwrap();
        assert_eq!(
            tts,
            json!({"ok": true, "voices": ["alloy"], "models": [
                {"id": "speech-a", "voices": ["alloy"]}, {"id": "speech-b", "voices": ["echo"]}]})
        );
        let stt = live(ask("stt", json!({"model": "hears"})), &mut catalogue()).unwrap();
        let models = json!([{"id": "hears", "voices": []}]);
        assert_eq!(stt, json!({"ok": true, "voices": [], "models": models}));
        // Without a model there is no voice menu.
        let bare = live(ask("tts", json!({})), &mut catalogue()).unwrap();
        assert_eq!(bare["voices"], json!([]));
        let denied = &mut Server {
            status: 401,
            ..catalogue()
        };
        let denied = live(ask("tts", json!({})), denied).unwrap();
        assert_eq!(denied, rejected("401 Unauthorized \u{2014} wrong key"));
    }

    #[test]
    fn a_voice_outside_the_list_has_to_be_proven() {
        let own = || ask("tts", json!({"model": "speech-a", "voice": "custom"}));
        assert_eq!(live(own(), &mut catalogue()).unwrap()["ok"], true);
        let server = &mut Server {
            refusal: Some("no such voice"),
            ..catalogue()
        };
        let refused = live(own(), server).unwrap();
        assert_eq!(refused["ok"], false);
        assert_eq!(refused["error"], "HTTP 400: no such voice");
        assert_eq!(refused["models"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_preset_asks_its_own_host_and_falls_back_to_known_models() {
        let server = &mut Server {
            rows: json!([{"id": "whisper-large-v3"}]),
            ..Server::default()
        };
        let input = ask("stt", json!({"provider": "groq"}));
        let found = live(input, server).unwrap();
        assert_eq!(found["models"][0]["id"], "whisper-large-v3-turbo");
        let groq = |url: &String| url.starts_with("https://api.groq.com/openai/v1/");
        assert!(server.asked.iter().all(groq));
        let no_tts = live(ask("tts", json!({"provider": "groq"})), server);
        assert_eq!(no_tts.unwrap_err(), "Groq has no TTS models");
    }

    #[test]
    fn elevenlabs_lists_its_voices() {
        let input = |modality| ask(modality, json!({"provider": "elevenlabs"}));
        let tts = live(input("tts"), &mut catalogue()).unwrap();
        assert_eq!(tts["voices"], json!(["v1"]));
        assert_eq!(tts["models"][0]["id"], "eleven_turbo_v2_5");
        let stt = live(input("stt"), &mut catalogue()).unwrap();
        assert_eq!(stt["models"][0]["id"], "scribe_v1");
    }

    #[test]
    fn a_bad_check_asks_nobody() {
        let server = &mut catalogue();
        for (input, why) in [
            (ask("both", json!({})), "modality must be tts or stt"),
            (
                ask("tts", json!({"provider": "acme"})),
                "unsupported voice provider",
            ),
            (ask("tts", json!({"apiKey": 7})), "invalid voice apiKey"),
            (
                ask("tts", json!({"baseUrl": "ftp://x"})),
                "voice.baseUrl must be an http(s) endpoint without credentials, query or fragment",
            ),
        ] {
            assert_eq!(live(input, server).unwrap_err(), why);
        }
        let empty = live(ask("tts", json!({"apiKey": " "})), server).unwrap();
        assert_eq!(empty, rejected("Enter an API key"));
        assert!(server.asked.is_empty());
    }
}
