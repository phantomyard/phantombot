//! Embedding-model discovery for the memory wizard's picker
//! (`src/lib/embeddingModels.ts`).
//!
//! The wizard used to ask for the embedding model as free text, which is the
//! one field a user cannot guess: the id must match the endpoint's catalogue
//! exactly, and a typo only surfaces as a rejected validation embed. This asks
//! the endpoint's Models API instead, so the wizard can offer a list the same
//! way the voice and decision-model pickers do.
//!
//! Two discovery paths, tried in this order:
//!
//!   1. MODALITY TAG. OpenRouter splits its catalogue by output modality:
//!      `/models?output_modalities=embeddings` returns the embedding models and
//!      annotates every row with that modality (the unfiltered `/models` carries
//!      none of them). The annotation is REQUIRED: an endpoint that ignores the
//!      unknown query parameter must not turn its whole chat catalogue into a
//!      bogus embedding menu.
//!   2. NAME FILTER. OpenAI and Ollama tag nothing, so when no row carries the
//!      annotation the ids are filtered by name. This is a heuristic and can
//!      miss an oddly named model — which is why the picker always keeps an
//!      "Other — type a model ID" entry, and why an empty result is non-fatal.
//!
//! Never throws: a network error, a timeout, a non-JSON body or an endpoint
//! with no Models API all degrade to `[]`, and the caller falls back to the
//! typed prompt.

use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

use crate::config::provider_key_probe::BROWSER_UA;

/// Picker sentinel for "Other — type a model ID". Never a real model id.
pub const OTHER_EMBEDDING_MODEL: &str = "__other_embedding_model__";

/// The output modality OpenRouter tags embedding models with.
pub const EMBEDDING_MODALITY: &str = "embeddings";

/// Discovery must never stall the wizard on a dead endpoint. This bounds the
/// WHOLE discovery — the tagged request and the plain-catalogue retry share
/// one deadline, so a stalled endpoint costs 5 seconds, not 5 per request.
pub const EMBEDDING_MODELS_TIMEOUT_MS: u64 = 5000;

/// Name heuristic for endpoints that do not tag models by modality.
///
/// `embed` covers the common case (`text-embedding-3-small`, `nomic-embed-text`,
/// `mxbai-embed-large`, `embeddinggemma`). The second alternative covers the
/// well-known embedding families whose ids do not say so (`bge-m3`,
/// `all-minilm`, `multilingual-e5-large`, `gte-large`); each must stand as its
/// own token so that an unrelated id merely containing the letters does not
/// match.
pub fn looks_like_embedding_model(id: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    // JS: /embed|(?:^|[^a-z0-9])(?:bge|gte|e5|minilm)(?:[^a-z0-9]|$)/i
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)embed|(?:^|[^a-z0-9])(?:bge|gte|e5|minilm)(?:[^a-z0-9]|$)")
            .expect("embedding model name pattern")
    });
    re.is_match(id)
}

/// One `{ data: [row...] }` entry: `id` when it is a string, and the
/// `architecture.output_modalities` strings (empty when absent).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelRow {
    pub id: Option<String>,
    pub output_modalities: Vec<String>,
}

fn parse_row(v: &Value) -> ModelRow {
    let id = v.get("id").and_then(Value::as_str).map(str::to_string);
    let output_modalities = v
        .get("architecture")
        .and_then(|a| a.get("output_modalities"))
        .and_then(Value::as_array)
        .map(|mods| {
            mods.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    ModelRow {
        id,
        output_modalities,
    }
}

/// Parse a response body into rows, or `None` when `data` is not an array
/// (`fetchRows` → `undefined`).
fn parse_rows(body: &Value) -> Option<Vec<ModelRow>> {
    let data = body.get("data")?.as_array()?;
    Some(data.iter().map(parse_row).collect())
}

fn is_tagged(row: &ModelRow) -> bool {
    row.output_modalities
        .iter()
        .any(|m| m == EMBEDDING_MODALITY)
}

/// JS `localeCompare` primary weights (ICU root, probed against Node for the
/// punctuation a model id can carry). Lowercase sorts before its uppercase
/// twin when the primary comparison ties.
fn locale_primary(c: char) -> u32 {
    match c {
        '_' => 0,
        '-' => 1,
        ',' => 2,
        ';' => 3,
        ':' => 4,
        '!' => 5,
        '?' => 6,
        '.' => 7,
        '\'' => 8,
        '"' => 9,
        '(' => 10,
        ')' => 11,
        '[' => 12,
        ']' => 13,
        '{' => 14,
        '}' => 15,
        '@' => 16,
        '*' => 17,
        '/' => 18,
        '\\' => 19,
        '&' => 20,
        '#' => 21,
        '%' => 22,
        '+' => 23,
        '<' => 24,
        '=' => 25,
        '>' => 26,
        '|' => 27,
        '~' => 28,
        '$' => 29,
        '0'..='9' => 30 + (c as u32 - '0' as u32),
        'a'..='z' => 40 + (c as u32 - 'a' as u32),
        'A'..='Z' => 40 + (c as u32 - 'A' as u32),
        _ => 300 + c as u32,
    }
}

pub(crate) fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let left: Vec<char> = a.chars().collect();
    let right: Vec<char> = b.chars().collect();
    for (x, y) in left.iter().zip(right.iter()) {
        let order = locale_primary(*x).cmp(&locale_primary(*y));
        if order != std::cmp::Ordering::Equal {
            return order;
        }
    }
    if left.len() != right.len() {
        return left.len().cmp(&right.len());
    }
    for (x, y) in left.iter().zip(right.iter()) {
        let order = x.is_ascii_uppercase().cmp(&y.is_ascii_uppercase());
        if order != std::cmp::Ordering::Equal {
            return order;
        }
    }
    std::cmp::Ordering::Equal
}

/// The unique, trimmed ids of `rows`, sorted for determinism — the wire order
/// is not a contract.
fn ids(rows: &[ModelRow]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    for row in rows {
        if let Some(id) = &row.id {
            let id = id.trim();
            if !id.is_empty() && id != OTHER_EMBEDDING_MODEL {
                seen.insert(id.to_string());
            }
        }
    }
    let mut out: Vec<String> = seen.into_iter().collect();
    out.sort_by(|a, b| locale_cmp(a, b));
    out
}

/// `new URL(`${baseUrl.trim().replace(/\/+$/, "")}/models`)`, plus the
/// `output_modalities` query for the tagged request. `None` when the base URL
/// is malformed — callers never reach the network then.
pub fn models_url(base_url: &str, tagged: bool) -> Option<String> {
    let bare = base_url.trim().trim_end_matches('/');
    let mut url = reqwest::Url::parse(&format!("{bare}/models")).ok()?;
    if tagged {
        url.query_pairs_mut()
            .append_pair("output_modalities", EMBEDDING_MODALITY);
    }
    Some(url.into())
}

/// What one GET produced, mirroring `fetchRows`'s three outcomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchOutcome {
    /// 2xx JSON body whose `data` field is an array.
    Rows(Vec<ModelRow>),
    /// Non-2xx, a non-JSON body, or no `data` array (`fetchRows` → undefined).
    NoRows,
    /// The request itself threw (DNS, TLS, timeout, abort).
    Failed,
}

/// The GET seam: tests drive discovery without a network.
pub trait EmbeddingModelsFetcher {
    /// GET `url`, sending `Authorization: Bearer {api_key}` when the trimmed
    /// key is non-empty (no key is a real configuration for a local
    /// llama-server or Ollama). `timeout` is the time left from the single
    /// discovery deadline.
    fn fetch_rows(&mut self, url: &str, api_key: &str, timeout: Duration) -> FetchOutcome;
}

/// Fetch the embedding-capable model ids an OpenAI-compatible endpoint
/// offers, or `[]` when it offers none that can be recognised (or cannot be
/// asked).
///
/// One deadline covers both requests. A failed tagged request (thrown,
/// refused or non-JSON) is retried once against the plain catalogue unless
/// the deadline is what failed it; a successful tagged response with no
/// tagged rows is name-filtered in place, never retried.
pub fn fetch_embedding_models_with(
    fetcher: &mut dyn EmbeddingModelsFetcher,
    base_url: &str,
    api_key: &str,
    timeout_ms: u64,
) -> Vec<String> {
    if base_url.trim().is_empty() {
        return Vec::new();
    }
    let (Some(tagged_url), Some(plain_url)) =
        (models_url(base_url, true), models_url(base_url, false))
    else {
        return Vec::new();
    };
    let key = api_key.trim();
    let timeout = Duration::from_millis(timeout_ms);
    let deadline = Instant::now() + timeout;

    let first = fetcher.fetch_rows(&tagged_url, key, timeout);
    match first {
        FetchOutcome::Rows(rows) => {
            let tagged: Vec<ModelRow> = rows.iter().filter(|r| is_tagged(r)).cloned().collect();
            let tagged_ids = ids(&tagged);
            if !tagged_ids.is_empty() {
                return tagged_ids;
            }
            ids(&rows)
                .into_iter()
                .filter(|id| looks_like_embedding_model(id))
                .collect()
        }
        FetchOutcome::NoRows | FetchOutcome::Failed => {
            // `if (signal.aborted) return []` — no time left for the retry.
            let now = Instant::now();
            if now >= deadline {
                return Vec::new();
            }
            let remaining = deadline - now;
            match fetcher.fetch_rows(&plain_url, key, remaining) {
                FetchOutcome::Rows(rows) => ids(&rows)
                    .into_iter()
                    .filter(|id| looks_like_embedding_model(id))
                    .collect(),
                FetchOutcome::NoRows | FetchOutcome::Failed => Vec::new(),
            }
        }
    }
}

/// [`fetch_embedding_models_with`] against the live network.
pub fn fetch_embedding_models(base_url: &str, api_key: &str) -> Vec<String> {
    let mut fetcher = LiveEmbeddingModelsFetcher;
    fetch_embedding_models_with(&mut fetcher, base_url, api_key, EMBEDDING_MODELS_TIMEOUT_MS)
}

/// The Authorization header for a key: absent when empty (a local
/// llama-server or Ollama needs none), `Bearer` otherwise.
fn auth_header(api_key: &str) -> Option<String> {
    if api_key.is_empty() {
        None
    } else {
        Some(format!("Bearer {api_key}"))
    }
}

/// The real fetch: one HTTPS GET, bounded by the remaining deadline, rustls
/// via ring, browser UA on every public-internet call.
#[derive(Debug, Default, Clone, Copy)]
pub struct LiveEmbeddingModelsFetcher;

impl EmbeddingModelsFetcher for LiveEmbeddingModelsFetcher {
    fn fetch_rows(&mut self, url: &str, api_key: &str, timeout: Duration) -> FetchOutcome {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(_) => return FetchOutcome::Failed,
        };
        rt.block_on(async {
            let client = match reqwest::Client::builder().timeout(timeout).build() {
                Ok(c) => c,
                Err(_) => return FetchOutcome::Failed,
            };
            let mut rb = client.get(url).header("User-Agent", BROWSER_UA);
            if let Some(auth) = auth_header(api_key) {
                rb = rb.header("Authorization", auth);
            }
            let res = match rb.send().await {
                Ok(r) => r,
                Err(_) => return FetchOutcome::Failed,
            };
            if !res.status().is_success() {
                return FetchOutcome::NoRows;
            }
            let body = match res.bytes().await {
                Ok(b) => b,
                Err(_) => return FetchOutcome::NoRows,
            };
            let json: Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(_) => return FetchOutcome::NoRows,
            };
            match parse_rows(&json) {
                Some(rows) => FetchOutcome::Rows(rows),
                None => FetchOutcome::NoRows,
            }
        })
    }
}

/// The endpoint a wizard asks about, by FIELD NAME — the flow and its clack
/// twin each hold two bare strings, and a positional call lets them be swapped
/// without a type error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddingEndpoint<'a> {
    pub base_url: &'a str,
    pub api_key: &'a str,
}

/// The one place a wizard turns what the user typed into a discovery call:
/// both strings trimmed before they reach the fetcher.
pub fn discover_embedding_models_with(
    fetcher: &mut dyn EmbeddingModelsFetcher,
    endpoint: EmbeddingEndpoint<'_>,
    timeout_ms: u64,
) -> Vec<String> {
    fetch_embedding_models_with(
        fetcher,
        endpoint.base_url.trim(),
        endpoint.api_key.trim(),
        timeout_ms,
    )
}

/// [`discover_embedding_models_with`] against the live network.
pub fn discover_embedding_models(endpoint: EmbeddingEndpoint<'_>) -> Vec<String> {
    let mut fetcher = LiveEmbeddingModelsFetcher;
    discover_embedding_models_with(&mut fetcher, endpoint, EMBEDDING_MODELS_TIMEOUT_MS)
}

/// One picker row (`EmbeddingModelOption`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingModelOption {
    pub value: String,
    pub label: String,
    pub hint: Option<String>,
}

/// `embeddingModelPickerOptions`'s return: the rows and the preselected value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingModelPicker {
    pub options: Vec<EmbeddingModelOption>,
    pub initial: String,
}

/// Trailing slashes and case in the scheme/host do not make a different
/// endpoint; case in the PATH can, so it is compared as written.
fn norm_endpoint(v: &str) -> String {
    let bare = v.trim().trim_end_matches('/').to_string();
    match reqwest::Url::parse(&bare) {
        Ok(url) => {
            let origin = url.origin().ascii_serialization();
            let path = url.path().trim_end_matches('/');
            let query = match url.query() {
                Some(q) => format!("?{q}"),
                None => String::new(),
            };
            format!("{origin}{path}{query}")
        }
        Err(_) => bare,
    }
}

/// True when `a` and `b` name the same embedding endpoint. `None` never
/// matches.
pub fn same_embedding_endpoint(a: Option<&str>, b: &str) -> bool {
    match a {
        Some(a) => norm_endpoint(a) == norm_endpoint(b),
        None => false,
    }
}

/// The picker's rows, shared by the screen flow and its clack twin so the two
/// cannot offer different lists.
///
/// `current` is the model already configured FOR THIS ENDPOINT (the caller
/// passes it only when the base URL is unchanged — another endpoint's model id
/// means nothing here). It is always offered and preselected, even when
/// discovery did not return it: the name filter can miss a model, and a re-run
/// that keeps every default must write nothing.
pub fn embedding_model_picker_options(
    live: &[String],
    current: Option<&str>,
) -> Option<EmbeddingModelPicker> {
    if live.is_empty() {
        return None;
    }
    let cur = current.map(str::trim).filter(|c| !c.is_empty());
    let listed = cur.map(|c| live.iter().any(|m| m == c)).unwrap_or(false);
    let mut options: Vec<EmbeddingModelOption> = Vec::new();
    if let Some(cur) = cur {
        if !listed {
            options.push(EmbeddingModelOption {
                value: cur.to_string(),
                label: cur.to_string(),
                hint: Some("current · not in this endpoint's list".to_string()),
            });
        }
    }
    for model in live {
        options.push(EmbeddingModelOption {
            value: model.clone(),
            label: model.clone(),
            hint: if Some(model.as_str()) == cur {
                Some("current".to_string())
            } else {
                None
            },
        });
    }
    options.push(EmbeddingModelOption {
        value: OTHER_EMBEDDING_MODEL.to_string(),
        label: "Other — type a model ID".to_string(),
        hint: Some("checked with a live embed before anything is saved".to_string()),
    });
    Some(EmbeddingModelPicker {
        initial: cur.unwrap_or(&live[0]).to_string(),
        options,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Default)]
    struct StubFetcher {
        /// One outcome per call, in order; the last one repeats.
        outcomes: Vec<FetchOutcome>,
        /// Optional sleep before returning (simulates a slow/stalled endpoint).
        stall: Option<Duration>,
        calls: Vec<(String, String, Duration)>,
    }

    impl StubFetcher {
        fn rows(bodies: Vec<FetchOutcome>) -> Self {
            StubFetcher {
                outcomes: bodies,
                stall: None,
                calls: Vec::new(),
            }
        }
        fn stalled(timeout: Duration) -> Self {
            StubFetcher {
                outcomes: vec![FetchOutcome::Failed],
                stall: Some(timeout),
                calls: Vec::new(),
            }
        }
        fn url(&self, i: usize) -> &str {
            &self.calls[i].0
        }
        fn key(&self, i: usize) -> &str {
            &self.calls[i].1
        }
    }

    impl EmbeddingModelsFetcher for StubFetcher {
        fn fetch_rows(&mut self, url: &str, api_key: &str, timeout: Duration) -> FetchOutcome {
            self.calls
                .push((url.to_string(), api_key.to_string(), timeout));
            if let Some(d) = self.stall {
                std::thread::sleep(d);
            }
            self.outcomes
                .get(self.calls.len() - 1)
                .cloned()
                .unwrap_or_else(|| {
                    self.outcomes
                        .last()
                        .cloned()
                        .unwrap_or(FetchOutcome::Failed)
                })
        }
    }

    fn rows_from(body: Value) -> FetchOutcome {
        match parse_rows(&body) {
            Some(rows) => FetchOutcome::Rows(rows),
            None => FetchOutcome::NoRows,
        }
    }

    fn tagged(id: &str) -> Value {
        json!({"id": id, "architecture": {"output_modalities": ["embeddings"]}})
    }

    fn ids_of(fetcher: &mut StubFetcher, base: &str, key: &str) -> Vec<String> {
        fetch_embedding_models_with(fetcher, base, key, EMBEDDING_MODELS_TIMEOUT_MS)
    }

    #[test]
    fn asks_the_embeddings_catalogue_and_returns_the_tagged_ids_sorted() {
        let mut f = StubFetcher::rows(vec![rows_from(json!({
            "data": [
                tagged("openai/text-embedding-3-small"),
                tagged("baai/bge-m3"),
                tagged("voyageai/voyage-4"),
            ]
        }))]);
        let models = ids_of(&mut f, "https://openrouter.ai/api/v1/", " or-key ");
        assert_eq!(
            models,
            vec![
                "baai/bge-m3",
                "openai/text-embedding-3-small",
                "voyageai/voyage-4"
            ]
        );
        assert_eq!(f.calls.len(), 1);
        assert_eq!(
            f.url(0),
            "https://openrouter.ai/api/v1/models?output_modalities=embeddings"
        );
        assert_eq!(f.key(0), "or-key");
        assert_eq!(auth_header(f.key(0)).as_deref(), Some("Bearer or-key"));
    }

    #[test]
    fn a_tagged_row_wins_over_the_name_filter() {
        let mut f = StubFetcher::rows(vec![rows_from(json!({
            "data": [
                tagged("voyageai/voyage-4"),
                {"id": "acme/chat-with-embed-in-its-name"},
            ]
        }))]);
        assert_eq!(
            ids_of(&mut f, "https://example.test/v1", "k"),
            vec!["voyageai/voyage-4"]
        );
        assert_eq!(f.calls.len(), 1);
    }

    #[test]
    fn an_endpoint_that_ignores_the_filter_is_filtered_by_name_in_one_request() {
        let mut f = StubFetcher::rows(vec![rows_from(json!({
            "data": [
                {"id": "gpt-4o"},
                {"id": "text-embedding-3-small"},
                {"id": "text-embedding-3-large"},
                {"id": "whisper-1"},
            ]
        }))]);
        assert_eq!(
            ids_of(&mut f, "https://api.openai.com/v1", "sk"),
            vec!["text-embedding-3-large", "text-embedding-3-small"]
        );
        assert_eq!(f.calls.len(), 1);
    }

    #[test]
    fn a_keyless_local_endpoint_sends_no_key() {
        let mut f = StubFetcher::rows(vec![rows_from(json!({
            "data": [
                {"id": "llama3.2:latest"},
                {"id": "nomic-embed-text:latest"},
                {"id": "bge-m3:latest"},
                {"id": "all-minilm:latest"},
            ]
        }))]);
        assert_eq!(
            ids_of(&mut f, "http://localhost:11434/v1", ""),
            vec![
                "all-minilm:latest",
                "bge-m3:latest",
                "nomic-embed-text:latest"
            ]
        );
        assert_eq!(f.key(0), "");
        assert_eq!(auth_header(f.key(0)), None);
    }

    #[test]
    fn a_refused_filtered_request_is_asked_again_for_the_plain_catalogue() {
        let mut f = StubFetcher::rows(vec![
            FetchOutcome::NoRows,
            rows_from(json!({"data": [{"id": "mxbai-embed-large"}, {"id": "phi4"}]})),
        ]);
        assert_eq!(
            ids_of(&mut f, "https://strict.test/v1", "k"),
            vec!["mxbai-embed-large"]
        );
        assert_eq!(
            f.calls.iter().map(|c| c.0.clone()).collect::<Vec<_>>(),
            vec![
                "https://strict.test/v1/models?output_modalities=embeddings".to_string(),
                "https://strict.test/v1/models".to_string(),
            ]
        );
    }

    #[test]
    fn the_name_heuristic_matches_families_as_whole_tokens_only() {
        for id in [
            "text-embedding-3-small",
            "nomic-embed-text",
            "embeddinggemma:300m",
            "bge-m3",
            "baai/bge-large-en-v1.5",
            "intfloat/multilingual-e5-large",
            "thenlper/gte-base",
            "all-minilm:l6-v2",
        ] {
            assert!(looks_like_embedding_model(id), "{id} should match");
        }
        for id in [
            "gpt-4o",
            "llama3.2",
            "whisper-1",
            "badger-1",
            "pe5t",
            "bigbge2",
        ] {
            assert!(!looks_like_embedding_model(id), "{id} should not match");
        }
    }

    #[test]
    fn a_catalogue_with_no_recognisable_embedding_model_yields_empty() {
        let mut f = StubFetcher::rows(vec![rows_from(
            json!({"data": [{"id": "gpt-4o"}, {"id": "llama3.2"}]}),
        )]);
        assert!(ids_of(&mut f, "https://x.test/v1", "k").is_empty());
    }

    #[test]
    fn http_errors_non_json_and_network_failures_all_degrade_to_empty() {
        // 500 then 500 (non-2xx -> NoRows, retried, still nothing).
        let mut dead = StubFetcher::rows(vec![FetchOutcome::NoRows]);
        assert!(ids_of(&mut dead, "https://x.test/v1", "k").is_empty());
        assert_eq!(dead.calls.len(), 2);

        // Thrown both times (network failure).
        let mut down = StubFetcher::rows(vec![FetchOutcome::Failed]);
        assert!(ids_of(&mut down, "http://127.0.0.1:1/v1", "k").is_empty());
        assert_eq!(down.calls.len(), 2);

        // A 200 whose body is not JSON: NoRows -> retried plain -> NoRows.
        let mut html = StubFetcher::rows(vec![FetchOutcome::NoRows]);
        assert!(ids_of(&mut html, "https://x.test/v1", "k").is_empty());
    }

    #[test]
    fn an_empty_or_malformed_base_url_never_reaches_the_network() {
        let mut blank = StubFetcher::rows(vec![rows_from(json!({"data": []}))]);
        assert!(ids_of(&mut blank, "  ", "k").is_empty());
        let mut bad = StubFetcher::rows(vec![rows_from(json!({"data": []}))]);
        assert!(ids_of(&mut bad, "not a url", "k").is_empty());
        assert_eq!(blank.calls.len(), 0);
        assert_eq!(bad.calls.len(), 0);
    }

    #[test]
    fn the_picker_sentinel_and_junk_rows_are_never_offered() {
        let mut f = StubFetcher::rows(vec![rows_from(json!({
            "data": [
                tagged(OTHER_EMBEDDING_MODEL),
                tagged("  "),
                {"id": 7, "architecture": {"output_modalities": ["embeddings"]}},
                null,
                tagged("a/embed"),
                tagged("a/embed"),
            ]
        }))]);
        assert_eq!(ids_of(&mut f, "https://x.test/v1", "k"), vec!["a/embed"]);
    }

    #[test]
    fn a_stalled_endpoint_costs_one_timeout_not_one_per_request() {
        let mut f = StubFetcher::stalled(Duration::from_millis(80));
        let started = Instant::now();
        assert!(fetch_embedding_models_with(&mut f, "https://x.test/v1", "k", 80).is_empty());
        assert!(started.elapsed() < Duration::from_millis(150));
        assert_eq!(f.calls.len(), 1);
    }

    #[test]
    fn the_plain_retry_runs_under_the_same_deadline() {
        let mut f = StubFetcher::rows(vec![
            FetchOutcome::NoRows,
            rows_from(json!({"data": [{"id": "text-embedding-3-small"}]})),
        ]);
        assert_eq!(
            fetch_embedding_models_with(&mut f, "https://strict.test/v1", "k", 5000),
            vec!["text-embedding-3-small"]
        );
        assert_eq!(f.calls.len(), 2);
        assert_eq!(f.calls[0].2, Duration::from_millis(5000));
        assert!(f.calls[1].2 <= f.calls[0].2);
        assert!(f.calls[1].2 > Duration::ZERO);
    }

    #[test]
    fn discover_trims_both_endpoint_strings() {
        let mut f = StubFetcher::rows(vec![rows_from(json!({
            "data": [tagged("openai/text-embedding-3-small")]
        }))]);
        let models = discover_embedding_models_with(
            &mut f,
            EmbeddingEndpoint {
                base_url: " https://openrouter.ai/api/v1/ ",
                api_key: " or-key ",
            },
            EMBEDDING_MODELS_TIMEOUT_MS,
        );
        assert_eq!(models, vec!["openai/text-embedding-3-small"]);
        assert_eq!(
            f.url(0),
            "https://openrouter.ai/api/v1/models?output_modalities=embeddings"
        );
        assert_eq!(f.key(0), "or-key");
        assert_eq!(auth_header(f.key(0)).as_deref(), Some("Bearer or-key"));
    }

    #[test]
    fn no_live_models_means_no_picker() {
        assert!(embedding_model_picker_options(&[], Some("anything")).is_none());
    }

    #[test]
    fn the_current_model_is_preselected_and_marked_and_other_is_always_last() {
        let live = vec!["a".to_string(), "b".to_string()];
        let picker = embedding_model_picker_options(&live, Some("b")).unwrap();
        assert_eq!(picker.initial, "b");
        assert_eq!(
            picker
                .options
                .iter()
                .map(|o| o.value.clone())
                .collect::<Vec<_>>(),
            vec![
                "a".to_string(),
                "b".to_string(),
                OTHER_EMBEDDING_MODEL.to_string()
            ]
        );
        assert_eq!(picker.options[1].hint.as_deref(), Some("current"));
        assert_eq!(picker.options[0].hint, None);
    }

    #[test]
    fn a_current_model_discovery_missed_is_still_offered_first_and_preselected() {
        let live = vec!["a".to_string(), "b".to_string()];
        let picker = embedding_model_picker_options(&live, Some("oddly-named-v2")).unwrap();
        assert_eq!(picker.initial, "oddly-named-v2");
        assert_eq!(
            picker
                .options
                .iter()
                .map(|o| o.value.clone())
                .collect::<Vec<_>>(),
            vec![
                "oddly-named-v2".to_string(),
                "a".to_string(),
                "b".to_string(),
                OTHER_EMBEDDING_MODEL.to_string()
            ]
        );
    }

    #[test]
    fn with_no_current_model_the_first_live_model_is_preselected() {
        let live = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            embedding_model_picker_options(&live, None).unwrap().initial,
            "a"
        );
    }

    #[test]
    fn same_endpoint_ignores_trailing_slashes_whitespace_and_host_case() {
        assert!(same_embedding_endpoint(
            Some("https://OpenRouter.ai/api/v1/"),
            " https://openrouter.ai/api/v1"
        ));
        assert!(!same_embedding_endpoint(
            Some("https://api.openai.com/v1"),
            "https://openrouter.ai/api/v1"
        ));
        assert!(!same_embedding_endpoint(
            None,
            "https://openrouter.ai/api/v1"
        ));
    }

    #[test]
    fn same_endpoint_keeps_path_case_and_compares_non_urls_as_written() {
        assert!(same_embedding_endpoint(
            Some("HTTPS://Host.test/v1"),
            "https://host.test/v1/"
        ));
        assert!(!same_embedding_endpoint(
            Some("https://host.test/Tenant/v1"),
            "https://host.test/tenant/v1"
        ));
        assert!(same_embedding_endpoint(Some("not a url/"), "not a url"));
        assert!(!same_embedding_endpoint(Some("Not a url"), "not a url"));
    }
}
