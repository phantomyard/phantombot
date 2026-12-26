//! `engine.embeddings`: the embeddings setup building block for an embedding
//! app's own settings UI (`src/engine/embeddings.ts`), so the app can offer
//! what `phantombot embedding` offers on the CLI.
//!
//! Same discovery and the same proof as the wizard: the OpenAI-compatible
//! model list comes from the endpoint's Models API, and a choice is only
//! `verified` after a live one-token embed with it, which is also where
//! `dims` comes from. Nothing here stores anything: the key is sent to the
//! provider and dropped.

use std::time::Duration;

use serde_json::{Map, Value};

use crate::config::specialized_providers::{embeddings_preset, EMBEDDINGS_PRESETS};
use crate::engine_errors::{EngineError, EngineErrorCode};
use crate::js;

pub const GEMINI_EMBEDDING_MODEL: &str = "gemini-embedding-001";
pub const GEMINI_EMBEDDING_DIMS: u64 = 1536;
const MAX_KEY_CHARS: usize = 4096;
const MAX_MODEL_CHARS: usize = 512;
const PROBE_TEXT: &str = "phantombot embedding validation test";
/// `timeoutSignal(20_000)` in `checkEmbeddings`.
pub const CHECK_TIMEOUT_MS: u64 = 20_000;

/// How a config stores a preset choice: an `openai-compatible` transport on
/// the preset's own base URL. Absent for gemini and bring-your-own endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingsTransport {
    pub provider: &'static str,
    pub base_url: String,
}

/// One entry of `embeddings.providers()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingsProviderInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub needs_base_url: bool,
    /// True only for bring-your-own endpoints (a local server may need no key).
    pub key_optional: bool,
    pub transport: Option<EmbeddingsTransport>,
}

impl EmbeddingsProviderInfo {
    /// The JSON object the app receives (`id`, `label`, `needsBaseUrl`,
    /// `keyOptional`, and `transport` when present).
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("id".into(), Value::String(self.id.into()));
        out.insert("label".into(), Value::String(self.label.into()));
        out.insert("needsBaseUrl".into(), Value::Bool(self.needs_base_url));
        out.insert("keyOptional".into(), Value::Bool(self.key_optional));
        if let Some(t) = &self.transport {
            let mut transport = Map::new();
            transport.insert("provider".into(), Value::String(t.provider.into()));
            transport.insert("baseUrl".into(), Value::String(t.base_url.clone()));
            out.insert("transport".into(), Value::Object(transport));
        }
        Value::Object(out)
    }
}

/// `EmbeddingsCheck["status"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingsCheckStatus {
    /// A live one-token embed with `model` succeeded.
    Verified,
    /// The embed was refused or errored; save nothing.
    Failed,
    /// Nothing to embed with yet (no Gemini key, or no model chosen).
    Unchecked,
}

impl EmbeddingsCheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            EmbeddingsCheckStatus::Verified => "verified",
            EmbeddingsCheckStatus::Failed => "failed",
            EmbeddingsCheckStatus::Unchecked => "unchecked",
        }
    }
}

/// Result of `engine.embeddings.check()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingsCheck {
    pub status: EmbeddingsCheckStatus,
    /// Human-readable evidence. Never contains the key.
    pub detail: String,
    /// Embedding model ids the provider offers; [] when it lists none.
    pub models: Vec<String>,
    /// Vector size from the live embed; pass it as `embeddings.dims`.
    pub dims: Option<u64>,
}

impl EmbeddingsCheck {
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("status".into(), self.status.as_str().into());
        out.insert("detail".into(), self.detail.clone().into());
        out.insert("models".into(), self.models.clone().into());
        if let Some(dims) = self.dims {
            out.insert("dims".into(), dims.into());
        }
        Value::Object(out)
    }
}

/// The three live calls `checkEmbeddings` makes, injectable for tests.
pub trait EmbeddingsBackends {
    /// `geminiEmbed(key, PROBE_TEXT, { model, dims: GEMINI_EMBEDDING_DIMS })`:
    /// the vector size on success, the error text on failure.
    fn gemini(&self, key: &str, model: &str, timeout_ms: u64) -> Result<u64, String>;
    /// `openaiCompatibleEmbed(PROBE_TEXT, { baseUrl, model, apiKey })`.
    fn openai(
        &self,
        base_url: &str,
        model: &str,
        api_key: Option<&str>,
        timeout_ms: u64,
    ) -> Result<u64, String>;
    /// `fetchEmbeddingModels(baseUrl, apiKey, fetch, signal)`.
    fn models(&self, base_url: &str, api_key: &str, timeout_ms: u64)
        -> Result<Vec<String>, String>;
}

/// Gemini, Pi providers with an embeddings API, then bring-your-own endpoint.
pub fn embeddings_providers() -> Vec<EmbeddingsProviderInfo> {
    let mut out = vec![EmbeddingsProviderInfo {
        id: "gemini",
        label: "Google Gemini",
        needs_base_url: false,
        key_optional: false,
        transport: None,
    }];
    for p in EMBEDDINGS_PRESETS {
        out.push(EmbeddingsProviderInfo {
            id: p.id,
            label: p.label,
            needs_base_url: false,
            key_optional: false,
            transport: Some(EmbeddingsTransport {
                provider: "openai-compatible",
                base_url: p.base_url.to_string(),
            }),
        });
    }
    out.push(EmbeddingsProviderInfo {
        id: "openai-compatible",
        label: "OpenAI Compatible",
        needs_base_url: true,
        key_optional: true,
        transport: None,
    });
    out
}

/// A preset id becomes openai-compatible + the preset's own URL, for storage.
/// `None` (an absent embeddings block) and non-preset values pass through
/// unchanged.
pub fn resolve_embeddings_provider(em: Option<&Value>) -> Result<Option<Value>, EngineError> {
    let Some(value) = em else {
        return Ok(None);
    };
    let preset = if js::truthy(Some(value)) {
        embeddings_preset(value.get("provider").and_then(|v| v.as_str()))
    } else {
        None
    };
    let Some(preset) = preset else {
        return Ok(Some(value.clone()));
    };
    let has_key = value
        .get("apiKey")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !js::trim(s).is_empty());
    if !has_key {
        return Err(EngineError::new(
            EngineErrorCode::InvalidArgument,
            format!("embeddings.apiKey is required for {}", preset.label),
        ));
    }
    let mut out = value.as_object().cloned().unwrap_or_default();
    out.insert("provider".into(), Value::String("openai-compatible".into()));
    out.insert("baseUrl".into(), Value::String(preset.base_url.into()));
    Ok(Some(Value::Object(out)))
}

/// `redact`: `detail` never carries the key, whatever the provider's error
/// echoed.
fn redact(text: &str, key: &str) -> String {
    if key.is_empty() {
        text.to_string()
    } else {
        text.replace(key, "[key]")
    }
}

/// `typeof v === "string"` up to `max` UTF-16 code units, JS-trimmed; absent
/// is "".
fn optional_string(v: Option<&Value>, field: &str, max: usize) -> Result<String, EngineError> {
    match v {
        None => Ok(String::new()),
        Some(Value::String(s)) => {
            if s.encode_utf16().count() > max {
                return Err(EngineError::new(
                    EngineErrorCode::InvalidArgument,
                    format!("{field} must be a string"),
                ));
            }
            Ok(js::trim(s).to_string())
        }
        Some(_) => Err(EngineError::new(
            EngineErrorCode::InvalidArgument,
            format!("{field} must be a string"),
        )),
    }
}

/// `validateEndpoint`: an http(s) URL without credentials, query or fragment,
/// trailing slashes stripped. Returns the trimmed endpoint.
fn validate_endpoint(base_url: Option<&Value>) -> Result<String, EngineError> {
    const MESSAGE: &str =
        "embeddings.baseUrl must be an http(s) endpoint without credentials, query or fragment";
    let invalid = || EngineError::new(EngineErrorCode::InvalidArgument, MESSAGE);
    let Some(Value::String(s)) = base_url else {
        return Err(invalid());
    };
    if s.encode_utf16().count() > 2048 {
        return Err(invalid());
    }
    let trimmed = js::trim(s).trim_end_matches('/').to_string();
    let url = url::Url::parse(&trimmed).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "https" | "http") {
        return Err(invalid());
    }
    if !url.username().is_empty() || !url.password().unwrap_or("").is_empty() {
        return Err(invalid());
    }
    if !url.query().unwrap_or("").is_empty() || !url.fragment().unwrap_or("").is_empty() {
        return Err(invalid());
    }
    Ok(trimmed)
}

/// List the provider's embedding models and, when a model is given (Gemini
/// always has one), prove it with a live embed.
///
/// - `"verified"`: the embed succeeded; `dims` is the vector size to save.
/// - `"failed"`: the embed was refused or errored; `detail` says why.
/// - `"unchecked"`: nothing to embed with yet (no Gemini key, or no
///   OpenAI-compatible model chosen). `models` is still filled when the
///   endpoint lists any.
pub fn check_embeddings(
    input: &Value,
    backends: &dyn EmbeddingsBackends,
) -> Result<EmbeddingsCheck, EngineError> {
    if !input.is_object() && !input.is_array() {
        return Err(EngineError::new(
            EngineErrorCode::InvalidArgument,
            "embeddings check input must be an object",
        ));
    }
    let requested = input.get("provider");
    let requested_str = requested.and_then(|v| v.as_str());
    let preset = embeddings_preset(requested_str);
    let is_gemini = js::eq_str(requested, "gemini");
    let is_openai = js::eq_str(requested, "openai-compatible");
    if !is_gemini && !is_openai && preset.is_none() {
        let mut details = Map::new();
        details.insert("provider".into(), Value::String(js::to_string(requested)));
        return Err(EngineError::with_details(
            EngineErrorCode::InvalidArgument,
            "embeddings provider must be 'gemini', 'openai-compatible' or a provider from embeddings.providers()",
            details,
        ));
    }
    // A preset always uses its own endpoint, whatever baseUrl the caller sent.
    let provider = if preset.is_some() {
        "openai-compatible"
    } else {
        requested_str.unwrap_or("")
    };
    let base_url = match preset {
        Some(p) => Some(Value::String(p.base_url.into())),
        None => input.get("baseUrl").cloned(),
    };
    let key = optional_string(input.get("apiKey"), "apiKey", MAX_KEY_CHARS)?;
    let model = optional_string(input.get("model"), "model", MAX_MODEL_CHARS)?;

    if provider == "gemini" {
        let id = if model.is_empty() {
            GEMINI_EMBEDDING_MODEL.to_string()
        } else {
            model
        };
        if key.is_empty() {
            return Ok(EmbeddingsCheck {
                status: EmbeddingsCheckStatus::Unchecked,
                detail: "no key to check".into(),
                models: vec![id],
                dims: None,
            });
        }
        return Ok(match backends.gemini(&key, &id, CHECK_TIMEOUT_MS) {
            Ok(dims) => EmbeddingsCheck {
                status: EmbeddingsCheckStatus::Verified,
                detail: format!("embedded ({dims} dims)"),
                models: vec![id],
                dims: Some(dims),
            },
            Err(error) => EmbeddingsCheck {
                status: EmbeddingsCheckStatus::Failed,
                detail: redact(&error, &key),
                models: vec![id],
                dims: None,
            },
        });
    }

    if let Some(p) = preset {
        if key.is_empty() {
            return Ok(EmbeddingsCheck {
                status: EmbeddingsCheckStatus::Unchecked,
                detail: "no key to check".into(),
                models: p.models.iter().map(|s| s.to_string()).collect(),
                dims: None,
            });
        }
    }
    let base_url = validate_endpoint(base_url.as_ref())?;
    let live = backends
        .models(&base_url, &key, CHECK_TIMEOUT_MS)
        .unwrap_or_default();
    // No embedding models in the live list: the provider's known ones.
    let models = if !live.is_empty() || preset.is_none() {
        live
    } else {
        preset
            .map(|p| p.models.iter().map(|s| s.to_string()).collect())
            .unwrap_or_default()
    };
    if model.is_empty() {
        return Ok(EmbeddingsCheck {
            status: EmbeddingsCheckStatus::Unchecked,
            detail: "choose a model".into(),
            models,
            dims: None,
        });
    }
    let api_key = if key.is_empty() {
        None
    } else {
        Some(key.as_str())
    };
    Ok(
        match backends.openai(&base_url, &model, api_key, CHECK_TIMEOUT_MS) {
            Ok(dims) => EmbeddingsCheck {
                status: EmbeddingsCheckStatus::Verified,
                detail: format!("embedded ({dims} dims)"),
                models,
                dims: Some(dims),
            },
            Err(error) => EmbeddingsCheck {
                status: EmbeddingsCheckStatus::Failed,
                detail: redact(&error, &key),
                models,
                dims: None,
            },
        },
    )
}

// ---------------------------------------------------------------------------
// Live backends (geminiEmbed.ts, openaiCompatibleEmbed.ts, embeddingModels.ts)
// ---------------------------------------------------------------------------

/// The wire answers of one POST, read as TypeScript reads them.
enum PostOutcome {
    Json { status: u16, ok: bool, body: Value },
    NonJson { status: u16 },
    Network(String),
}

fn install_crypto() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

/// One blocked HTTPS POST. The runtime is current-thread, one request, as
/// `embedding_models.rs` does it.
fn post_json(url: &str, headers: &[(&str, String)], body: String, timeout_ms: u64) -> PostOutcome {
    install_crypto();
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return PostOutcome::Network(e.to_string()),
    };
    rt.block_on(async {
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .build()
        {
            Ok(c) => c,
            Err(e) => return PostOutcome::Network(e.to_string()),
        };
        let mut rb = client.post(url).header("content-type", "application/json");
        for (name, value) in headers {
            rb = rb.header(*name, value);
        }
        let res = match rb.body(body).send().await {
            Ok(r) => r,
            Err(e) => return PostOutcome::Network(e.to_string()),
        };
        let status = res.status().as_u16();
        let ok = res.status().is_success();
        let bytes = match res.bytes().await {
            Ok(b) => b,
            Err(e) => return PostOutcome::Network(e.to_string()),
        };
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(v) => PostOutcome::Json {
                status,
                ok,
                body: v,
            },
            Err(_) => PostOutcome::NonJson { status },
        }
    })
}

/// `Number(x)`: JS coercion, `None` for the non-numeric cases.
fn js_number(v: &Value) -> Option<f64> {
    let n = match v {
        Value::Null => 0.0,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => {
            let t = js::trim(s);
            if t.is_empty() {
                0.0
            } else {
                t.parse::<f64>().ok()?
            }
        }
        _ => return None,
    };
    Some(n)
}

/// The live backends: one HTTPS request each, `User-Agent` unset like Node's
/// default fetch.
#[derive(Debug, Default, Clone, Copy)]
pub struct LiveEmbeddingsBackends;

impl EmbeddingsBackends for LiveEmbeddingsBackends {
    fn gemini(&self, key: &str, model: &str, timeout_ms: u64) -> Result<u64, String> {
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:embedContent?key={}",
            crate::memory::embed::encode_uri_component(model),
            crate::memory::embed::encode_uri_component(key)
        );
        let body = format!(
            "{{\"model\":{},\"content\":{{\"parts\":[{{\"text\":{}}}]}},\"outputDimensionality\":{GEMINI_EMBEDDING_DIMS}}}",
            serde_json::to_string(&format!("models/{model}")).unwrap_or_default(),
            serde_json::to_string(PROBE_TEXT).unwrap_or_default(),
        );
        match post_json(&url, &[], body, timeout_ms) {
            PostOutcome::Network(e) => Err(format!("network: {e}")),
            PostOutcome::NonJson { status } => Err(format!("non-JSON response (HTTP {status})")),
            PostOutcome::Json { status, ok, body } => {
                if !ok {
                    let message = body
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(|m| m.as_str());
                    return Err(message
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("HTTP {status}")));
                }
                let values = body
                    .get("embedding")
                    .and_then(|e| e.get("values"))
                    .and_then(|v| v.as_array());
                let Some(values) = values.filter(|v| !v.is_empty()) else {
                    return Err("no embedding values in response".into());
                };
                for value in values {
                    if !js_number(value).is_some_and(f64::is_finite) {
                        return Err("non-numeric value in embedding".into());
                    }
                }
                Ok(values.len() as u64)
            }
        }
    }

    fn openai(
        &self,
        base_url: &str,
        model: &str,
        api_key: Option<&str>,
        timeout_ms: u64,
    ) -> Result<u64, String> {
        let base = js::trim(base_url).trim_end_matches('/');
        if base.is_empty() {
            return Err("base URL is empty".into());
        }
        let mut headers = Vec::new();
        let key = api_key.map(js::trim).unwrap_or("");
        if !key.is_empty() {
            headers.push(("authorization", format!("Bearer {key}")));
        }
        let body = format!(
            "{{\"model\":{},\"input\":{},\"encoding_format\":\"float\"}}",
            serde_json::to_string(model).unwrap_or_default(),
            serde_json::to_string(PROBE_TEXT).unwrap_or_default(),
        );
        match post_json(&format!("{base}/embeddings"), &headers, body, timeout_ms) {
            PostOutcome::Network(e) => Err(format!("network: {e}")),
            PostOutcome::NonJson { status } => Err(format!("non-JSON response (HTTP {status})")),
            PostOutcome::Json { status, ok, body } => {
                if !ok {
                    let message = body
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(|m| m.as_str())
                        .filter(|m| !m.is_empty());
                    return Err(message
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("HTTP {status}")));
                }
                let embedding = body
                    .get("data")
                    .and_then(|d| d.as_array())
                    .and_then(|rows| rows.first())
                    .and_then(|row| row.get("embedding"))
                    .and_then(|e| e.as_array());
                let Some(embedding) = embedding.filter(|e| !e.is_empty()) else {
                    return Err("no embedding in response data[0]".into());
                };
                for value in embedding {
                    let Some(n) = value
                        .as_number()
                        .and_then(|n| n.as_f64())
                        .filter(|n| n.is_finite())
                    else {
                        return Err("non-numeric value in embedding".into());
                    };
                    if !(n as f32).is_finite() {
                        return Err("embedding value overflows Float32".into());
                    }
                }
                Ok(embedding.len() as u64)
            }
        }
    }

    fn models(
        &self,
        base_url: &str,
        api_key: &str,
        _timeout_ms: u64,
    ) -> Result<Vec<String>, String> {
        Ok(crate::embedding_models::fetch_embedding_models(
            base_url, api_key,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        Gemini {
            key: String,
            model: String,
        },
        Models {
            base_url: String,
            api_key: String,
        },
        Openai {
            base_url: String,
            model: String,
            api_key: Option<String>,
        },
    }

    struct FakeBackends {
        result: Result<u64, String>,
        listed: Vec<String>,
        calls: RefCell<Vec<Call>>,
    }

    impl FakeBackends {
        fn new(ok: bool, listed: &[&str]) -> Self {
            FakeBackends {
                result: if ok {
                    Ok(8)
                } else {
                    Err("API key sk-secret not valid".into())
                },
                listed: listed.iter().map(|s| s.to_string()).collect(),
                calls: RefCell::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.borrow().clone()
        }
    }

    impl EmbeddingsBackends for FakeBackends {
        fn gemini(&self, key: &str, model: &str, _timeout_ms: u64) -> Result<u64, String> {
            self.calls.borrow_mut().push(Call::Gemini {
                key: key.into(),
                model: model.into(),
            });
            self.result.clone()
        }

        fn openai(
            &self,
            base_url: &str,
            model: &str,
            api_key: Option<&str>,
            _timeout_ms: u64,
        ) -> Result<u64, String> {
            self.calls.borrow_mut().push(Call::Openai {
                base_url: base_url.into(),
                model: model.into(),
                api_key: api_key.map(str::to_string),
            });
            self.result.clone()
        }

        fn models(
            &self,
            base_url: &str,
            api_key: &str,
            _timeout_ms: u64,
        ) -> Result<Vec<String>, String> {
            self.calls.borrow_mut().push(Call::Models {
                base_url: base_url.into(),
                api_key: api_key.into(),
            });
            Ok(self.listed.clone())
        }
    }

    fn check(input: Value, backends: &FakeBackends) -> Result<EmbeddingsCheck, EngineError> {
        check_embeddings(&input, backends)
    }

    #[test]
    fn gemini_a_live_embed_verifies_the_key_and_reports_dims() {
        let b = FakeBackends::new(true, &["text-embedding-3-small"]);
        let r = check(
            serde_json::json!({ "provider": "gemini", "apiKey": "  g-key  " }),
            &b,
        )
        .unwrap();
        assert_eq!(
            r,
            EmbeddingsCheck {
                status: EmbeddingsCheckStatus::Verified,
                detail: "embedded (8 dims)".into(),
                models: vec!["gemini-embedding-001".into()],
                dims: Some(8),
            }
        );
        assert_eq!(
            b.calls(),
            vec![Call::Gemini {
                key: "g-key".into(),
                model: "gemini-embedding-001".into(),
            }]
        );
    }

    #[test]
    fn gemini_without_a_key_checks_nothing() {
        let b = FakeBackends::new(true, &[]);
        let r = check(
            serde_json::json!({ "provider": "gemini", "apiKey": " " }),
            &b,
        )
        .unwrap();
        assert_eq!(r.status, EmbeddingsCheckStatus::Unchecked);
        assert_eq!(r.detail, "no key to check");
        assert_eq!(r.models, vec!["gemini-embedding-001".to_string()]);
        assert_eq!(r.dims, None);
        assert!(b.calls().is_empty());
    }

    #[test]
    fn a_refused_embed_fails_and_the_detail_never_carries_the_key() {
        let b = FakeBackends::new(false, &[]);
        let r = check(
            serde_json::json!({ "provider": "gemini", "apiKey": "sk-secret" }),
            &b,
        )
        .unwrap();
        assert_eq!(r.status, EmbeddingsCheckStatus::Failed);
        assert_eq!(r.dims, None);
        assert!(!r.detail.contains("sk-secret"), "detail: {}", r.detail);
        assert_eq!(r.detail, "API key [key] not valid");
    }

    #[test]
    fn gemini_honours_an_explicit_model() {
        let b = FakeBackends::new(true, &[]);
        let r = check(
            serde_json::json!({ "provider": "gemini", "apiKey": "k", "model": "m-2" }),
            &b,
        )
        .unwrap();
        assert_eq!(r.models, vec!["m-2".to_string()]);
        assert_eq!(
            b.calls(),
            vec![Call::Gemini {
                key: "k".into(),
                model: "m-2".into(),
            }]
        );
    }

    #[test]
    fn openai_compatible_lists_models_first_then_proves_the_chosen_one() {
        let b = FakeBackends::new(true, &["bge-m3", "text-embedding-3-small"]);
        let list_only = check(
            serde_json::json!({
                "provider": "openai-compatible",
                "baseUrl": "http://127.0.0.1:8082/v1/",
            }),
            &b,
        )
        .unwrap();
        assert_eq!(
            list_only,
            EmbeddingsCheck {
                status: EmbeddingsCheckStatus::Unchecked,
                detail: "choose a model".into(),
                models: vec!["bge-m3".into(), "text-embedding-3-small".into()],
                dims: None,
            }
        );
        // the trailing slash is stripped before the probe and the list call
        assert_eq!(
            b.calls(),
            vec![Call::Models {
                base_url: "http://127.0.0.1:8082/v1".into(),
                api_key: String::new(),
            }]
        );

        let b = FakeBackends::new(true, &["bge-m3", "text-embedding-3-small"]);
        let proved = check(
            serde_json::json!({
                "provider": "openai-compatible",
                "baseUrl": "https://api.example.com/v1",
                "apiKey": "k",
                "model": "bge-m3",
            }),
            &b,
        )
        .unwrap();
        assert_eq!(proved.status, EmbeddingsCheckStatus::Verified);
        assert_eq!(proved.dims, Some(8));
        assert_eq!(
            b.calls()[1],
            Call::Openai {
                base_url: "https://api.example.com/v1".into(),
                model: "bge-m3".into(),
                api_key: Some("k".into()),
            }
        );
    }

    #[test]
    fn a_keyless_local_endpoint_sends_no_key() {
        let b = FakeBackends::new(true, &[]);
        check(
            serde_json::json!({
                "provider": "openai-compatible",
                "baseUrl": "http://localhost:11434/v1",
                "model": "m",
            }),
            &b,
        )
        .unwrap();
        assert_eq!(
            b.calls()[1],
            Call::Openai {
                base_url: "http://localhost:11434/v1".into(),
                model: "m".into(),
                api_key: None,
            }
        );
    }

    #[test]
    fn bad_input_is_invalid_argument_and_reaches_no_network() {
        let b = FakeBackends::new(true, &[]);
        let err = check(serde_json::json!({ "provider": "cohere" }), &b).unwrap_err();
        assert_eq!(err.code, EngineErrorCode::InvalidArgument);
        assert_eq!(
            err.message,
            "embeddings provider must be 'gemini', 'openai-compatible' or a provider from embeddings.providers()"
        );
        assert_eq!(
            err.details.unwrap().get("provider"),
            Some(&Value::String("cohere".into()))
        );
        for base_url in [
            Value::String("ftp://x/v1".into()),
            Value::String("https://u:p@x/v1".into()),
            Value::String("https://x/v1?k=1".into()),
            Value::String("not a url".into()),
            Value::Null,
        ] {
            let err = check(
                serde_json::json!({ "provider": "openai-compatible", "baseUrl": base_url }),
                &b,
            )
            .unwrap_err();
            assert_eq!(err.code, EngineErrorCode::InvalidArgument);
            assert_eq!(
                err.message,
                "embeddings.baseUrl must be an http(s) endpoint without credentials, query or fragment"
            );
        }
        // A missing baseUrl is rejected before any request too.
        let err = check(serde_json::json!({ "provider": "openai-compatible" }), &b).unwrap_err();
        assert_eq!(err.code, EngineErrorCode::InvalidArgument);
        // Non-string apiKey
        let err = check(
            serde_json::json!({ "provider": "gemini", "apiKey": 42 }),
            &b,
        )
        .unwrap_err();
        assert_eq!(err.message, "apiKey must be a string");
        // Non-object input
        let err = check(Value::String("nope".into()), &b).unwrap_err();
        assert_eq!(err.message, "embeddings check input must be an object");
        assert!(b.calls().is_empty());
    }

    #[test]
    fn oversized_model_or_key_is_rejected() {
        let b = FakeBackends::new(true, &[]);
        let long_key = "k".repeat(MAX_KEY_CHARS + 1);
        let err = check(
            serde_json::json!({ "provider": "gemini", "apiKey": long_key }),
            &b,
        )
        .unwrap_err();
        assert_eq!(err.message, "apiKey must be a string");
        let long_model = "m".repeat(MAX_MODEL_CHARS + 1);
        let err = check(
            serde_json::json!({
                "provider": "openai-compatible",
                "baseUrl": "http://x/v1",
                "model": long_model,
            }),
            &b,
        )
        .unwrap_err();
        assert_eq!(err.message, "model must be a string");
    }

    #[test]
    fn providers_list_gemini_presets_then_bring_your_own() {
        let list = embeddings_providers();
        assert_eq!(
            list.iter().map(|p| p.id).collect::<Vec<_>>(),
            vec![
                "gemini",
                "openai",
                "openrouter",
                "mistral",
                "together",
                "fireworks",
                "openai-compatible",
            ]
        );
        assert_eq!(list[0].label, "Google Gemini");
        assert!(!list[0].needs_base_url && !list[0].key_optional);
        assert_eq!(list[0].transport, None);
        assert_eq!(
            list[1].transport,
            Some(EmbeddingsTransport {
                provider: "openai-compatible",
                base_url: "https://api.openai.com/v1".into(),
            })
        );
        assert!(!list[1].needs_base_url && !list[1].key_optional);
        let own = list.last().unwrap();
        assert_eq!(own.label, "OpenAI Compatible");
        assert!(own.needs_base_url && own.key_optional);
        assert_eq!(own.transport, None);
        let json = list[0].to_value();
        assert_eq!(
            json,
            serde_json::json!({
                "id": "gemini",
                "label": "Google Gemini",
                "needsBaseUrl": false,
                "keyOptional": false,
            })
        );
        assert_eq!(
            list[2].to_value()["transport"],
            serde_json::json!({
                "provider": "openai-compatible",
                "baseUrl": "https://openrouter.ai/api/v1",
            })
        );
    }

    #[test]
    fn resolve_rewrites_a_preset_to_its_transport_and_keeps_the_key() {
        let em = serde_json::json!({
            "provider": "mistral",
            "apiKey": "k",
            "model": "mistral-embed",
            "dims": 1024,
        });
        let out = resolve_embeddings_provider(Some(&em)).unwrap().unwrap();
        assert_eq!(out["provider"], "openai-compatible");
        assert_eq!(out["baseUrl"], "https://api.mistral.ai/v1");
        assert_eq!(out["apiKey"], "k");
        assert_eq!(out["model"], "mistral-embed");
        assert_eq!(out["dims"], 1024);
    }

    #[test]
    fn resolve_requires_a_key_for_a_preset() {
        for em in [
            serde_json::json!({ "provider": "openai" }),
            serde_json::json!({ "provider": "openai", "apiKey": "  " }),
            serde_json::json!({ "provider": "openai", "apiKey": 7 }),
        ] {
            let err = resolve_embeddings_provider(Some(&em)).unwrap_err();
            assert_eq!(err.code, EngineErrorCode::InvalidArgument);
            assert_eq!(err.message, "embeddings.apiKey is required for OpenAI");
        }
    }

    #[test]
    fn resolve_passes_other_values_through_unchanged() {
        assert_eq!(resolve_embeddings_provider(None).unwrap(), None);
        assert_eq!(
            resolve_embeddings_provider(Some(&Value::Null)).unwrap(),
            Some(Value::Null)
        );
        let gemini = serde_json::json!({ "provider": "gemini", "apiKey": "k" });
        assert_eq!(
            resolve_embeddings_provider(Some(&gemini)).unwrap(),
            Some(gemini.clone())
        );
        let own = serde_json::json!({ "provider": "openai-compatible", "baseUrl": "http://x/v1" });
        assert_eq!(
            resolve_embeddings_provider(Some(&own)).unwrap(),
            Some(own.clone())
        );
    }
}
