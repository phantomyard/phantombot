//! Voice settings of the embeddable engine (`src/engine/voice.ts`): what a
//! provider can do and whether one direction's settings can be stored. The
//! provider list and the live key check follow with the dispatcher.

use serde_json::{Map, Value};

use crate::{
    config::specialized_providers::{voice_preset, VoiceModality},
    engine_errors::{EngineError, EngineErrorCode},
    js,
};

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
}
