//! PhantomOps platform models (`src/engine/phantomops.ts`, R8).
//!
//! A persona whose native brain is the PhantomOps gateway (`pok_` token)
//! inherits the embeddings, decision, text-to-speech and speech-to-text models
//! the PhantomOps admin configured centrally. The gateway picks the model; the
//! persona only names the slot.
//!
//! This module is the read side: `phantomopsBaseUrl`, `sameEndpoint`, the
//! placeholder model ids, `probePlatformEmbeddingDims` and
//! `fetchPlatformModels`. It never stores anything and the token never leaves
//! the engine (it only ever rides in the request's Authorization header, and
//! the probe error text masks it out).
//!
//! Parity notes:
//! - The four `/models` probes run sequentially against ONE 20 s deadline
//!   (TypeScript starts them with `Promise.all` under one shared signal); the
//!   first failing probe in `embeddings, decisions, speech, transcription`
//!   order decides the unavailable `detail`.
//! - The live fetcher's network-error text is reqwest's, not Bun fetch's, so
//!   `PhantomOps unavailable: <network error>` differs in wording only.
//!   HTTP-status and server-message details match.
//! - A 2xx `/models` body whose `data` is not an array yields "no rows" here;
//!   TypeScript's `(body?.data ?? []).find` would throw a TypeError. No valid
//!   gateway sends that shape.
//! - Masking replaces every occurrence of a non-empty key with `[key]`; an
//!   empty key leaves the error unchanged (JS `split("")` would mangle it).

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::pi_custom_provider::{PHANTOOPS_DEFAULT_BASE_URL, PHANTOOPS_PROVIDER};
use crate::js;

/// The slot provider id that means "inherit from the PhantomOps server".
pub const PHANTOMOPS_PLATFORM: &str = PHANTOOPS_PROVIDER;

/// `PHANTOMOPS_PLATFORM_MODELS`: placeholder model ids written into config.
/// The gateway ignores the model a caller names and uses the platform's, so
/// these only satisfy the transports' "model is required" rule and say where
/// the model comes from.
pub struct PhantomOpsPlatformModels {
    pub embeddings: &'static str,
    pub decision: &'static str,
    pub tts: &'static str,
    pub stt: &'static str,
}

pub const PHANTOMOPS_PLATFORM_MODELS: PhantomOpsPlatformModels = PhantomOpsPlatformModels {
    embeddings: "phantomops/embeddings",
    decision: "phantomops/decision",
    tts: "phantomops/tts",
    stt: "phantomops/stt",
};

/// One gateway's budget for the whole `/models` fan-out and for the
/// embeddings width probe (`timeoutSignal(20_000)`).
const PLATFORM_TIMEOUT_MS: u64 = 20_000;

/// The input the embeddings width probe sends.
const PROBE_INPUT: &str = "phantombot embedding validation test";

/// Longest voice id kept from `supported_voices` (UTF-16 units, as JS).
const MAX_VOICE_CHARS: usize = 512;

/// The persona's PhantomOps endpoint: its stored base URL, else the default.
pub fn phantomops_base_url(routing_base_url: Option<&str>) -> String {
    let stated = routing_base_url
        .map(|s| js::trim(s).trim_end_matches('/').to_string())
        .unwrap_or_default();
    if stated.is_empty() {
        PHANTOOPS_DEFAULT_BASE_URL.to_string()
    } else {
        stated
    }
}

/// Same endpoint, ignoring a trailing slash.
pub fn same_endpoint(a: Option<&Value>, b: &str) -> bool {
    matches!(a, Some(Value::String(s)) if js::trim(s).trim_end_matches('/') == b.trim_end_matches('/'))
}

/// One model row picked out of a `/models` answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformModel {
    pub id: String,
    pub voices: Vec<String>,
}

/// The platform text-to-speech model and the Voice IDs it offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformTts {
    pub model: String,
    pub voices: Vec<String>,
}

/// `PlatformModels["status"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformStatus {
    Available,
    Unavailable,
}

impl PlatformStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            PlatformStatus::Available => "available",
            PlatformStatus::Unavailable => "unavailable",
        }
    }
}

/// `PlatformModels`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformModels {
    pub status: PlatformStatus,
    pub detail: String,
    pub embeddings: Option<String>,
    pub embeddings_dims: Option<usize>,
    pub decision: Option<String>,
    pub tts: Option<PlatformTts>,
    pub stt: Option<String>,
}

impl PlatformModels {
    /// The JSON object an app receives: only the fields the server has are
    /// present (undefined members are dropped by `JSON.stringify`).
    pub fn to_json(&self) -> Value {
        let mut o = serde_json::Map::new();
        o.insert("status".into(), json!(self.status.as_str()));
        o.insert("detail".into(), json!(self.detail));
        if let Some(embeddings) = &self.embeddings {
            o.insert("embeddings".into(), json!(embeddings));
        }
        if let Some(dims) = self.embeddings_dims {
            o.insert("embeddingsDims".into(), json!(dims));
        }
        if let Some(decision) = &self.decision {
            o.insert("decision".into(), json!(decision));
        }
        if let Some(tts) = &self.tts {
            o.insert(
                "tts".into(),
                json!({"model": &tts.model, "voices": &tts.voices}),
            );
        }
        if let Some(stt) = &self.stt {
            o.insert("stt".into(), json!(stt));
        }
        Value::Object(o)
    }
}

/// One fetch the module needs: the `GET /models` probes and the
/// `POST /embeddings` width probe. Tests stub this; `LivePlatformFetch` hits
/// the real network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformFetchRequest {
    /// `"GET"` or `"POST"`.
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    /// The time left from the shared deadline.
    pub timeout_ms: u64,
}

/// What one fetch produced: HTTP status and the body text. A transport error
/// (DNS, TLS, timeout) is the `Err` string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformFetchResponse {
    pub status: u16,
    pub text: String,
}

/// The fetch seam: tests drive every branch without a network.
pub trait PlatformFetch {
    fn fetch(&mut self, req: &PlatformFetchRequest) -> Result<PlatformFetchResponse, String>;
}

/// The real fetch: rustls via ring, one request on a current-thread runtime.
#[derive(Debug, Default, Clone, Copy)]
pub struct LivePlatformFetch;

impl PlatformFetch for LivePlatformFetch {
    fn fetch(&mut self, req: &PlatformFetchRequest) -> Result<PlatformFetchResponse, String> {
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
                .timeout(Duration::from_millis(req.timeout_ms.max(1)))
                .build()
                .map_err(|e| e.to_string())?;
            let mut rb = if req.method == "POST" {
                client.post(&req.url)
            } else {
                client.get(&req.url)
            };
            if let Some(body) = &req.body {
                rb = rb.body(body.clone());
            }
            for (k, v) in &req.headers {
                rb = rb.header(k.as_str(), v.as_str());
            }
            let res = rb.send().await.map_err(|e| e.to_string())?;
            let status = res.status().as_u16();
            let text = res.text().await.map_err(|e| e.to_string())?;
            Ok(PlatformFetchResponse { status, text })
        })
    }
}

/// Why `fetchPlatformModels` gave up.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PlatformError {
    /// A 401/403 — the gateway rejected the token.
    Auth(u16),
    /// Any other non-2xx.
    Http(u16),
    /// The fetch itself threw (or the body could not be read).
    Fetch(String),
}

impl PlatformError {
    fn detail(&self) -> String {
        match self {
            PlatformError::Auth(status) => {
                format!("PhantomOps rejected the token (HTTP {status})")
            }
            PlatformError::Http(status) => format!("PhantomOps unavailable: HTTP {status}"),
            PlatformError::Fetch(message) => format!("PhantomOps unavailable: {message}"),
        }
    }
}

/// The `/models` row a modality asks for: its id and voices, or `None` when
/// the gateway has no model for that modality.
fn platform_model(
    fetch: &mut dyn PlatformFetch,
    base_url: &str,
    key: &str,
    modality: &str,
    timeout_ms: u64,
) -> Result<Option<PlatformModel>, PlatformError> {
    let req = PlatformFetchRequest {
        method: "GET",
        url: format!("{base_url}/models?output_modalities={modality}"),
        headers: vec![("authorization".to_string(), format!("Bearer {key}"))],
        body: None,
        timeout_ms,
    };
    let res = fetch.fetch(&req).map_err(PlatformError::Fetch)?;
    if res.status == 401 || res.status == 403 {
        return Err(PlatformError::Auth(res.status));
    }
    if !(200..300).contains(&res.status) {
        return Err(PlatformError::Http(res.status));
    }
    // `res.json().catch(() => null)`.
    let body: Option<Value> = serde_json::from_str(&res.text).ok();
    let rows: &[Value] = match body.as_ref().and_then(|b| b.get("data")) {
        Some(Value::Array(rows)) => rows,
        _ => &[],
    };
    let wanted = Value::String(modality.to_string());
    let row = rows.iter().find(|r| {
        let id_ok = r
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let modality_ok = r
            .get("architecture")
            .and_then(|a| a.get("output_modalities"))
            .and_then(Value::as_array)
            .is_some_and(|m| m.iter().any(|x| x == &wanted));
        id_ok && modality_ok
    });
    let Some(row) = row else {
        return Ok(None);
    };
    let id = row
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    // Only rows annotated with the asked modality count, so a server that
    // ignores the filter (an older gateway returning its whole chat list)
    // offers nothing rather than a bogus model.
    let mut voices: Vec<String> = Vec::new();
    if let Some(Value::Array(values)) = row.get("supported_voices") {
        for v in values {
            let Some(s) = v.as_str() else { continue };
            if s.is_empty() || s.encode_utf16().count() > MAX_VOICE_CHARS {
                continue;
            }
            if !voices.iter().any(|x| x == s) {
                voices.push(s.to_string());
            }
        }
    }
    Ok(Some(PlatformModel { id, voices }))
}

/// The embeddings width probe outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeDims {
    Ok { dims: usize },
    Error(String),
}

/// Mask the token out of a probe error (`error.split(key).join("[key]")`).
fn mask_key(error: String, key: &str) -> String {
    if key.is_empty() {
        return error;
    }
    error.replace(key, "[key]")
}

/// A flat JSON object with members in the given key order: `JSON.stringify`
/// keeps insertion order while `serde_json`'s map sorts.
fn flat_json(pairs: &[(&str, Value)]) -> String {
    let parts: Vec<String> = pairs
        .iter()
        .map(|(k, v)| format!("{}:{}", serde_json::to_string(k).expect("key"), v))
        .collect();
    format!("{{{}}}", parts.join(","))
}

/// `openaiCompatibleEmbed`'s POST and answer reading for the width probe: the
/// same body, headers and error texts (`src/lib/openaiCompatibleEmbed.ts`).
fn embed_probe(
    fetch: &mut dyn PlatformFetch,
    base_url: &str,
    key: &str,
) -> Result<Vec<f32>, String> {
    let base = js::trim(base_url).trim_end_matches('/');
    if base.is_empty() {
        return Err("base URL is empty".into());
    }
    let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
    let api_key = js::trim(key);
    if !api_key.is_empty() {
        headers.push(("authorization".to_string(), format!("Bearer {api_key}")));
    }
    let body = flat_json(&[
        ("model", json!(PHANTOMOPS_PLATFORM_MODELS.embeddings)),
        ("input", json!(PROBE_INPUT)),
        ("encoding_format", json!("float")),
    ]);
    let req = PlatformFetchRequest {
        method: "POST",
        url: format!("{base}/embeddings"),
        headers,
        body: Some(body),
        timeout_ms: PLATFORM_TIMEOUT_MS,
    };
    let res = fetch.fetch(&req).map_err(|e| format!("network: {e}"))?;
    let parsed: Result<Value, _> = serde_json::from_str(&res.text);
    let body = match parsed {
        Ok(v) => v,
        Err(_) => return Err(format!("non-JSON response (HTTP {})", res.status)),
    };
    if !(200..300).contains(&res.status) {
        let message = body
            .get("error")
            .filter(|e| e.is_object())
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty());
        return Err(message
            .map(|m| m.to_string())
            .unwrap_or_else(|| format!("HTTP {}", res.status)));
    }
    let embedding = body
        .get("data")
        .and_then(Value::as_array)
        .and_then(|d| d.first())
        .and_then(|d| d.get("embedding"))
        .and_then(Value::as_array);
    let values = match embedding {
        Some(values) if !values.is_empty() => values,
        _ => return Err("no embedding in response data[0]".into()),
    };
    let mut out = Vec::with_capacity(values.len());
    for x in values {
        let f = match x.as_f64() {
            Some(f) if f.is_finite() => f,
            _ => return Err("non-numeric value in embedding".into()),
        };
        let g = f as f32;
        if !g.is_finite() {
            return Err("embedding value overflows Float32".into());
        }
        out.push(g);
    }
    Ok(out)
}

/// The platform embeddings width, from one live embed (`/models` rows carry no
/// dimension). Without it the persona resolves no embedder at all.
///
/// Never throws: every failure is `ProbeDims::Error`, with the token masked.
pub fn probe_platform_embedding_dims(
    base_url: &str,
    key: &str,
    fetch: &mut dyn PlatformFetch,
) -> ProbeDims {
    match embed_probe(fetch, base_url, key) {
        Ok(values) => {
            if values.is_empty() {
                ProbeDims::Error("no embedding returned".into())
            } else {
                ProbeDims::Ok { dims: values.len() }
            }
        }
        Err(error) => ProbeDims::Error(mask_key(error, key)),
    }
}

/// Ask the gateway for every platform model. Never throws: a server that
/// cannot be reached, or rejects the token, is `status: "unavailable"` with
/// the reason, and the caller configures nothing from it.
pub fn fetch_platform_models(
    base_url: &str,
    key: &str,
    fetch: &mut dyn PlatformFetch,
) -> PlatformModels {
    let deadline = Instant::now() + Duration::from_millis(PLATFORM_TIMEOUT_MS);
    let remaining = || -> u64 {
        deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64
    };

    let modalities = ["embeddings", "decisions", "speech", "transcription"];
    let mut rows: Vec<Option<PlatformModel>> = Vec::with_capacity(modalities.len());
    for modality in modalities {
        match platform_model(fetch, base_url, key, modality, remaining()) {
            Ok(row) => rows.push(row),
            Err(e) => {
                return PlatformModels {
                    status: PlatformStatus::Unavailable,
                    detail: e.detail(),
                    embeddings: None,
                    embeddings_dims: None,
                    decision: None,
                    tts: None,
                    stt: None,
                };
            }
        }
    }
    let [embeddings, decision, tts, stt] =
        <[Option<PlatformModel>; 4]>::try_from(rows).expect("four modalities");
    let embeddings_dims = match &embeddings {
        Some(_) => match probe_platform_embedding_dims(base_url, key, fetch) {
            ProbeDims::Ok { dims } => Some(dims),
            ProbeDims::Error(_) => None,
        },
        None => None,
    };
    PlatformModels {
        status: PlatformStatus::Available,
        detail: String::new(),
        embeddings: embeddings.map(|m| m.id),
        embeddings_dims,
        decision: decision.map(|m| m.id),
        tts: tts.map(|m| PlatformTts {
            model: m.id,
            voices: m.voices,
        }),
        stt: stt.map(|m| m.id),
    }
}

/// [`fetch_platform_models`] against the live network.
pub fn fetch_platform_models_live(base_url: &str, key: &str) -> PlatformModels {
    let mut fetch = LivePlatformFetch;
    fetch_platform_models(base_url, key, &mut fetch)
}

#[cfg(test)]
mod tests {
    use super::*;

    type StubHandler =
        Box<dyn FnMut(&PlatformFetchRequest) -> Result<PlatformFetchResponse, String>>;

    /// Replays canned answers by method+url; records every request.
    struct StubFetch {
        requests: Vec<PlatformFetchRequest>,
        handler: StubHandler,
    }

    impl StubFetch {
        fn new(
            handler: impl FnMut(&PlatformFetchRequest) -> Result<PlatformFetchResponse, String>
                + 'static,
        ) -> Self {
            StubFetch {
                requests: Vec::new(),
                handler: Box::new(handler),
            }
        }
    }

    impl PlatformFetch for StubFetch {
        fn fetch(&mut self, req: &PlatformFetchRequest) -> Result<PlatformFetchResponse, String> {
            self.requests.push(req.clone());
            (self.handler)(req)
        }
    }

    fn json_response(status: u16, body: Value) -> Result<PlatformFetchResponse, String> {
        Ok(PlatformFetchResponse {
            status,
            text: body.to_string(),
        })
    }

    /// The stand-in gateway from tests/engine-phantomops.test.ts.
    fn gateway(
        platform: Value,
        embeddings: Value,
    ) -> impl FnMut(&PlatformFetchRequest) -> Result<PlatformFetchResponse, String> {
        move |req| {
            assert_eq!(
                req.headers
                    .iter()
                    .find(|(k, _)| k == "authorization")
                    .map(|(_, v)| v.as_str()),
                Some("Bearer pok_first")
            );
            if req.method == "POST" {
                return json_response(
                    200,
                    json!({"object": "list", "data": [{"object": "embedding", "index": 0, "embedding": embeddings}]}),
                );
            }
            let modality = req
                .url
                .split("output_modalities=")
                .nth(1)
                .expect("modality query");
            let row = platform.get(modality).cloned().unwrap_or(Value::Null);
            if row.is_null() {
                return json_response(200, json!({"object": "list", "data": []}));
            }
            let mut row = row;
            row.as_object_mut().unwrap().insert(
                "architecture".into(),
                json!({"output_modalities": [modality]}),
            );
            json_response(200, json!({"object": "list", "data": [row]}))
        }
    }

    fn platform() -> Value {
        json!({
            "embeddings": {"id": "openai/text-embedding-3-small"},
            "decisions": {"id": "typesafe/jev-1.13"},
            "speech": {"id": "openai/gpt-4o-mini-tts", "supported_voices": ["alloy", "nova", "alloy"]},
            "transcription": {"id": "openai/whisper-1"},
        })
    }

    #[test]
    fn lists_the_servers_models_and_voices() {
        let mut fetch = StubFetch::new(gateway(platform(), json!([0.1, 0.2, 0.3, 0.4, 0.5, 0.6])));
        let models = fetch_platform_models("http://127.0.0.1:9/api/v1", "pok_first", &mut fetch);
        assert_eq!(models.status, PlatformStatus::Available);
        assert_eq!(models.detail, "");
        assert_eq!(
            models.embeddings.as_deref(),
            Some("openai/text-embedding-3-small")
        );
        assert_eq!(models.embeddings_dims, Some(6));
        assert_eq!(models.decision.as_deref(), Some("typesafe/jev-1.13"));
        assert_eq!(
            models.tts,
            Some(PlatformTts {
                model: "openai/gpt-4o-mini-tts".into(),
                voices: vec!["alloy".into(), "nova".into()],
            })
        );
        assert_eq!(models.stt.as_deref(), Some("openai/whisper-1"));
        // 4 catalogue GETs + 1 POST /embeddings, in order.
        assert_eq!(fetch.requests.len(), 5);
        let urls: Vec<&str> = fetch.requests.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "http://127.0.0.1:9/api/v1/models?output_modalities=embeddings",
                "http://127.0.0.1:9/api/v1/models?output_modalities=decisions",
                "http://127.0.0.1:9/api/v1/models?output_modalities=speech",
                "http://127.0.0.1:9/api/v1/models?output_modalities=transcription",
                "http://127.0.0.1:9/api/v1/embeddings",
            ]
        );
        assert!(fetch.requests[..4]
            .iter()
            .all(|r| r.method == "GET" && r.body.is_none()));
        let probe = &fetch.requests[4];
        assert_eq!(probe.method, "POST");
        assert_eq!(
            probe.body.as_deref(),
            Some(
                r#"{"model":"phantomops/embeddings","input":"phantombot embedding validation test","encoding_format":"float"}"#
            )
        );
        assert_eq!(
            probe.headers,
            vec![
                ("content-type".to_string(), "application/json".to_string()),
                ("authorization".to_string(), "Bearer pok_first".to_string()),
            ]
        );
        let out = models.to_json();
        assert_eq!(out["embeddingsDims"], json!(6));
        assert_eq!(
            out["tts"],
            json!({"model": "openai/gpt-4o-mini-tts", "voices": ["alloy", "nova"]})
        );
        assert!(!out.to_string().contains("pok_"));
    }

    #[test]
    fn omits_what_the_server_has_not_configured() {
        let platform = json!({
            "embeddings": {"id": "openai/text-embedding-3-small"},
            "transcription": {"id": "openai/whisper-1"},
        });
        let mut fetch = StubFetch::new(gateway(platform, json!([0.1, 0.2])));
        let models = fetch_platform_models("http://h/api/v1", "pok_first", &mut fetch);
        assert_eq!(models.status, PlatformStatus::Available);
        assert_eq!(models.decision, None);
        assert_eq!(models.tts, None);
        assert_eq!(
            models.embeddings.as_deref(),
            Some("openai/text-embedding-3-small")
        );
        let out = models.to_json();
        assert!(out.get("decision").is_none());
        assert!(out.get("tts").is_none());
        assert!(out.get("stt").is_some());
    }

    #[test]
    fn rejected_token_is_unavailable_with_the_reason() {
        let mut fetch =
            StubFetch::new(|_| json_response(401, json!({"error": {"message": "invalid key"}})));
        let models = fetch_platform_models("http://h/api/v1", "pok_revoked", &mut fetch);
        assert_eq!(models.status, PlatformStatus::Unavailable);
        assert_eq!(models.detail, "PhantomOps rejected the token (HTTP 401)");
        assert_eq!(models.embeddings, None);
        assert_eq!(fetch.requests.len(), 1);
    }

    #[test]
    fn forbidden_is_a_rejected_token_and_other_statuses_are_unavailable() {
        let mut fetch = StubFetch::new(|_| {
            Ok(PlatformFetchResponse {
                status: 403,
                text: String::new(),
            })
        });
        let models = fetch_platform_models("http://h/api/v1", "pok_first", &mut fetch);
        assert_eq!(models.detail, "PhantomOps rejected the token (HTTP 403)");

        let mut fetch = StubFetch::new(|_| {
            Ok(PlatformFetchResponse {
                status: 500,
                text: String::new(),
            })
        });
        let models = fetch_platform_models("http://h/api/v1", "pok_first", &mut fetch);
        assert_eq!(models.status, PlatformStatus::Unavailable);
        assert_eq!(models.detail, "PhantomOps unavailable: HTTP 500");
    }

    #[test]
    fn a_failed_fetch_is_unavailable_with_its_message() {
        let mut fetch = StubFetch::new(|_| Err("boom".into()));
        let models = fetch_platform_models("http://h/api/v1", "pok_first", &mut fetch);
        assert_eq!(models.status, PlatformStatus::Unavailable);
        assert_eq!(models.detail, "PhantomOps unavailable: boom");
    }

    #[test]
    fn non_json_and_unfiltered_rows_offer_nothing() {
        let mut fetch = StubFetch::new(|_| {
            Ok(PlatformFetchResponse {
                status: 200,
                text: "not json".into(),
            })
        });
        let models = fetch_platform_models("http://h/api/v1", "pok_first", &mut fetch);
        assert_eq!(models.status, PlatformStatus::Available);
        assert_eq!(models.embeddings, None);
        assert_eq!(models.decision, None);

        // A row only counts when its architecture carries the asked modality
        // and its id is a non-empty string.
        let mut fetch = StubFetch::new(|req| {
            if req.method == "POST" {
                return json_response(200, json!({"data": [{"embedding": [1.0]}]}));
            }
            json_response(
                200,
                json!({"data": [
                    {"id": "", "architecture": {"output_modalities": ["embeddings"]}},
                    {"id": "wrong-modality", "architecture": {"output_modalities": ["speech"]}},
                    {"id": "untagged"},
                    {"id": 7, "architecture": {"output_modalities": ["embeddings"]}},
                ]}),
            )
        });
        let models = fetch_platform_models("http://h/api/v1", "pok_first", &mut fetch);
        assert_eq!(models.status, PlatformStatus::Available);
        assert_eq!(models.embeddings, None);
    }

    #[test]
    fn voices_are_filtered_and_deduped_in_order() {
        let longest = "v".repeat(MAX_VOICE_CHARS);
        let too_long = "w".repeat(MAX_VOICE_CHARS + 1);
        let longest_in = longest.clone();
        let mut fetch = StubFetch::new(move |req| {
            if req.method == "POST" {
                return json_response(200, json!({"data": [{"embedding": [1.0]}]}));
            }
            json_response(
                200,
                json!({"data": [{
                    "id": "tts-1",
                    "architecture": {"output_modalities": ["speech"]},
                    "supported_voices": ["nova", "", 3, null, longest_in, too_long, "nova", "alloy"],
                }]}),
            )
        });
        let models = fetch_platform_models("http://h/api/v1", "pok_first", &mut fetch);
        let tts = models.tts.expect("tts");
        assert_eq!(
            tts.voices,
            vec!["nova".to_string(), longest, "alloy".to_string()]
        );
    }

    #[test]
    fn embeddings_dims_misses_when_the_probe_fails() {
        let mut fetch = StubFetch::new(|req| {
            if req.method == "POST" {
                return json_response(500, json!({"error": {"message": "no embeddings model"}}));
            }
            json_response(
                200,
                json!({"data": [{"id": "openai/text-embedding-3-small", "architecture": {"output_modalities": ["embeddings"]}}]}),
            )
        });
        let models = fetch_platform_models("http://h/api/v1", "pok_first", &mut fetch);
        assert_eq!(models.status, PlatformStatus::Available);
        assert_eq!(
            models.embeddings.as_deref(),
            Some("openai/text-embedding-3-small")
        );
        assert_eq!(models.embeddings_dims, None);
    }

    #[test]
    fn base_url_and_endpoint_comparison_follow_the_ts() {
        assert_eq!(phantomops_base_url(None), PHANTOOPS_DEFAULT_BASE_URL);
        assert_eq!(phantomops_base_url(Some("")), PHANTOOPS_DEFAULT_BASE_URL);
        assert_eq!(
            phantomops_base_url(Some("  ///  ")),
            PHANTOOPS_DEFAULT_BASE_URL
        );
        assert_eq!(
            phantomops_base_url(Some("  http://h/api/v1//  ")),
            "http://h/api/v1"
        );
        assert_eq!(PHANTOMOPS_PLATFORM, "phantomops");
        assert_eq!(
            PHANTOMOPS_PLATFORM_MODELS.embeddings,
            "phantomops/embeddings"
        );
        assert!(same_endpoint(
            Some(&json!("http://h/api/v1/")),
            "http://h/api/v1"
        ));
        // `a` is trimmed; `b` is not (`a.trim()... === b.replace(...)`).
        assert!(same_endpoint(
            Some(&json!(" http://h/api/v1")),
            "http://h/api/v1"
        ));
        assert!(!same_endpoint(
            Some(&json!("http://h/api/v1/extra")),
            "http://h/api/v1"
        ));
        assert!(!same_endpoint(
            Some(&json!(" http://h/api/v1")),
            " http://h/api/v1"
        ));
        assert!(!same_endpoint(Some(&json!(42)), "http://h/api/v1"));
        assert!(!same_endpoint(None, "http://h/api/v1"));
        assert!(same_endpoint(
            Some(&json!(" http://h/api/v1/// ")),
            "http://h/api/v1//"
        ));
    }

    #[test]
    fn probe_reports_the_width_and_masks_the_key() {
        let mut fetch = StubFetch::new(|_| {
            json_response(200, json!({"data": [{"embedding": [0.1, 0.2, 0.3]}]}))
        });
        assert_eq!(
            probe_platform_embedding_dims("http://h/api/v1", "pok_secret", &mut fetch),
            ProbeDims::Ok { dims: 3 }
        );

        let mut fetch = StubFetch::new(|_| {
            json_response(
                401,
                json!({"error": {"message": "key pok_secret was rejected"}}),
            )
        });
        assert_eq!(
            probe_platform_embedding_dims("http://h/api/v1", "pok_secret", &mut fetch),
            ProbeDims::Error("key [key] was rejected".into())
        );
    }

    #[test]
    fn probe_error_texts_match_openai_compatible_embed() {
        let cases: Vec<(StubHandler, &str)> = vec![
            (Box::new(|_| Err("boom".into())), "network: boom"),
            (
                Box::new(|_| {
                    Ok(PlatformFetchResponse {
                        status: 200,
                        text: "nope".into(),
                    })
                }),
                "non-JSON response (HTTP 200)",
            ),
            (
                Box::new(|_| json_response(500, json!({"error": {"message": ""}}))),
                "HTTP 500",
            ),
            (
                Box::new(|_| json_response(400, json!({"error": "not an object"}))),
                "HTTP 400",
            ),
            (
                Box::new(|_| json_response(200, json!({"data": []}))),
                "no embedding in response data[0]",
            ),
            (
                Box::new(|_| json_response(200, json!({"data": [{"embedding": ["x"]}]}))),
                "non-numeric value in embedding",
            ),
            (
                Box::new(|_| json_response(200, json!({"data": [{"embedding": [1e300]}]}))),
                "embedding value overflows Float32",
            ),
        ];
        for (handler, want) in cases {
            let mut fetch = StubFetch::new(handler);
            assert_eq!(
                probe_platform_embedding_dims("http://h/api/v1", "pok_secret", &mut fetch),
                ProbeDims::Error(want.into()),
                "want {want}"
            );
        }

        let mut fetch =
            StubFetch::new(|_| json_response(200, json!({"data": [{"embedding": [1.0]}]})));
        assert_eq!(
            probe_platform_embedding_dims("   ", "pok_secret", &mut fetch),
            ProbeDims::Error("base URL is empty".into())
        );
        assert!(fetch.requests.is_empty());
    }
}
