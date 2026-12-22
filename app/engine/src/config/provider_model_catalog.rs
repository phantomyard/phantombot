//! The LAST-RESORT model catalogue: ask the provider itself
//! (`src/lib/providerModelCatalog.ts`).
//!
//! WHY THIS EXISTS. The wizard's model pickers are fed by `pi --list-models`,
//! which only knows about providers Pi already holds a key for — and only after
//! Pi's own auth store or an injected env var has taken effect. When any link in
//! that chain is missing (no `pi` on PATH, a key Pi hasn't picked up yet, a
//! provider Pi doesn't enumerate) the picker collapsed to a single `(none)` row
//! and asked the operator to type a model id from memory. Nobody knows
//! `anthropic/claude-sonnet-4.6` by heart; a searchable list is the whole point.
//!
//! So when the catalogue for the chosen provider comes back empty, we ask the
//! provider's OWN models endpoint with the key the operator just typed. Those
//! are the models that account can actually use — always current, nothing to
//! keep in sync in this repo, which is exactly why this is a live fetch and not
//! a hardcoded list of model names that would rot within a release.
//!
//! Endpoints are shared with `provider_key_probe` (same hosts, same auth); this
//! module reads the response body the probe throws away.
//!
//! Failure is never fatal: any error, timeout or unexpected shape returns `[]`
//! and the picker falls back to free-text entry exactly as before.

use std::time::Duration;

use serde_json::Value;

use crate::config::pi_custom_provider::{
    custom_provider_spec, resolve_custom_provider_base_url, PHANTOOPS_PROVIDER,
};
use crate::config::pi_models::PiModel;
use crate::config::provider_key_probe::{openai_compatible_base, BROWSER_UA, PROBE_TIMEOUT_MS};

/// `CATALOG_ENDPOINTS`: providers whose model list is NOT at an OpenAI-shaped
/// `{base}/models`.
///
/// Deliberately separate from the probe's table even where the host matches:
/// the probe asks for ONE row (`limit=1`) because it only wants the status
/// code, and OpenRouter's probe hits `/key`, which returns no models at all.
/// Here we want the whole catalogue.
fn catalog_endpoint(provider_id: &str, key: &str) -> Option<(String, Vec<(String, String)>)> {
    match provider_id {
        "anthropic" => Some((
            "https://api.anthropic.com/v1/models?limit=1000".to_string(),
            vec![
                ("x-api-key".to_string(), key.to_string()),
                ("anthropic-version".to_string(), "2023-06-01".to_string()),
            ],
        )),
        "google" => Some((
            "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000".to_string(),
            vec![("x-goog-api-key".to_string(), key.to_string())],
        )),
        // Public — no key needed, which is what lets the picker fill in before
        // Pi has been keyed at all.
        "openrouter" => Some(("https://openrouter.ai/api/v1/models".to_string(), vec![])),
        _ => None,
    }
}

/// Where to GET a full model list, and how to authenticate it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEndpoint {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub auth_required: bool,
}

/// `endpointFor`: `base_url` is the operator's endpoint and only matters for
/// the bring-your-own-endpoint providers (issue #694): their `/models` lives
/// wherever they say it does. For PhantomOps it defaults to the gateway, so a
/// personal token alone is enough.
pub fn endpoint_for(
    provider_id: &str,
    key: &str,
    base_url: Option<&str>,
) -> Option<CatalogEndpoint> {
    if let Some(_spec) = custom_provider_spec(Some(provider_id)) {
        let base = resolve_custom_provider_base_url(provider_id, base_url)?;
        return Some(CatalogEndpoint {
            url: format!("{base}/models"),
            // A self-hosted OpenAI-compatible server may be unauthenticated
            // (Ollama, LM Studio, llama.cpp) — an empty Bearer is worse than no
            // header at all, and PhantomOps genuinely requires the token.
            headers: if key.is_empty() {
                vec![]
            } else {
                vec![("Authorization".to_string(), format!("Bearer {key}"))]
            },
            auth_required: provider_id == PHANTOOPS_PROVIDER,
        });
    }
    if let Some((url, headers)) = catalog_endpoint(provider_id, key) {
        return Some(CatalogEndpoint {
            url,
            headers,
            auth_required: true,
        });
    }
    if let Some(base) = openai_compatible_base(provider_id) {
        return Some(CatalogEndpoint {
            url: format!("{base}/models"),
            headers: vec![("Authorization".to_string(), format!("Bearer {key}"))],
            auth_required: true,
        });
    }
    None
}

/// Pull model ids out of a provider response.
///
/// Three shapes cover every endpoint we call: OpenAI-compatible and Anthropic
/// both return `{ data: [{ id }] }`, Google returns `{ models: [{ name }] }`
/// with a `models/` prefix to strip, and OpenRouter returns the OpenAI shape
/// plus an `architecture.input_modalities` array we read image support from;
/// OpenCode puts MIME types under `modalities.input` instead.
pub fn parse_models(provider_id: &str, body: &Value) -> Vec<PiModel> {
    let mut rows: Vec<PiModel> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    let obj = match body.as_object() {
        Some(obj) => obj,
        None => return rows,
    };
    let list: &[Value] = match obj.get("data").and_then(Value::as_array) {
        Some(list) => list,
        None => match obj.get("models").and_then(Value::as_array) {
            Some(list) => list,
            None => return rows,
        },
    };

    for entry in list {
        let e = match entry.as_object() {
            Some(e) => e,
            None => continue,
        };
        // Vision is only claimed when the provider says so. An unknown
        // capability counts as text-only, so the wizard still ASKS for a vision
        // delegate rather than silently routing images at a model that cannot
        // see them. OpenCode lists MIME types (`image/png`) under
        // `modalities.input`.
        let architecture_modalities = e
            .get("architecture")
            .and_then(Value::as_object)
            .and_then(|arch| arch.get("input_modalities"))
            .and_then(Value::as_array);
        let inputs: &[Value] = match architecture_modalities {
            Some(inputs) => inputs,
            None => match e.get("input_modalities").and_then(Value::as_array) {
                Some(inputs) => inputs,
                None => match e
                    .get("modalities")
                    .and_then(Value::as_object)
                    .and_then(|oc| oc.get("input"))
                    .and_then(Value::as_array)
                {
                    Some(inputs) => inputs,
                    None => &[],
                },
            },
        };
        let supports_images = inputs.iter().any(|m| {
            m.as_str()
                .map(|s| s == "image" || s.starts_with("image/"))
                .unwrap_or(false)
        });

        // `e.id ?? e.name` — a JSON null id falls through to the name.
        let raw_id = match e.get("id") {
            Some(Value::Null) | None => e.get("name"),
            Some(other) => Some(other),
        };
        let model = match raw_id.and_then(Value::as_str) {
            Some(model) => model.trim(),
            None => continue,
        };
        // Google prefixes every name with "models/"; `pi --model` wants the
        // bare id.
        let bare = model.strip_prefix("models/").unwrap_or(model);
        if bare.is_empty() || !seen.insert(bare.to_string()) {
            continue;
        }
        rows.push(PiModel {
            provider: provider_id.to_string(),
            model: bare.to_string(),
            supports_images,
        });
    }
    rows
}

/// Put a provider's DEFAULT model first.
///
/// The PhantomOps gateway already publishes `phantomops/auto` first
/// (`backend/openai_gateway.py`), but the pickers pre-select index 0, and the
/// default is a product decision rather than an incidental ordering: the whole
/// point of the provider is that the token runs the user's full phantom. Stated
/// here so it survives a server-side reordering.
fn order_defaults(provider_id: &str, models: Vec<PiModel>) -> Vec<PiModel> {
    let preferred = match custom_provider_spec(Some(provider_id)).and_then(|s| s.default_model) {
        Some(preferred) => preferred,
        None => return models,
    };
    if !models.iter().any(|m| m.model == preferred) {
        return models;
    }
    let mut ordered: Vec<PiModel> = models
        .iter()
        .filter(|m| m.model == preferred)
        .cloned()
        .collect();
    ordered.extend(models.into_iter().filter(|m| m.model != preferred));
    ordered
}

/// The GET seam: tests drive the body parsing without a network.
pub trait ModelCatalogFetcher {
    /// GET `url` with `headers` and return the parsed JSON body. An error is
    /// any failure before a 2xx JSON body arrives (timeout, DNS, TLS, non-2xx,
    /// malformed JSON).
    fn fetch_json(&mut self, url: &str, headers: &[(String, String)]) -> Result<Value, String>;
}

/// The real fetch: one HTTPS GET, 10 s timeout, rustls via ring.
pub struct LiveModelCatalogFetcher;

impl ModelCatalogFetcher for LiveModelCatalogFetcher {
    fn fetch_json(&mut self, url: &str, headers: &[(String, String)]) -> Result<Value, String> {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_millis(PROBE_TIMEOUT_MS))
                .build()
                .map_err(|e| e.to_string())?;
            let mut rb = client.get(url);
            for (k, v) in headers {
                rb = rb.header(k.as_str(), v.as_str());
            }
            let res = rb.send().await.map_err(|e| {
                if e.is_timeout() {
                    "timed out after 10s".to_string()
                } else {
                    e.to_string()
                }
            })?;
            if !res.status().is_success() {
                return Err(format!("HTTP {}", res.status().as_u16()));
            }
            let body = res.bytes().await.map_err(|e| e.to_string())?;
            serde_json::from_slice::<Value>(&body).map_err(|e| e.to_string())
        })
    }
}

/// Live model catalogue for one provider against an injectable fetcher, or
/// `[]` if it can't be fetched.
///
/// `key` may be empty for providers whose catalogue is public (OpenRouter, and
/// an unauthenticated self-hosted OpenAI-compatible server) — everyone else
/// needs one, and without it we return `[]` rather than firing an
/// unauthenticated request we know will 401.
pub fn fetch_provider_models_with(
    fetcher: &mut dyn ModelCatalogFetcher,
    provider_id: &str,
    key: &str,
    base_url: Option<&str>,
) -> Vec<PiModel> {
    let trimmed = key.trim();
    let endpoint = match endpoint_for(provider_id, trimmed, base_url) {
        Some(endpoint) => endpoint,
        None => return vec![],
    };
    // OpenRouter's /models is public, and a self-hosted OpenAI-compatible server
    // may be too; everything else authenticates.
    if trimmed.is_empty() && provider_id != "openrouter" && endpoint.auth_required {
        return vec![];
    }
    let mut headers: Vec<(String, String)> =
        vec![("User-Agent".to_string(), BROWSER_UA.to_string())];
    for (k, v) in &endpoint.headers {
        if let Some(slot) = headers
            .iter_mut()
            .find(|(ek, _)| ek.eq_ignore_ascii_case(k))
        {
            slot.1 = v.clone();
        } else {
            headers.push((k.clone(), v.clone()));
        }
    }
    match fetcher.fetch_json(&endpoint.url, &headers) {
        Ok(body) => order_defaults(provider_id, parse_models(provider_id, &body)),
        Err(_) => vec![],
    }
}

/// Live model catalogue for one provider, or `[]` if it can't be fetched.
pub fn fetch_provider_models(provider_id: &str, key: &str, base_url: Option<&str>) -> Vec<PiModel> {
    fetch_provider_models_with(&mut LiveModelCatalogFetcher, provider_id, key, base_url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A fetch stub that records the request and answers with one JSON body.
    struct StubFetcher {
        body: Value,
        ok: bool,
        calls: Vec<(String, Vec<(String, String)>)>,
    }

    impl StubFetcher {
        fn new(body: Value) -> Self {
            StubFetcher {
                body,
                ok: true,
                calls: Vec::new(),
            }
        }
        fn failing(body: Value) -> Self {
            StubFetcher {
                body,
                ok: false,
                calls: Vec::new(),
            }
        }
        fn header<'a>(&'a self, index: usize, name: &str) -> Option<&'a str> {
            self.calls
                .get(index)?
                .1
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        }
    }

    impl ModelCatalogFetcher for StubFetcher {
        fn fetch_json(&mut self, url: &str, headers: &[(String, String)]) -> Result<Value, String> {
            self.calls.push((url.to_string(), headers.to_vec()));
            if self.ok {
                Ok(self.body.clone())
            } else {
                Err("HTTP 500".to_string())
            }
        }
    }

    struct ThrowingFetcher;

    impl ModelCatalogFetcher for ThrowingFetcher {
        fn fetch_json(&mut self, _: &str, _: &[(String, String)]) -> Result<Value, String> {
            Err("network down".to_string())
        }
    }

    fn model(provider: &str, name: &str, supports_images: bool) -> PiModel {
        PiModel {
            provider: provider.to_string(),
            model: name.to_string(),
            supports_images,
        }
    }

    #[test]
    fn reads_the_openai_shaped_list_and_needs_no_key_for_openrouter() {
        let mut fetcher = StubFetcher::new(json!({
            "data": [
                {"id": "anthropic/claude-sonnet-4.6", "architecture": {"input_modalities": ["text", "image"]}},
                {"id": "deepseek/deepseek-v4-pro", "architecture": {"input_modalities": ["text"]}},
            ]
        }));
        let models = fetch_provider_models_with(&mut fetcher, "openrouter", "", None);
        assert_eq!(
            models,
            vec![
                model("openrouter", "anthropic/claude-sonnet-4.6", true),
                model("openrouter", "deepseek/deepseek-v4-pro", false),
            ]
        );
        // Public catalogue endpoint, NOT the probe's /key.
        assert_eq!(fetcher.calls[0].0, "https://openrouter.ai/api/v1/models");
    }

    #[test]
    fn strips_googles_models_prefix_so_pi_model_accepts_the_id() {
        let mut fetcher = StubFetcher::new(json!({
            "models": [{"name": "models/gemini-2.5-pro"}]
        }));
        let models = fetch_provider_models_with(&mut fetcher, "google", "k", None);
        assert_eq!(models, vec![model("google", "gemini-2.5-pro", false)]);
    }

    #[test]
    fn authenticates_openai_compatible_providers_with_a_bearer_key() {
        let mut fetcher = StubFetcher::new(json!({"data": [{"id": "gpt-5.2"}]}));
        fetch_provider_models_with(&mut fetcher, "openai", "sk-test", None);
        assert_eq!(fetcher.calls[0].0, "https://api.openai.com/v1/models");
        assert_eq!(fetcher.header(0, "Authorization"), Some("Bearer sk-test"));
    }

    #[test]
    fn opencode_go_lists_models_with_the_key_and_reads_mime_typed_image_input() {
        let mut fetcher = StubFetcher::new(json!({
            "data": [
                {"id": "deepseek-v4.1-flash", "modalities": {"input": ["text", "image/png"]}},
                {"id": "glm-5.3-flash", "modalities": {"input": ["text"]}},
            ]
        }));
        let models = fetch_provider_models_with(&mut fetcher, "opencode-go", "sk-go", None);
        assert_eq!(
            models,
            vec![
                model("opencode-go", "deepseek-v4.1-flash", true),
                model("opencode-go", "glm-5.3-flash", false),
            ]
        );
        assert_eq!(
            fetcher.calls[0].0,
            "https://opencode.ai/inference/go/v1/models"
        );
        assert_eq!(fetcher.header(0, "Authorization"), Some("Bearer sk-go"));
    }

    #[test]
    fn opencode_zen_uses_its_own_base() {
        let mut fetcher = StubFetcher::new(json!({"data": [{"id": "claude-sonnet-4-6"}]}));
        fetch_provider_models_with(&mut fetcher, "opencode", "sk-zen", None);
        assert_eq!(
            fetcher.calls[0].0,
            "https://opencode.ai/inference/v1/models"
        );
    }

    #[test]
    fn anthropic_gets_its_own_header_shape_and_a_full_page_limit() {
        let mut fetcher = StubFetcher::new(json!({"data": [{"id": "claude-sonnet-4-6"}]}));
        fetch_provider_models_with(&mut fetcher, "anthropic", "sk-ant", None);
        assert!(fetcher.calls[0].0.contains("limit=1000"));
        assert_eq!(fetcher.header(0, "x-api-key"), Some("sk-ant"));
        assert_eq!(fetcher.header(0, "anthropic-version"), Some("2023-06-01"));
    }

    #[test]
    fn no_key_means_no_request_for_providers_that_require_one() {
        let mut fetcher = StubFetcher::new(json!({"data": [{"id": "gpt-5.2"}]}));
        assert!(fetch_provider_models_with(&mut fetcher, "openai", "", None).is_empty());
        assert!(fetcher.calls.is_empty());
    }

    #[test]
    fn unknown_provider_non_2xx_and_throw_all_degrade_to_empty() {
        let mut ok = StubFetcher::new(json!({"data": [{"id": "x"}]}));
        assert!(fetch_provider_models_with(&mut ok, "no-such-provider", "k", None).is_empty());

        let mut bad = StubFetcher::failing(json!({"data": [{"id": "x"}]}));
        assert!(fetch_provider_models_with(&mut bad, "openai", "k", None).is_empty());

        assert!(fetch_provider_models_with(&mut ThrowingFetcher, "openai", "k", None).is_empty());
    }

    #[test]
    fn duplicate_ids_collapse_so_the_picker_never_shows_a_model_twice() {
        let mut fetcher = StubFetcher::new(json!({"data": [{"id": "gpt-5.2"}, {"id": "gpt-5.2"}]}));
        let models = fetch_provider_models_with(&mut fetcher, "openai", "k", None);
        assert_eq!(models.len(), 1);
    }

    #[test]
    fn openai_compatible_asks_the_operators_endpoint_not_a_hardcoded_vendor() {
        let mut fetcher = StubFetcher::new(json!({"data": [{"id": "llama3.1:70b"}]}));
        let models = fetch_provider_models_with(
            &mut fetcher,
            "openai-compatible",
            "sk-local",
            Some("http://localhost:11434/v1/"),
        );
        assert_eq!(fetcher.calls[0].0, "http://localhost:11434/v1/models");
        assert_eq!(fetcher.header(0, "Authorization"), Some("Bearer sk-local"));
        assert_eq!(
            models,
            vec![model("openai-compatible", "llama3.1:70b", false)]
        );
    }

    #[test]
    fn an_unauthenticated_self_hosted_server_is_queried_with_no_auth_header() {
        let mut fetcher = StubFetcher::new(json!({"models": [{"name": "qwen2.5-coder:7b"}]}));
        let models = fetch_provider_models_with(
            &mut fetcher,
            "openai-compatible",
            "",
            Some("http://localhost:11434/v1"),
        );
        assert_eq!(fetcher.calls.len(), 1);
        assert_eq!(fetcher.header(0, "Authorization"), None);
        assert_eq!(
            models.iter().map(|m| m.model.as_str()).collect::<Vec<_>>(),
            vec!["qwen2.5-coder:7b"]
        );
    }

    #[test]
    fn no_base_url_means_no_request_at_all() {
        let mut fetcher = StubFetcher::new(json!({"data": [{"id": "x"}]}));
        assert!(
            fetch_provider_models_with(&mut fetcher, "openai-compatible", "k", None).is_empty()
        );
        assert!(fetcher.calls.is_empty());
    }

    #[test]
    fn phantomops_defaults_to_the_gateway_and_needs_its_token() {
        let mut fetcher = StubFetcher::new(json!({"data": [{"id": "phantomops/auto"}]}));
        assert!(fetch_provider_models_with(&mut fetcher, "phantomops", "", None).is_empty());
        assert!(fetcher.calls.is_empty());

        let models = fetch_provider_models_with(&mut fetcher, "phantomops", "pok_x", None);
        assert_eq!(fetcher.calls[0].0, "https://phantomops.app/api/v1/models");
        assert_eq!(fetcher.header(0, "Authorization"), Some("Bearer pok_x"));
        assert_eq!(
            models.iter().map(|m| m.model.as_str()).collect::<Vec<_>>(),
            vec!["phantomops/auto"]
        );
    }

    #[test]
    fn phantomops_auto_is_first_even_when_the_server_lists_it_last() {
        let mut fetcher = StubFetcher::new(json!({
            "data": [
                {"id": "openrouter/foo"},
                {"id": "anthropic/bar"},
                {"id": "phantomops/auto"},
            ]
        }));
        let models = fetch_provider_models_with(&mut fetcher, "phantomops", "pok_x", None);
        assert_eq!(
            models.iter().map(|m| m.model.as_str()).collect::<Vec<_>>(),
            vec!["phantomops/auto", "openrouter/foo", "anthropic/bar"]
        );
    }

    #[test]
    fn a_base_url_passed_for_a_catalog_provider_is_ignored() {
        let mut fetcher = StubFetcher::new(json!({"data": [{"id": "gpt-5.2"}]}));
        fetch_provider_models_with(
            &mut fetcher,
            "openai",
            "sk-test",
            Some("https://evil.example/v1"),
        );
        assert_eq!(fetcher.calls[0].0, "https://api.openai.com/v1/models");
    }

    #[test]
    fn endpoint_for_mirrors_the_probe_tables() {
        assert_eq!(endpoint_for("no-such-provider", "k", None), None);
        let openrouter = endpoint_for("openrouter", "", None).unwrap();
        assert_eq!(openrouter.url, "https://openrouter.ai/api/v1/models");
        assert!(openrouter.headers.is_empty());
        assert!(openrouter.auth_required);
        let phantomops = endpoint_for("phantomops", "", None).unwrap();
        assert!(phantomops.headers.is_empty());
        assert!(phantomops.auth_required);
        let compatible = endpoint_for("openai-compatible", "", Some("http://h/v1")).unwrap();
        assert!(!compatible.auth_required);
    }

    #[test]
    fn parse_models_ignores_bad_shapes_and_non_string_ids() {
        assert!(parse_models("openai", &json!(null)).is_empty());
        assert!(parse_models("openai", &json!([{"id": "x"}])).is_empty());
        assert!(parse_models("openai", &json!({"data": "nope"})).is_empty());
        let models = parse_models(
            "openai",
            &json!({"data": [{"id": 42}, {"id": "  gpt-5.2  "}, {"id": null, "name": "named"}, null, {"id": ""}]}),
        );
        assert_eq!(
            models,
            vec![
                model("openai", "gpt-5.2", false),
                model("openai", "named", false)
            ]
        );
    }

    #[test]
    fn parse_models_reads_top_level_input_modalities_and_null_id_falls_back_to_name() {
        let models = parse_models(
            "opencode",
            &json!({"data": [{"id": null, "name": "x", "input_modalities": ["text", "image"]}]}),
        );
        assert_eq!(models, vec![model("opencode", "x", true)]);
    }
}
