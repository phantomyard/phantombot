//! `engine.providers` (`src/engine/providers.ts`): the model providers an
//! application can offer its user, a key check for one of them, and that
//! account's model list.
//!
//! These are the building blocks the `phantombot harness` wizard uses, so an
//! app can drive the same flow in its own UI. Nothing here stores anything: a
//! key passed to [`check_provider`] is used for the provider's own models
//! endpoint and then dropped; it reaches the vault only through `configure`.

use serde_json::{json, Map, Value};

use crate::config::{
    pi_bundled_models::bundled_provider_models,
    pi_custom_provider::{
        custom_provider_allows_keyless, custom_provider_spec, normalize_base_url, uses_auto_routing,
    },
    pi_models::{PiModel, PI_PROVIDER_CATALOG},
    provider_key_probe::{
        probe_provider_key, provider_key_checkable, KeyProbeResult, KeyProbeStatus,
    },
    provider_model_catalog::fetch_provider_models,
};
use crate::engine_errors::{EngineError, EngineErrorCode};
use crate::js;

const MAX_KEY_CHARS: usize = 4096;
const MAX_BASE_URL_CHARS: usize = 2048;

/// The calls [`check_provider`] makes. The first two run side by side.
pub trait ProviderBackends: Sync {
    fn probe(&self, id: &str, key: &str, base_url: Option<&str>) -> KeyProbeResult;
    /// The provider's live list; `[]` when it cannot be read.
    fn models(&self, id: &str, key: &str, base_url: Option<&str>) -> Vec<PiModel>;
    /// The shipped list, used when `models` comes back empty.
    fn bundled(&self, id: &str) -> Vec<PiModel>;
}

pub struct LiveProviderBackends;

impl ProviderBackends for LiveProviderBackends {
    fn probe(&self, id: &str, key: &str, base_url: Option<&str>) -> KeyProbeResult {
        probe_provider_key(id, key, base_url)
    }
    fn models(&self, id: &str, key: &str, base_url: Option<&str>) -> Vec<PiModel> {
        fetch_provider_models(id, key, base_url)
    }
    fn bundled(&self, id: &str) -> Vec<PiModel> {
        bundled_provider_models(id)
    }
}

/// `ProviderCheck`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCheck {
    /// `Invalid` only when the provider explicitly refused the key (401/403),
    /// the one verdict an app should block on.
    pub status: KeyProbeStatus,
    /// Human-readable evidence. Never contains the key.
    pub detail: String,
    pub models: Vec<PiModel>,
}

impl ProviderCheck {
    pub fn to_value(&self) -> Value {
        let models: Vec<Value> = (self.models.iter())
            .map(|m| json!({"id": m.model, "supportsImages": m.supports_images}))
            .collect();
        json!({"status": self.status.as_str(), "detail": self.detail, "models": models})
    }
}

/// `listProviders()`: every provider the native engine can run, in menu order.
pub fn list_providers() -> Value {
    PI_PROVIDER_CATALOG
        .iter()
        .map(|p| {
            let id = Some(p.id);
            let custom = custom_provider_spec(id);
            let mut row = json!({
                "id": p.id,
                "label": p.label,
                "needsBaseUrl": custom.is_some_and(|c| c.needs_base_url),
                "keyOptional": custom_provider_allows_keyless(id),
                "checkable": provider_key_checkable(p.id),
                "autoModel": uses_auto_routing(id),
            });
            if let Some(model) = custom.and_then(|c| c.default_model) {
                row["defaultModel"] = json!(model);
            }
            if let Some(custom) = custom {
                row["keyLabel"] = json!(custom.key_label);
            }
            row
        })
        .collect()
}

fn invalid(message: impl Into<String>, provider: Option<&str>) -> EngineError {
    match provider {
        None => EngineError::new(EngineErrorCode::InvalidArgument, message),
        Some(provider) => {
            let mut details = Map::new();
            details.insert("provider".into(), json!(provider));
            EngineError::with_details(EngineErrorCode::InvalidArgument, message, details)
        }
    }
}

/// `checkProvider(providerId, apiKey, { baseUrl })`: check the key and list
/// the models that account can use.
///
/// `models` is the live list; the shipped one when that cannot be read; `[]`
/// when the key was rejected, a required key is missing, or a bring-your-own
/// endpoint's list could not be read. An empty list is not by itself a reason
/// to reject the key.
pub fn check_provider(
    provider_id: &str,
    api_key: &str,
    base_url: Option<&str>,
    backends: &dyn ProviderBackends,
) -> Result<ProviderCheck, EngineError> {
    if !PI_PROVIDER_CATALOG.iter().any(|p| p.id == provider_id) {
        return Err(invalid("unknown provider", Some(provider_id)));
    }
    if api_key.encode_utf16().count() > MAX_KEY_CHARS {
        return Err(invalid("apiKey must be a string", None));
    }
    if base_url.is_some_and(|url| url.encode_utf16().count() > MAX_BASE_URL_CHARS) {
        return Err(invalid("baseUrl must be a string", None));
    }
    let spec = custom_provider_spec(Some(provider_id));
    let mut normalized = None;
    if let Some(url) = base_url.filter(|url| !js::trim(url).is_empty()) {
        // Only bring-your-own-endpoint providers honour a base URL; anywhere
        // else the probe would send the key to the provider's own host while
        // the caller believes it chose the endpoint.
        if spec.is_none() {
            return Err(invalid(
                format!("provider '{provider_id}' does not take a baseUrl"),
                Some(provider_id),
            ));
        }
        // A malformed URL is reported as malformed, not as missing.
        let url = normalize_base_url(Some(url)).map_err(|e| invalid(e, Some(provider_id)))?;
        normalized = Some(url);
    }
    if normalized.is_none() && spec.is_some_and(|s| s.needs_base_url) {
        return Err(invalid(
            format!("provider '{provider_id}' needs a baseUrl"),
            Some(provider_id),
        ));
    }
    let url = normalized.as_deref();
    let (probe, live) = std::thread::scope(|scope| {
        let live = scope.spawn(|| backends.models(provider_id, api_key, url));
        let probe = backends.probe(provider_id, api_key, url);
        (probe, live.join().unwrap_or_default())
    });
    // No models for a key the provider refused, nor for a required key the
    // caller never supplied, even when the catalogue is public (OpenRouter): a
    // list there reads as proof the key is fine.
    let no_key = js::trim(api_key).is_empty() && !custom_provider_allows_keyless(Some(provider_id));
    let models = if probe.status == KeyProbeStatus::Invalid || no_key {
        Vec::new()
    } else if live.is_empty() && spec.is_none() {
        // Never for bring-your-own endpoints: their models are whatever that
        // server runs.
        backends.bundled(provider_id)
    } else {
        live
    };
    Ok(ProviderCheck {
        status: probe.status,
        detail: probe.detail,
        models,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    type Call = (&'static str, String, String, Option<String>);

    struct Fake {
        status: KeyProbeStatus,
        live: bool,
        calls: Mutex<Vec<Call>>,
    }

    impl Fake {
        fn new(status: KeyProbeStatus, live: bool) -> Self {
            Fake {
                status,
                live,
                calls: Mutex::default(),
            }
        }
        fn note(&self, kind: &'static str, id: &str, key: &str, url: Option<&str>) {
            let call = (kind, id.into(), key.into(), url.map(str::to_string));
            self.calls.lock().unwrap().push(call);
        }
        /// The two side-by-side calls arrive in either order.
        fn calls(&self) -> Vec<Call> {
            let mut calls = self.calls.lock().unwrap().clone();
            calls.sort();
            calls
        }
    }

    fn model(id: &str, name: &str, supports_images: bool) -> PiModel {
        PiModel {
            provider: id.into(),
            model: name.into(),
            supports_images,
        }
    }

    impl ProviderBackends for Fake {
        fn probe(&self, id: &str, key: &str, url: Option<&str>) -> KeyProbeResult {
            self.note("probe", id, key, url);
            KeyProbeResult {
                status: self.status,
                detail: "HTTP 200".into(),
            }
        }
        fn models(&self, id: &str, key: &str, url: Option<&str>) -> Vec<PiModel> {
            self.note("models", id, key, url);
            if !self.live {
                return Vec::new();
            }
            vec![model(id, "m-text", false), model(id, "m-vision", true)]
        }
        fn bundled(&self, id: &str) -> Vec<PiModel> {
            self.note("bundled", id, "", None);
            vec![model(id, "pi-bundled", true)]
        }
    }

    const VERIFIED: KeyProbeStatus = KeyProbeStatus::Verified;
    const INVALID: KeyProbeStatus = KeyProbeStatus::Invalid;
    const UNVERIFIED: KeyProbeStatus = KeyProbeStatus::Unverified;

    fn names(check: &ProviderCheck) -> Vec<&str> {
        check.models.iter().map(|m| m.model.as_str()).collect()
    }

    fn row(id: &str) -> Value {
        let list = list_providers();
        let found = list.as_array().unwrap().iter().find(|p| p["id"] == id);
        found.unwrap().clone()
    }

    #[test]
    fn the_catalogue_carries_the_wizards_own_flags() {
        let list = list_providers();
        let ids: std::collections::BTreeSet<_> = (list.as_array().unwrap().iter())
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids.len(), PI_PROVIDER_CATALOG.len());

        assert_eq!(
            row("openrouter"),
            json!({"id": "openrouter", "label": "OpenRouter", "needsBaseUrl": false,
                "keyOptional": false, "checkable": true, "autoModel": false})
        );
        let own = row("openai-compatible");
        assert_eq!(own["needsBaseUrl"], true);
        assert_eq!(own["keyOptional"], true);
        assert!(own["keyLabel"].is_string() && own.get("defaultModel").is_none());
        let ops = row("phantomops");
        assert_eq!(ops["needsBaseUrl"], false);
        assert_eq!(ops["keyOptional"], false);
        assert_eq!(ops["autoModel"], true);
        assert_eq!(ops["defaultModel"], "phantomops/auto");
        assert!(ops["keyLabel"].as_str().unwrap().contains("pok_"));
    }

    #[test]
    fn a_provider_marked_uncheckable_really_has_no_check() {
        for id in ["anthropic", "openai", "phantomops", "zai", "minimax"] {
            assert_eq!(row(id)["checkable"], true, "{id}");
        }
        assert_eq!(row("ant-ling")["checkable"], false);
        assert_eq!(row("cloudflare-workers-ai")["checkable"], false);
        // The probe answers these before any request, so this needs no network.
        for p in list_providers().as_array().unwrap() {
            if p["checkable"] == false {
                let id = p["id"].as_str().unwrap();
                let probe = probe_provider_key(id, "k", None);
                assert_eq!(probe.status, UNVERIFIED);
                assert_eq!(probe.detail, format!("no known check for provider '{id}'"));
            }
        }
    }

    #[test]
    fn an_accepted_key_returns_the_accounts_models() {
        let fake = Fake::new(VERIFIED, true);
        let check = check_provider("openrouter", "sk-test", None, &fake).unwrap();
        assert_eq!(
            check.to_value(),
            json!({"status": "verified", "detail": "HTTP 200", "models": [
                {"id": "m-text", "supportsImages": false},
                {"id": "m-vision", "supportsImages": true},
            ]})
        );
        let call = |kind| (kind, "openrouter".to_string(), "sk-test".to_string(), None);
        assert_eq!(fake.calls(), [call("models"), call("probe")]);
    }

    #[test]
    fn a_refused_or_missing_key_lists_nothing() {
        for live in [true, false] {
            let fake = Fake::new(INVALID, live);
            let check = check_provider("openrouter", "bad", None, &fake).unwrap();
            assert_eq!((check.status, names(&check)), (INVALID, vec![]));
        }
        let fake = Fake::new(UNVERIFIED, true);
        let check = check_provider("openrouter", "  ", None, &fake).unwrap();
        assert!(check.models.is_empty());
        // A server that may run without a key still lists what it reports.
        let url = Some("http://127.0.0.1:11434/v1");
        let check = check_provider("openai-compatible", "", url, &fake).unwrap();
        assert_eq!(names(&check), ["m-text", "m-vision"]);
    }

    #[test]
    fn the_shipped_list_fills_in_only_for_known_providers_without_a_live_one() {
        let empty = Fake::new(UNVERIFIED, false);
        let check = check_provider("minimax", "sk-x", None, &empty).unwrap();
        assert_eq!(names(&check), ["pi-bundled"]);
        let url = Some("http://localhost:11434/v1");
        let check = check_provider("openai-compatible", "", url, &empty).unwrap();
        assert!(check.models.is_empty());

        let live = Fake::new(UNVERIFIED, true);
        let check = check_provider("zai", "sk-x", None, &live).unwrap();
        assert_eq!(names(&check), ["m-text", "m-vision"]);
        assert!(!live.calls().iter().any(|c| c.0 == "bundled"));
    }

    #[test]
    fn a_model_list_that_blows_up_keeps_the_key_verdict() {
        struct Broken;
        impl ProviderBackends for Broken {
            fn probe(&self, _: &str, _: &str, _: Option<&str>) -> KeyProbeResult {
                KeyProbeResult {
                    status: VERIFIED,
                    detail: "HTTP 200".into(),
                }
            }
            fn models(&self, _: &str, _: &str, _: Option<&str>) -> Vec<PiModel> {
                std::panic::resume_unwind(Box::new("boom"))
            }
            fn bundled(&self, _: &str) -> Vec<PiModel> {
                Vec::new()
            }
        }
        let check = check_provider("openai", "k", None, &Broken).unwrap();
        assert_eq!((check.status, names(&check)), (VERIFIED, vec![]));
    }

    #[test]
    fn a_base_url_is_normalised_required_or_refused() {
        let fake = Fake::new(VERIFIED, true);
        let refused = |id: &str, url: Option<&str>| {
            let error = check_provider(id, "k", url, &fake).unwrap_err();
            assert_eq!(error.code, EngineErrorCode::InvalidArgument);
            assert_eq!(error.details.unwrap()["provider"], id);
            error.message
        };
        let own = "openai-compatible";
        assert!(refused("anthropic", Some("https://proxy.example/v1")).contains("does not take"));
        assert!(refused(own, None).contains("needs a baseUrl"));
        assert!(refused(own, Some("   ")).contains("needs a baseUrl"));
        for bad in ["localhost:11434/v1", "ftp://x/v1", "not a url"] {
            assert!(refused(own, Some(bad)).contains("http://"), "{bad}");
        }
        assert!(fake.calls().is_empty());

        for (id, given, sent) in [
            (
                own,
                " http://127.0.0.1:11434/v1 ",
                "http://127.0.0.1:11434/v1",
            ),
            (
                own,
                "http://127.0.0.1:11434/v1/chat/completions",
                "http://127.0.0.1:11434/v1",
            ),
            (
                "phantomops",
                "https://dev.example/api/v1/",
                "https://dev.example/api/v1",
            ),
        ] {
            let fake = Fake::new(VERIFIED, true);
            check_provider(id, "k", Some(given), &fake).unwrap();
            assert!(fake.calls().iter().all(|c| c.3.as_deref() == Some(sent)));
        }
    }

    #[test]
    fn bad_arguments_are_refused_before_any_request() {
        let fake = Fake::new(VERIFIED, true);
        let long = "x".repeat(5000);
        for (id, key, url) in [
            ("nope", "k", None),
            ("openai", long.as_str(), None),
            ("openai-compatible", "k", Some(long.as_str())),
        ] {
            let error = check_provider(id, key, url, &fake).unwrap_err();
            assert_eq!(error.code, EngineErrorCode::InvalidArgument);
        }
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn the_real_probe_never_echoes_the_key() {
        use std::io::{Read, Write};
        for (code, status) in [(200, VERIFIED), (401, INVALID), (500, UNVERIFIED)] {
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/v1", server.local_addr().unwrap());
            let answers = std::thread::spawn(move || {
                for _ in 0..2 {
                    let (mut socket, _) = server.accept().unwrap();
                    let mut request = Vec::new();
                    let mut byte = [0u8; 1];
                    while !request.ends_with(b"\r\n\r\n") && socket.read(&mut byte).unwrap() > 0 {
                        request.push(byte[0]);
                    }
                    let body = r#"{"data":[]}"#;
                    let head = format!(
                        "HTTP/1.1 {code} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all((head + body).as_bytes()).unwrap();
                }
            });
            let check = check_provider(
                "openai-compatible",
                "sk-secret-123",
                Some(&url),
                &LiveProviderBackends,
            )
            .unwrap();
            answers.join().unwrap();
            assert_eq!(check.status, status);
            assert!(!check.detail.contains("sk-secret-123"));
        }
    }
}
